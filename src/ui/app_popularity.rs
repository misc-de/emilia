//! Popularity in the detail view: the success lines in the "Info" block (fans,
//! a song's popularity as stars), "Go to the hits" / "Best-known songs" among
//! an artist's actions, which open a song list (best first; songs missing
//! locally greyed with "+" to add them via YouTube), and "Play hits only" for
//! an album.
//! Data from a music database (Deezer, see `core::online::popularity`), kept
//! in the DB: a missing entry is fetched in the background and filled into
//! the still-open dialog; a stored one is shown right away at any age and,
//! once older than a month, refreshed in the background (see
//! `core::db::popularity`).

use std::path::PathBuf;

use adw::prelude::*;
use relm4::{ComponentController, adw, gtk};

use crate::core::online::{
    ArtistPopularity, Hit, OnlineClient, find_local, half_stars, pick_hits, score, title_key,
};
use crate::core::scanner;
use crate::i18n::{gettext, gettext_f};
use crate::ui::app::{App, CtxTarget, FsKind, Msg};
use crate::ui::app_dialogs::CtxMsg;
use crate::ui::app_helpers::online_available;

/// Which song list of an artist an info row opens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PopList {
    /// The artist's hits.
    Hits,
    /// Every song of the artist's top list.
    Known,
}

/// One popularity row of the "Info" block.
enum InfoRow {
    Text(String, String),
    /// Popularity score 0–100, shown as stars.
    Stars(String, u64),
}

/// What "Play hits only" plays.
#[derive(Debug, Clone)]
pub(crate) enum HitsTarget {
    Artist(String),
    Album { artist: String, album: String },
}

/// A finished background lookup. `None` in a result means the request failed
/// (offline, timeout) – nothing is cached then, so the next open retries.
#[derive(Debug)]
pub(crate) struct PopFetch {
    /// The (main) artist looked up.
    artist: String,
    /// `Some(None)`: Deezer knows no such artist. Absent when it was cached.
    artist_pop: Option<Option<ArtistPopularity>>,
    /// A song outside the top list: its title and rank lookup.
    track: Option<(String, Option<Option<u64>>)>,
    /// Play these hits once the data is there ("Play hits only" clicked
    /// before the lookup finished).
    play: Option<HitsTarget>,
}

/// The popularity info of a detail target.
enum PopLines {
    /// Rows to show (empty: known, but nothing worth showing).
    Ready(Vec<InfoRow>),
    /// Not cached yet: look up this artist (and this song title).
    Fetch {
        artist: String,
        title: Option<String>,
    },
}

/// The leading artist of a credit ("A feat. B" → "A") – the one Deezer lists.
fn main_artist(credit: &str) -> String {
    use crate::core::artist::{CreditMode, split_artists_with};
    split_artists_with(CreditMode::Primary, credit)
        .into_iter()
        .next()
        .unwrap_or_else(|| credit.trim().to_string())
}

fn artist_key(name: &str) -> String {
    crate::core::artist::norm_key(name)
}

fn track_key(artist: &str, title: &str) -> String {
    format!("{}\u{1f}{}", artist_key(artist), title_key(title))
}

/// A fan count, compact: "12.8 M", "350 k", below ten thousand in full.
fn fmt_fans(n: u64) -> String {
    if n >= 1_000_000 {
        let tenths = (n + 50_000) / 100_000;
        let (int, frac) = (tenths / 10, tenths % 10);
        if frac == 0 || int >= 100 {
            gettext_f("{int} M", &[("int", &int.to_string())])
        } else {
            gettext_f(
                "{int}.{frac} M",
                &[("int", &int.to_string()), ("frac", &frac.to_string())],
            )
        }
    } else if n >= 10_000 {
        gettext_f("{int} k", &[("int", &((n + 500) / 1000).to_string())])
    } else {
        fmt_count(n)
    }
}

/// Thousands grouped by a narrow no-break space ("12 827 971"), readable in
/// every language without locale data.
fn fmt_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('\u{202F}');
        }
        out.push(c);
    }
    out
}

impl App {
    /// Stored popularity of an artist, at any age: `None` = not cached
    /// (fetch), `Some(None)` = Deezer doesn't know the artist.
    fn cached_artist_pop(&self, artist: &str) -> Option<Option<ArtistPopularity>> {
        self.library
            .cached_popularity("artist", &artist_key(artist))
            .map(|e| e.data.and_then(|json| serde_json::from_str(&json).ok()))
    }

    /// Stored rank of a song outside the artist's top list (same shape).
    fn cached_track_rank(&self, artist: &str, title: &str) -> Option<Option<u64>> {
        self.library
            .cached_popularity("track", &track_key(artist, title))
            .map(|e| e.data.and_then(|s| s.parse().ok()))
    }

    /// Whether `(kind, key)` needs a lookup: nothing usable is stored, or
    /// the stored data is older than a month.
    fn pop_due(&self, kind: &str, key: &str) -> bool {
        self.library
            .cached_popularity(kind, key)
            .is_none_or(|e| e.stale)
    }

    /// The artist a hits lookup / the popularity lines are about, plus the
    /// song title for a single track. `None` for folders without a music
    /// kind, remote entries and audiobooks.
    fn pop_subject(&self, target: &CtxTarget) -> Option<(String, Option<String>)> {
        if self.is_audiobook(target) {
            return None;
        }
        match target {
            CtxTarget::Artist(m) => Some((m.name.clone(), None)),
            CtxTarget::Album(m) => Some((main_artist(&m.artist), None)),
            CtxTarget::Fs(e) if e.is_dir() => match self.fs_music_kind(e)? {
                FsKind::Artist(name) => Some((name, None)),
                FsKind::Album { artist, .. } => Some((main_artist(&artist), None)),
            },
            CtxTarget::Fs(e) => {
                let t = scanner::read_track(e.path()?).ok()?;
                let artist = main_artist(t.artist.as_deref()?);
                Some((artist, Some(t.title)))
            }
        }
        .filter(|(a, _)| !a.is_empty() && !crate::core::placeholder::is_placeholder(a))
    }

    /// The local hits of an artist (one file per hit song, best first) or of
    /// an album (in album order).
    fn local_hits(&self, target: &HitsTarget, pop: &ArtistPopularity) -> Vec<PathBuf> {
        let hits = pop.hits();
        match target {
            HitsTarget::Artist(name) => {
                // Oldest first: among several copies of a song, the original
                // album's comes before a later best-of.
                let local: Vec<(PathBuf, String, String)> = self
                    .artist_tracks_ordered(name, false)
                    .into_iter()
                    .map(|t| {
                        let album = t.album.unwrap_or_default();
                        (PathBuf::from(t.path), t.title, album)
                    })
                    .collect();
                pick_hits(&hits, &local)
            }
            HitsTarget::Album { artist, album } => {
                let tracks = self.album_tracks(artist, album);
                let is_hit = |title: &str| {
                    let key = title_key(title);
                    hits.iter().any(|h| h.key == key)
                };
                tracks
                    .into_iter()
                    .filter(|t| is_hit(&t.title))
                    .map(|t| PathBuf::from(t.path))
                    .collect()
            }
        }
    }

    /// The popularity lines of a detail target, or what to fetch for them.
    fn popularity_lines(&self, target: &CtxTarget) -> Option<PopLines> {
        let (artist, title) = self.pop_subject(target)?;
        let pop = match self.cached_artist_pop(&artist) {
            None => return Some(PopLines::Fetch { artist, title }),
            Some(None) => return Some(PopLines::Ready(Vec::new())),
            Some(Some(p)) => p,
        };
        let hits = pop.hits();
        let mut lines = Vec::new();
        if let Some(title) = title {
            // A single song: its popularity score, plus its place if it's a hit.
            let rank = match pop.rank_of(&title) {
                Some(r) => Some(r),
                None => match self.cached_track_rank(&artist, &title) {
                    None => {
                        return Some(PopLines::Fetch {
                            artist,
                            title: Some(title),
                        });
                    }
                    Some(r) => r,
                },
            };
            if let Some(r) = rank {
                lines.push(InfoRow::Stars(gettext("Popularity (Deezer)"), score(r)));
            }
            let key = title_key(&title);
            if let Some(place) = hits.iter().position(|h| h.key == key) {
                lines.push(InfoRow::Text(
                    gettext("Hit"),
                    gettext_f(
                        "No. {n} of the most popular songs by {artist}",
                        &[("n", &(place + 1).to_string()), ("artist", &artist)],
                    ),
                ));
            }
            return Some(PopLines::Ready(lines));
        }
        if let Some(HitsTarget::Artist(_)) = self.hits_target(target)
            && pop.fans > 0
        {
            lines.push(InfoRow::Text(gettext("Fans (Deezer)"), fmt_fans(pop.fans)));
        }
        Some(PopLines::Ready(lines))
    }

    /// What "Play hits only" plays for a target: an artist or an album
    /// (cards and folders recognized as such); nothing for audiobooks.
    pub(crate) fn hits_target(&self, target: &CtxTarget) -> Option<HitsTarget> {
        if self.is_audiobook(target) {
            return None;
        }
        match target {
            CtxTarget::Artist(m) => Some(HitsTarget::Artist(m.name.clone())),
            CtxTarget::Album(m) => Some(HitsTarget::Album {
                artist: m.artist.clone(),
                album: m.album.clone(),
            }),
            CtxTarget::Fs(e) if e.is_dir() => match self.fs_music_kind(e)? {
                FsKind::Artist(name) => Some(HitsTarget::Artist(name)),
                FsKind::Album { artist, album } => Some(HitsTarget::Album { artist, album }),
            },
            CtxTarget::Fs(_) => None,
        }
    }

    /// Adds the target's popularity lines to the detail view's "Info"
    /// expander – right away from the cache, otherwise once the background
    /// lookup returns (see [`Self::on_popularity_fetched`]).
    pub(crate) fn attach_popularity(&self, target: &CtxTarget, expander: &adw::ExpanderRow) {
        *self.nav.pop_info.borrow_mut() = None;
        match self.popularity_lines(target) {
            Some(PopLines::Ready(lines)) => {
                self.add_info_rows(expander, lines);
                // Stored data older than a month: shown as it is, refreshed
                // quietly for the next time (the hit lists follow at once).
                if online_available()
                    && let Some((artist, title)) = self.pop_subject(target)
                {
                    // A song in the top list has no entry of its own.
                    let top = self.cached_artist_pop(&artist).flatten();
                    let track_due = title.as_ref().is_some_and(|t| {
                        top.as_ref().is_some_and(|p| p.rank_of(t).is_none())
                            && self.pop_due("track", &track_key(&artist, t))
                    });
                    if self.pop_due("artist", &artist_key(&artist)) || track_due {
                        self.fetch_popularity(artist, title, None);
                    }
                }
            }
            Some(PopLines::Fetch { artist, title }) if online_available() => {
                *self.nav.pop_info.borrow_mut() = Some(expander.clone());
                self.fetch_popularity(artist, title, None);
            }
            Some(PopLines::Fetch { .. }) => {}
            None => {}
        }
    }

    /// Looks up an artist's popularity (and a song's rank) in the background,
    /// each only when missing or older than a month; the result arrives as
    /// [`CtxMsg::PopularityFetched`].
    fn fetch_popularity(&self, artist: String, title: Option<String>, play: Option<HitsTarget>) {
        let stored = self.cached_artist_pop(&artist);
        let artist_due = self.pop_due("artist", &artist_key(&artist));
        let title = title.filter(|t| self.pop_due("track", &track_key(&artist, t)));
        let input = self.input.clone();
        std::thread::spawn(move || {
            let client = OnlineClient::new();
            let artist_pop = if artist_due {
                client.artist_popularity(&artist).ok()
            } else {
                None
            };
            // The new top list if one came, else the stored one (a failed or
            // empty refresh keeps the stored data, see `store_popularity`).
            let known = artist_pop.clone().flatten().or(stored.flatten());
            // A song needs its own lookup only when the artist is known but the
            // song is outside the top list.
            let track = title
                .filter(|t| known.as_ref().is_some_and(|p| p.rank_of(t).is_none()))
                .map(|t| {
                    let rank = client.track_rank(&artist, &t).ok();
                    (t, rank)
                });
            let _ = input.send(Msg::Ctx(CtxMsg::PopularityFetched(Box::new(PopFetch {
                artist,
                artist_pop,
                track,
                play,
            }))));
        });
    }

    /// A popularity lookup returned: cache it, fill the open detail view's
    /// info lines and – if "Play hits only" was waiting for it – play.
    pub(crate) fn on_popularity_fetched(&mut self, fetch: PopFetch) {
        let PopFetch {
            artist,
            artist_pop,
            track,
            play,
        } = fetch;
        if let Some(pop) = &artist_pop {
            let json = pop.as_ref().and_then(|p| serde_json::to_string(p).ok());
            self.library
                .store_popularity("artist", &artist_key(&artist), json.as_deref());
        }
        if let Some((title, Some(rank))) = &track {
            let data = rank.map(|r| r.to_string());
            self.library
                .store_popularity("track", &track_key(&artist, title), data.as_deref());
        }

        // Fill the waiting info expander, if its dialog is still open and its
        // data is complete now (another target's lookup may still be running).
        let pending = self.nav.pop_info.borrow().clone();
        if let Some(expander) = pending
            && self.nav.ctx_dialog.borrow().is_some()
            && let Some(target) = self.nav.context_target.clone()
            && let Some(PopLines::Ready(lines)) = self.popularity_lines(&target)
        {
            self.add_info_rows(&expander, lines);
            *self.nav.pop_info.borrow_mut() = None;
        }
        self.refresh_pop_links();

        if let Some(target) = play {
            match self.cached_artist_pop(&artist) {
                Some(pop) => self.play_hits(&target, pop),
                None => self.set_hits_status(&gettext("Could not look up the hits")),
            }
        }
    }

    /// "Play hits only": plays the hits of the open artist/album, looking them
    /// up first when they aren't cached yet.
    pub(crate) fn on_ctx_play_hits(&mut self) {
        let Some(target) = self
            .nav
            .context_target
            .clone()
            .and_then(|t| self.hits_target(&t))
        else {
            return;
        };
        let artist = match &target {
            HitsTarget::Artist(name) => name.clone(),
            HitsTarget::Album { artist, .. } => main_artist(artist),
        };
        match self.cached_artist_pop(&artist) {
            Some(pop) => self.play_hits(&target, pop),
            None if online_available() => {
                self.set_hits_status(&gettext("Looking up the hits …"));
                self.fetch_popularity(artist, None, Some(target));
            }
            None => self.set_hits_status(&gettext("Needs an internet connection")),
        }
    }

    /// Plays the local hits through the queue (see [`Self::queue_and_play`]);
    /// reports on the action row when there are none.
    fn play_hits(&mut self, target: &HitsTarget, pop: Option<ArtistPopularity>) {
        let Some(pop) = pop else {
            self.set_hits_status(&gettext("No popularity data for this artist"));
            return;
        };
        let files = self.local_hits(target, &pop);
        if files.is_empty() {
            self.set_hits_status(&gettext("No hits in the library"));
            return;
        }
        // A song list like any other: without a mark its songs not reached yet
        // would stay in the user queue for good and jump ahead of every album
        // started later (see `end_replaced_list`).
        use crate::ui::app_favorites::mark_key;
        let mark = match target {
            HitsTarget::Artist(artist) => mark_key("hits", artist),
            HitsTarget::Album { artist, album } => {
                mark_key("album-hits", &format!("{artist}\u{1}{album}"))
            }
        };
        self.queue_and_play(files, false, Some(mark));
    }

    /// A song list's "Play"/"Shuffle" or row play button (see
    /// [`CtxMsg::QueueTracks`]): pauses/resumes when it's the running list's
    /// "Play" or the row of the song playing, starts the songs otherwise.
    pub(crate) fn on_queue_tracks(
        &mut self,
        paths: Vec<String>,
        shuffle: bool,
        list: String,
        whole: bool,
    ) {
        if !shuffle {
            if whole && self.playing_list() == Some(list.as_str()) {
                if self.mini.playing {
                    self.save_resume();
                }
                self.flip_playing();
                return;
            }
            if !whole
                && let Some(first) = paths.first()
                && self.toggle_if_active_file(std::path::Path::new(first))
            {
                return;
            }
        }
        self.queue_and_play(
            paths.into_iter().map(Into::into).collect(),
            shuffle,
            Some(list),
        );
    }

    /// Hits are played through the queue: `files` (shuffled on request)
    /// replace whatever was queued and the running context, so the queue
    /// shows exactly these songs, and playback starts with the first one.
    /// `list` is the song list they come from (see [`CtxMsg::QueueTracks`]).
    /// Closes the detail view.
    pub(crate) fn queue_and_play(
        &mut self,
        mut files: Vec<PathBuf>,
        shuffle: bool,
        list: Option<String>,
    ) {
        if files.is_empty() {
            return;
        }
        self.transport.queue_source = list.map(|mark| (mark, files.iter().cloned().collect()));
        if shuffle {
            for i in (1..files.len()).rev() {
                let j = gtk::glib::random_int_range(0, i as i32 + 1) as usize;
                files.swap(i, j);
            }
        }
        self.youtube.playing_playlist = false;
        self.youtube.keep_recent_order = false;
        self.transport.user_queue = files;
        self.transport.queue.clear();
        self.transport.queue_pos = 0;
        self.transport.shuffle = false;
        self.transport.shuffle_order.clear();
        self.mpris.set_shuffle(false);
        // Splices the first queued song into the (now empty) context, plays
        // it and refreshes the queue list.
        self.play_next(false);
        let dialog = self.nav.ctx_dialog.borrow().clone();
        if let Some(d) = dialog {
            d.close();
        }
    }

    /// Shows a status on the open detail view's "Play hits only" row.
    fn set_hits_status(&self, text: &str) {
        if let Some(row) = self.nav.hits_row.borrow().as_ref() {
            row.set_subtitle(text);
        }
    }
}

impl App {
    /// Appends popularity rows to an "Info" expander (same look as the static
    /// info rows; a list row opens its song list on tap).
    fn add_info_rows(&self, expander: &adw::ExpanderRow, rows: Vec<InfoRow>) {
        for info in rows {
            let row = adw::ActionRow::new();
            match info {
                InfoRow::Text(label, value) => {
                    row.set_title(&label);
                    row.set_subtitle(&gtk::glib::markup_escape_text(&value));
                    row.set_subtitle_lines(2);
                }
                InfoRow::Stars(label, score) => {
                    row.set_title(&label);
                    row.add_suffix(&stars(score));
                }
            }
            expander.add_row(&row);
        }
    }

    /// Adds "Go to the hits" and "Best-known songs" to an artist's actions;
    /// hidden until the popularity data is known (see
    /// [`Self::refresh_pop_links`]), a tap opens the song list.
    pub(crate) fn add_pop_links(&self, group: &adw::PreferencesGroup, artist: &str) {
        let make = |label: String, icon: &str, list: PopList| {
            let row = adw::ActionRow::builder()
                .title(label)
                .activatable(true)
                .visible(false)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name(icon));
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let (input, artist) = (self.input.clone(), artist.to_string());
            row.connect_activated(move |_| {
                let _ = input.send(Msg::Ctx(CtxMsg::OpenPopList {
                    artist: artist.clone(),
                    list,
                }));
            });
            group.add(&row);
            row
        };
        let hits = make(
            gettext("Go to the hits"),
            "emilia-hits-symbolic",
            PopList::Hits,
        );
        let known = make(
            gettext("Best-known songs"),
            "emilia-stats-symbolic",
            PopList::Known,
        );
        *self.nav.pop_links.borrow_mut() = Some((main_artist(artist), hits, known));
        self.refresh_pop_links();
    }

    /// Shows the open artist dialog's list rows that have songs to list.
    fn refresh_pop_links(&self) {
        let links = self.nav.pop_links.borrow();
        let Some((artist, hits, known)) = links.as_ref() else {
            return;
        };
        let pop = self.cached_artist_pop(artist).flatten();
        hits.set_visible(pop.as_ref().is_some_and(|p| !p.hits().is_empty()));
        known.set_visible(pop.as_ref().is_some_and(|p| !p.top.is_empty()));
    }

    /// Song list of an artist ("Go to the hits" / "Best-known songs") as a
    /// subpage like an album's track list: a header with the artist photo
    /// and "Play"/"Shuffle", then the songs most popular first with their
    /// stars. Songs in the library play from there on (through the queue);
    /// missing ones are greyed and – with YouTube enabled – added with "+".
    pub(crate) fn open_pop_page(
        &self,
        sender: &relm4::ComponentSender<Self>,
        artist: String,
        list: PopList,
    ) {
        // The content box is kept (in `libview.pop_page`) so a song added
        // from the list can refill it in place.
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        if !self.fill_pop_content(sender, &content, &artist, list) {
            return;
        }
        *self.libview.pop_page.borrow_mut() = Some((artist.clone(), list, content.clone()));

        let dialog = self.nav.ctx_dialog.borrow().clone();
        if let Some(d) = dialog {
            d.close();
        }
        self.push_subpage(&format!("{artist} – {}", pop_list_title(list)), &content);
    }

    /// The library changed (a song of the list was just added, …): rebuilds
    /// the open song-list page, so the new song turns from greyed to playable.
    pub(crate) fn refill_pop_page(&self, sender: &relm4::ComponentSender<Self>) {
        let page = self.libview.pop_page.borrow().clone();
        let Some((artist, list, content)) = page else {
            return;
        };
        // A page left with "back" is gone for good.
        if content.root().is_none() {
            *self.libview.pop_page.borrow_mut() = None;
            return;
        }
        self.fill_pop_content(sender, &content, &artist, list);
    }

    /// (Re)builds the header and rows of a song-list page into `content`
    /// (cleared first); `false` when the artist's song lists aren't known.
    fn fill_pop_content(
        &self,
        sender: &relm4::ComponentSender<Self>,
        content: &gtk::Box,
        artist: &str,
        list: PopList,
    ) -> bool {
        use crate::ui::app_favorites::mark_key;
        use crate::ui::entry_row::EntryRow;
        let artist = artist.to_string();
        let Some(Some(pop)) = self.cached_artist_pop(&artist) else {
            return false;
        };
        while let Some(child) = content.first_child() {
            content.remove(&child);
        }
        let songs = match list {
            PopList::Hits => pop.hits(),
            PopList::Known => pop.songs(),
        };
        // Oldest first: among several copies of a song, the original album's
        // comes before a later best-of.
        let local: Vec<(crate::model::Track, String, String)> = self
            .artist_tracks_ordered(&artist, false)
            .into_iter()
            .map(|t| {
                let (title, album) = (t.title.clone(), t.album.clone().unwrap_or_default());
                (t, title, album)
            })
            .collect();
        let entries: Vec<(Hit, Option<crate::model::Track>)> = songs
            .into_iter()
            .map(|h| {
                let track = find_local(&h.key, &local);
                (h, track)
            })
            .collect();
        let present: Vec<&crate::model::Track> =
            entries.iter().filter_map(|(_, t)| t.as_ref()).collect();
        let paths: Vec<String> = present.iter().map(|t| t.path.clone()).collect();
        let title = pop_list_title(list);
        let cover = self
            .library
            .get_artist_meta(&artist)
            .ok()
            .flatten()
            .and_then(|m| m.image_path)
            .and_then(|p| {
                crate::ui::widgets::decode_scaled(
                    &p,
                    2 * crate::ui::app_views_album::ALBUM_HEADER_COVER,
                )
            });

        let list_key = match list {
            PopList::Hits => "hits",
            PopList::Known => "known",
        };
        content.append(&self.album_header(
            sender,
            crate::ui::app_views_album::AlbumHeader {
                cover: cover.as_ref(),
                icon: "avatar-default-symbolic",
                album: &title,
                artist: &artist,
                year: None,
                tracks: present.clone(),
                mark: mark_key(list_key, &artist),
                as_queue: true,
            },
        ));

        let list_mark = mark_key(list_key, &artist);
        let can_add = self.youtube.enabled;
        let group = adw::PreferencesGroup::new();
        for (place, (hit, track)) in entries.iter().enumerate() {
            let number = place as u32 + 1;
            // Same columns in every row – stars, runtime, then the play or
            // "+" control – so the stars line up.
            let row = match track {
                Some(t) => {
                    let path = t.path.clone();
                    let from = paths.iter().position(|p| *p == path).unwrap_or(0);
                    let rest: Vec<String> = paths[from..].to_vec();
                    EntryRow::new(&t.title)
                        .number(number)
                        .suffix(&stars(score(hit.rank)))
                        .suffix(&runtime(t.duration_ms))
                        .offline(self.is_offline_path(&t.path))
                        .play_button(
                            &gettext("Play"),
                            self.entry_is_active("track", &path, None),
                            self.mini.playing,
                            {
                                let (sender, list_mark) = (sender.clone(), list_mark.clone());
                                move || {
                                    sender.input(Msg::Ctx(CtxMsg::QueueTracks {
                                        paths: rest.clone(),
                                        shuffle: false,
                                        list: list_mark.clone(),
                                        whole: false,
                                    }))
                                }
                            },
                        )
                        .marked_in(&self.libview.page_marks, mark_key("track", &path))
                        .on_detail({
                            let sender = sender.clone();
                            move || sender.input(Msg::ShowTrackDetail(path.clone()))
                        })
                        .build()
                }
                None => {
                    let add = gtk::Button::builder()
                        .icon_name("list-add-symbolic")
                        .valign(gtk::Align::Center)
                        .css_classes(["flat"])
                        .build();
                    let row = EntryRow::new(&hit.title)
                        .subtitle(&if can_add {
                            gettext("Missing — tap to add")
                        } else {
                            gettext("Not in the library")
                        })
                        .number(number)
                        .suffix(&stars(score(hit.rank)))
                        .suffix(&runtime(None))
                        .suffix(&add)
                        .build();
                    // Greyed like a missing album track: "not here yet".
                    row.set_opacity(0.55);
                    if can_add {
                        row.set_activatable(true);
                        let request = {
                            let (input, artist, title) =
                                (self.input.clone(), artist.clone(), hit.title.clone());
                            std::rc::Rc::new(move || {
                                let _ = input.send(Msg::Ctx(CtxMsg::AddPopSong {
                                    artist: artist.clone(),
                                    title: title.clone(),
                                }));
                            })
                        };
                        let r = request.clone();
                        row.connect_activated(move |_| r());
                        add.connect_clicked(move |_| request());
                    } else {
                        // Holds the column without offering anything.
                        add.set_opacity(0.0);
                        add.set_sensitive(false);
                    }
                    row
                }
            };
            group.add(&row);
        }
        content.append(&group);
        true
    }

    /// "+" on a missing song: search YouTube for it; the hits come back as
    /// [`CtxMsg::PopSongCandidates`] to pick a version from.
    pub(crate) fn add_pop_song(
        &mut self,
        root: &adw::ApplicationWindow,
        artist: String,
        title: String,
    ) {
        if !self.youtube.enabled || !crate::core::youtube::available() {
            self.toast(&gettext("Enable YouTube in the settings to use this"));
            return;
        }
        self.show_missing_busy(root, &gettext("Searching online …"));
        let input = self.input.clone();
        std::thread::spawn(move || {
            let query = format!("{artist} {title}");
            let results = crate::core::panic_guard::catch_or(
                "popular-song search",
                || {
                    crate::core::youtube::search(&query, crate::core::youtube::YtKind::Video, 10)
                        .unwrap_or_default()
                },
                Vec::new,
            );
            let _ = input.send(Msg::Ctx(CtxMsg::PopSongCandidates {
                artist,
                title,
                results,
            }));
        });
    }

    /// YouTube hits for a missing song: let the user pick a version, which is
    /// then added to the library like any YouTube download (tagged from the
    /// music database, filed under the artist).
    pub(crate) fn on_pop_song_candidates(
        &mut self,
        root: &adw::ApplicationWindow,
        artist: String,
        title: String,
        results: Vec<crate::core::youtube::YtResult>,
    ) {
        if let Some((d, _)) = self.libview.missing_busy.take() {
            d.close();
        }
        if results.is_empty() {
            self.toast(&gettext("Not found on YouTube"));
            return;
        }
        let yt = self.yt_page.sender().clone();
        let picked = title.clone();
        self.show_version_chooser(root, &title, &results, move |video_id| {
            yt.emit(crate::ui::yt_page::YtInput::AddToLibrary {
                video_id,
                title: picked.clone(),
                artist: Some(artist.clone()),
            });
        });
    }
}

/// Heading of a song-list page.
fn pop_list_title(list: PopList) -> String {
    match list {
        PopList::Hits => gettext("Hits"),
        PopList::Known => gettext("Best-known songs"),
    }
}

/// A track's runtime in a column of fixed width (empty for a missing song),
/// so the stars to its left line up across rows.
fn runtime(ms: Option<i64>) -> gtk::Label {
    gtk::Label::builder()
        .label(
            ms.filter(|ms| *ms > 0)
                .map(crate::ui::app_helpers::fmt_duration)
                .unwrap_or_default(),
        )
        .width_chars(5)
        .xalign(1.0)
        .css_classes(["dim-label", "numeric"])
        .build()
}

/// A score 0–100 as five stars in half steps; the exact score as tooltip.
fn stars(score: u64) -> gtk::Box {
    let tenths = half_stars(score);
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .valign(gtk::Align::Center)
        .tooltip_text(format!("{score} / 100"))
        .build();
    for i in 0..5u64 {
        let icon = match tenths.saturating_sub(i * 10) {
            10.. => "starred-symbolic",
            5..=9 => "semi-starred-symbolic",
            _ => "non-starred-symbolic",
        };
        let img = gtk::Image::from_icon_name(icon);
        if icon == "non-starred-symbolic" {
            img.add_css_class("dim-label");
        }
        row.append(&img);
    }
    row
}

#[cfg(test)]
mod tests {
    use super::{fmt_count, fmt_fans};

    #[test]
    fn fmt_fans_is_compact() {
        assert_eq!(fmt_fans(12_827_971), "12.8 M");
        assert_eq!(fmt_fans(2_000_000), "2 M");
        assert_eq!(fmt_fans(150_400_000), "150 M");
        assert_eq!(fmt_fans(349_600), "350 k");
        assert_eq!(fmt_fans(9_999), "9\u{202F}999");
    }

    #[test]
    fn fmt_count_groups_thousands() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(967), "967");
        assert_eq!(fmt_count(12_827_971), "12\u{202F}827\u{202F}971");
        assert_eq!(fmt_count(100_000), "100\u{202F}000");
    }
}
