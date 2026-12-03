//! Selective-share model: turning a user's [`Selection`] into a wire
//! [`ShareManifest`] (sender side), classifying it against the local library
//! (receiver side, [`review_files`]) and applying an accepted manifest
//! ([`apply_manifest`]). Network-free so it is unit-testable like [`super::data`].

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::core::category::Area;
use crate::core::db::Library;
use crate::core::sync::ImportStats;
use crate::core::sync::MEMO_PREFIX;
use crate::core::sync::data;
use crate::core::sync::hash::quick_hash;
use crate::core::sync::protocol::{
    CategoryRec, EqRec, FavoriteRec, MemoRec, MetaAlbumRec, MetaArtistRec, PlaylistRec, PodcastRec,
    RecordingRec, SCHEMA_VERSION, StationRec,
};
use crate::core::youtube;
use crate::model::YtVideo;

// ---------------------------------------------------------------------------
// Wire manifest
// ---------------------------------------------------------------------------

/// One audio file offered for transfer (paths relative to the sender's music dir).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFile {
    pub rel_path: String,
    pub size: u64,
    /// Quick content hash (size + sha256 of the first 1 MiB), for dedup/collision.
    pub quick_hash: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YtKind {
    Channel,
    Playlist,
    Song,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YtVideoRec {
    pub video_id: String,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub duration: Option<i64>,
}

/// A YouTube item — only ever included when the receiver has YouTube enabled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestYt {
    pub kind: YtKind,
    /// Channel id / playlist origin url / video id (the receiver-applicable key).
    pub id: String,
    pub url: String,
    pub title: String,
    /// Members for channels/playlists (empty for a single song).
    #[serde(default)]
    pub items: Vec<YtVideoRec>,
}

/// A saved YouTube live stream (the YouTube "Live" tab). Its own list rather
/// than a [`YtKind`]: an older receiver skips an unknown field, while an
/// unknown enum variant would make it reject the whole offer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestLive {
    pub video_id: String,
    pub title: String,
    #[serde(default)]
    pub channel: Option<String>,
    /// Web thumbnail URL (a locally cached copy is not sent).
    #[serde(default)]
    pub thumbnail: Option<String>,
}

/// Selectable library-data payloads (each `None` = not shared).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryBlobs {
    #[serde(default)]
    pub favorites: Option<Vec<FavoriteRec>>,
    #[serde(default)]
    pub playlists: Option<Vec<PlaylistRec>>,
    #[serde(default)]
    pub podcasts: Option<Vec<PodcastRec>>,
    #[serde(default)]
    pub categories: Option<Vec<CategoryRec>>,
    #[serde(default)]
    pub eq: Option<Vec<EqRec>>,
}

/// The whole offer the receiver reviews.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareManifest {
    pub schema: u32,
    pub device_name: String,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
    #[serde(default)]
    pub yt: Vec<ManifestYt>,
    /// YouTube live streams (applied only when the receiver has YouTube on).
    #[serde(default)]
    pub yt_live: Vec<ManifestLive>,
    #[serde(default)]
    pub library: LibraryBlobs,
    /// Collected artist photos for the shared files (applied automatically).
    #[serde(default)]
    pub meta_artists: Vec<MetaArtistRec>,
    /// Collected album covers + years for the shared files (applied automatically).
    #[serde(default)]
    pub meta_albums: Vec<MetaAlbumRec>,
    /// Saved radio stations being shared.
    #[serde(default)]
    pub stations: Vec<StationRec>,
    /// Timeshift recordings being shared (their audio rides along in `files`).
    #[serde(default)]
    pub recordings: Vec<RecordingRec>,
    /// Voice memos being shared (their audio rides along in `files`, memo-prefixed).
    #[serde(default)]
    pub memos: Vec<MemoRec>,
    pub total_size: u64,
}

impl ShareManifest {
    /// Whether the offer carries nothing at all.
    #[allow(dead_code)] // kept as part of the manifest API; not called yet
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.yt.is_empty()
            && self.yt_live.is_empty()
            && self.meta_artists.is_empty()
            && self.meta_albums.is_empty()
            && self.stations.is_empty()
            && self.recordings.is_empty()
            && self.memos.is_empty()
            && self.library.favorites.is_none()
            && self.library.playlists.is_none()
            && self.library.podcasts.is_none()
            && self.library.categories.is_none()
            && self.library.eq.is_none()
    }
}

/// The receiver's response to an offer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareDecision {
    /// `false` = reject everything.
    pub accept: bool,
    /// Accepted file rel_paths.
    #[serde(default)]
    pub files: Vec<String>,
    /// Accepted YouTube item ids (`ManifestYt.id`).
    #[serde(default)]
    pub yt: Vec<String>,
    /// Accepted live streams (`ManifestLive.video_id`).
    #[serde(default)]
    pub yt_live: Vec<String>,
    #[serde(default)]
    pub favorites: bool,
    #[serde(default)]
    pub playlists: bool,
    #[serde(default)]
    pub podcasts: bool,
    #[serde(default)]
    pub categories: bool,
    #[serde(default)]
    pub eq: bool,
}

// ---------------------------------------------------------------------------
// Sender: selection → manifest
// ---------------------------------------------------------------------------

/// What the sender ticked in the picker, before resolution to concrete files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub whole_library: bool,
    pub artists: Vec<String>,
    pub albums: Vec<(String, String)>,
    pub song_paths: Vec<String>,
    pub audiobooks: bool,
    pub concerts: bool,
    /// Saved radio station db ids to share.
    pub stations: Vec<i64>,
    /// Timeshift recording db ids to share (audio + library row).
    pub recordings: Vec<i64>,
    /// Voice memo db ids to share (audio + library row + category).
    pub memos: Vec<i64>,
    /// Specific podcast feed URLs to share (incl. feed + episodes).
    pub podcast_feeds: Vec<String>,
    /// Single podcast episodes (audio URLs) to share: their podcast with its
    /// episode list, but listening progress only for these episodes.
    pub podcast_episodes: Vec<String>,
    /// Specific user-playlist ids to share; their local tracks are added to the
    /// file transfer so the playlist resolves on the receiver.
    pub playlist_ids: Vec<i64>,
    /// Include the collected metadata (artist photos, album covers + year, and
    /// the category/area assignments) of the shared music.
    pub include_metadata: bool,
    /// YouTube channel db ids.
    pub yt_channels: Vec<i64>,
    /// YouTube playlist origin urls.
    pub yt_playlists: Vec<String>,
    /// YouTube video ids.
    pub yt_songs: Vec<String>,
    /// Video ids of saved YouTube live streams.
    pub yt_live: Vec<String>,
    pub include_favorites: bool,
    pub include_playlists: bool,
    pub include_podcasts: bool,
    pub include_eq: bool,
    pub include_categories: bool,
}

impl Selection {
    /// Whether the selection carries no actual content to share (the
    /// `include_metadata` flag alone is enrichment, not content).
    pub fn is_empty(&self) -> bool {
        !self.whole_library
            && self.artists.is_empty()
            && self.albums.is_empty()
            && self.song_paths.is_empty()
            && !self.audiobooks
            && !self.concerts
            && self.stations.is_empty()
            && self.recordings.is_empty()
            && self.memos.is_empty()
            && self.podcast_feeds.is_empty()
            && self.podcast_episodes.is_empty()
            && self.playlist_ids.is_empty()
            && self.yt_channels.is_empty()
            && self.yt_playlists.is_empty()
            && self.yt_songs.is_empty()
            && self.yt_live.is_empty()
            && !self.include_favorites
            && !self.include_playlists
            && !self.include_podcasts
            && !self.include_eq
            && !self.include_categories
    }
}

/// Resolves a [`Selection`] against the local library into a [`ShareManifest`].
/// The peer's [`Capabilities`] gate the schema-3 content blocks (metadata,
/// stations, recordings): a peer that does not speak schema 3 cannot use them.
/// YouTube items are always included; the receiver applies them only when it
/// has YouTube on at that moment. The capability it reported at pairing may be
/// stale (YouTube switched on afterwards), and dropping the items here made a
/// shared subscription vanish without a word.
pub fn build_manifest(
    lib: &Library,
    sel: &Selection,
    peer_caps: &crate::core::sync::protocol::Capabilities,
) -> Result<ShareManifest> {
    let accepts_v3 = peer_caps.accepts_v3();
    let base = data::music_dir(lib);
    let tracks = lib.all_tracks()?;
    let by_path: HashMap<String, &crate::model::Track> =
        tracks.iter().map(|t| (t.path.clone(), t)).collect();

    // Collect the absolute track paths implied by the selection.
    let mut paths: BTreeSet<String> = BTreeSet::new();
    if sel.whole_library {
        paths.extend(tracks.iter().map(|t| t.path.clone()));
    }
    for artist in &sel.artists {
        for album in lib.albums_of_artist(artist).unwrap_or_default() {
            paths.extend(lib.album_track_paths(artist, &album).unwrap_or_default());
        }
    }
    for (artist, album) in &sel.albums {
        paths.extend(lib.album_track_paths(artist, album).unwrap_or_default());
    }
    paths.extend(sel.song_paths.iter().cloned());
    if sel.audiobooks {
        paths.extend(area_track_paths(lib, Area::Audiobooks, &tracks));
    }
    if sel.concerts {
        paths.extend(area_track_paths(lib, Area::Concerts, &tracks));
    }
    // Sharing a playlist also transfers its local tracks (YouTube entries are
    // conveyed via the YT items, not as files), so it resolves on the receiver.
    for pid in &sel.playlist_ids {
        for p in lib.playlist_paths(*pid).unwrap_or_default() {
            if crate::core::youtube::parse_yt_path(&p).is_none() {
                paths.insert(p);
            }
        }
    }
    // Timeshift recordings: their audio (under <Music>/Streaming) rides along as
    // a normal file; the row below makes it land in the recordings list.
    let mut recordings = Vec::new();
    if accepts_v3 && !sel.recordings.is_empty() {
        let want: std::collections::HashSet<i64> = sel.recordings.iter().copied().collect();
        for r in lib.recordings().unwrap_or_default() {
            if !want.contains(&r.id) {
                continue;
            }
            paths.insert(r.path.clone());
            recordings.push(RecordingRec {
                rel_path: data::relativize(&r.path, &base),
                artist: r.artist,
                title: r.title,
                station: r.station,
                incomplete: r.incomplete,
            });
        }
    }

    // Only real, hashable files end up in the manifest.
    let mut files = Vec::new();
    let mut total_size = 0u64;
    for abs in &paths {
        let Ok((size, hash)) = quick_hash(Path::new(abs)) else {
            continue; // missing/unreadable file – skip
        };
        let meta = by_path.get(abs);
        total_size += size;
        files.push(ManifestFile {
            rel_path: data::relativize(abs, &base),
            size,
            quick_hash: hash,
            title: meta.map(|t| t.title.clone()).unwrap_or_default(),
            artist: meta.and_then(|t| t.artist.clone()),
            album: meta.and_then(|t| t.album.clone()),
            duration_ms: meta.and_then(|t| t.duration_ms),
        });
    }

    // Voice memos: their audio lives outside the music folder, so it rides along
    // as a memo-prefixed file (resolved against the memo store on both ends); the
    // MemoRec below carries the row + category name.
    let mut memos = Vec::new();
    if accepts_v3 && !sel.memos.is_empty() {
        let want: std::collections::HashSet<i64> = sel.memos.iter().copied().collect();
        let cat_names: HashMap<i64, String> = lib
            .memo_categories()
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        for m in lib.memos().unwrap_or_default() {
            if !want.contains(&m.id) {
                continue;
            }
            let p = Path::new(&m.path);
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok((size, hash)) = quick_hash(p) else {
                continue;
            };
            total_size += size;
            files.push(ManifestFile {
                rel_path: format!("{MEMO_PREFIX}{name}"),
                size,
                quick_hash: hash,
                title: m.title.clone(),
                artist: None,
                album: None,
                duration_ms: Some(m.duration_ms),
            });
            memos.push(MemoRec {
                name: name.to_string(),
                title: m.title,
                category: m.category_id.and_then(|cid| cat_names.get(&cid).cloned()),
            });
        }
    }

    // YouTube items (the receiver decides whether it takes them).
    let mut yt = Vec::new();
    {
        let channels = lib.channels().unwrap_or_default();
        for cid in &sel.yt_channels {
            if let Some((_, title, url, _thumb, _n)) = channels.iter().find(|c| &c.0 == cid) {
                let items = lib
                    .channel_videos(*cid)
                    .unwrap_or_default()
                    .into_iter()
                    .map(yt_video_to_rec)
                    .collect();
                // The id the subscription is stored under (also for a channel
                // added by its /@handle URL, which carries no UC… id).
                let id = lib
                    .channel_yt_id(*cid)
                    .ok()
                    .flatten()
                    .or_else(|| youtube::channel_id_from_url(url))
                    .unwrap_or_else(|| url.clone());
                yt.push(ManifestYt {
                    kind: YtKind::Channel,
                    id,
                    url: url.clone(),
                    title: title.clone(),
                    items,
                });
            }
        }
        let pls = lib.playlists_with_origin().unwrap_or_default();
        for origin in &sel.yt_playlists {
            if let Some((id, name, _count, _)) = pls.iter().find(|p| p.3.as_deref() == Some(origin))
            {
                let items = lib
                    .playlist_paths(*id)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|p| youtube::parse_yt_path(p))
                    .map(|vid| yt_song_rec(lib, &vid))
                    .collect();
                yt.push(ManifestYt {
                    kind: YtKind::Playlist,
                    id: origin.clone(),
                    url: origin.clone(),
                    title: name.clone(),
                    items,
                });
            }
        }
        for vid in &sel.yt_songs {
            let rec = yt_song_rec(lib, vid);
            yt.push(ManifestYt {
                kind: YtKind::Song,
                id: vid.clone(),
                url: rec.url.clone(),
                title: rec.title.clone(),
                items: vec![rec],
            });
        }
    }
    let yt_live: Vec<ManifestLive> = if sel.yt_live.is_empty() {
        Vec::new()
    } else {
        lib.live_streams()
            .unwrap_or_default()
            .into_iter()
            .filter(|l| sel.yt_live.contains(&l.video_id))
            .map(|l| ManifestLive {
                video_id: l.video_id,
                title: l.title,
                channel: l.channel,
                thumbnail: l.thumbnail.filter(|t| t.starts_with("https://")),
            })
            .collect()
    };

    // Metadata: artist photos + album covers/years for the shared music. The
    // involved artists/albums come from the explicit selection plus the tags of
    // the resolved files (so a shared song carries its album's cover too).
    let (meta_artists, meta_albums) = if accepts_v3 && sel.include_metadata {
        let mut artist_set: BTreeSet<String> = sel.artists.iter().cloned().collect();
        let mut album_set: BTreeSet<(String, String)> = sel.albums.iter().cloned().collect();
        for f in &files {
            if let Some(a) = f.artist.as_deref().filter(|a| !a.trim().is_empty()) {
                artist_set.insert(a.to_string());
                if let Some(al) = f.album.as_deref().filter(|al| !al.trim().is_empty()) {
                    album_set.insert((a.to_string(), al.to_string()));
                }
            }
        }
        (
            data::export_meta_artists(lib, &artist_set),
            data::export_meta_albums(lib, &album_set),
        )
    } else {
        (Vec::new(), Vec::new())
    };

    // Saved radio stations (by id).
    let stations = if accepts_v3 && !sel.stations.is_empty() {
        data::export_stations(lib, &sel.stations)
    } else {
        Vec::new()
    };

    // Library-data blobs.
    let library = LibraryBlobs {
        favorites: sel
            .include_favorites
            .then(|| data::export_favorites(lib, &base).unwrap_or_default()),
        // Specific playlists (from a detail share) take precedence over the
        // "all playlists" switch.
        playlists: if !sel.playlist_ids.is_empty() {
            Some(data::export_playlists_for(lib, &base, &sel.playlist_ids))
        } else {
            sel.include_playlists
                .then(|| data::export_playlists_user(lib, &base).unwrap_or_default())
        },
        podcasts: if !sel.podcast_feeds.is_empty() || !sel.podcast_episodes.is_empty() {
            let mut pcs = data::export_podcasts_for(lib, &sel.podcast_feeds);
            for pc in data::export_podcast_episodes(lib, &sel.podcast_episodes) {
                if !pcs.iter().any(|p| p.feed_url == pc.feed_url) {
                    pcs.push(pc);
                }
            }
            Some(pcs)
        } else {
            sel.include_podcasts
                .then(|| data::export_podcasts(lib).unwrap_or_default())
        },
        categories: (sel.include_categories || sel.include_metadata)
            .then(|| data::export_categories(lib, &base).unwrap_or_default()),
        eq: sel
            .include_eq
            .then(|| data::export_eq(lib, &base).unwrap_or_default()),
    };

    Ok(ShareManifest {
        schema: SCHEMA_VERSION,
        device_name: lib
            .get_setting("sync_device_name")
            .ok()
            .flatten()
            .unwrap_or_else(super::default_device_name),
        files,
        yt,
        yt_live,
        library,
        meta_artists,
        meta_albums,
        stations,
        recordings,
        memos,
        total_size,
    })
}

/// Absolute track paths belonging to an [`Area`] (concerts / audiobooks),
/// expanding folder/album/artist marks down to individual tracks.
fn area_track_paths(lib: &Library, area: Area, tracks: &[crate::model::Track]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for (scope, key, _title, _is_dir) in lib.area_entries(area, true, true) {
        match scope.as_str() {
            "track" => {
                out.insert(key);
            }
            "folder" => {
                let prefix = key.trim_end_matches('/').to_string();
                for t in tracks {
                    if t.path.starts_with(&format!("{prefix}/")) {
                        out.insert(t.path.clone());
                    }
                }
            }
            "album" => {
                if let Some((artist, album)) = key.split_once('\u{1}') {
                    out.extend(lib.album_track_paths(artist, album).unwrap_or_default());
                } else {
                    out.extend(lib.album_track_paths_by_name(&key).unwrap_or_default());
                }
            }
            "artist" => {
                for album in lib.albums_of_artist(&key).unwrap_or_default() {
                    out.extend(lib.album_track_paths(&key, &album).unwrap_or_default());
                }
            }
            _ => {}
        }
    }
    out.into_iter().collect()
}

fn yt_video_to_rec(v: YtVideo) -> YtVideoRec {
    YtVideoRec {
        video_id: v.video_id,
        title: v.title,
        url: v.url,
        duration: v.duration,
    }
}

fn yt_song_rec(lib: &Library, video_id: &str) -> YtVideoRec {
    let title = lib
        .yt_title(video_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| video_id.to_string());
    YtVideoRec {
        video_id: video_id.to_string(),
        title,
        url: youtube::watch_url(video_id),
        duration: lib.yt_duration(video_id).ok().flatten(),
    }
}

// ---------------------------------------------------------------------------
// Summarisation: artist → album → track
// ---------------------------------------------------------------------------

/// One album of an [`ArtistGroup`]; `idxs` are positions in the file list the
/// grouping was built from.
#[derive(Debug, Clone)]
pub struct AlbumGroup {
    pub album: String,
    pub idxs: Vec<usize>,
    pub size: u64,
}

/// All files of one artist, split into albums plus the album-less leftovers.
#[derive(Debug, Clone)]
pub struct ArtistGroup {
    /// `None` for files without an artist tag (voice memos, loose files, …).
    pub artist: Option<String>,
    pub albums: Vec<AlbumGroup>,
    /// Indices of this artist's files that carry no album tag.
    pub loose: Vec<usize>,
    pub tracks: usize,
    pub size: u64,
}

impl ArtistGroup {
    /// Every file index of this group — albums first (in album order), then the
    /// album-less ones.
    pub fn idxs(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.tracks);
        for a in &self.albums {
            out.extend_from_slice(&a.idxs);
        }
        out.extend_from_slice(&self.loose);
        out
    }
}

/// Trimmed tag value, treating empty/whitespace as absent.
fn tag(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Groups files into artist → album → track, preserving first-seen order on
/// every level.
///
/// Both ends of a share render the offer from this: sender and receiver then
/// describe the same transfer the same way — as the albums and artists it was
/// started from, instead of a flat list of hundreds of file names.
pub fn group_files<'a>(files: impl IntoIterator<Item = &'a ManifestFile>) -> Vec<ArtistGroup> {
    let mut groups: Vec<ArtistGroup> = Vec::new();
    // Key → position, so grouping stays linear even for a whole-library offer.
    let mut by_artist: HashMap<Option<String>, usize> = HashMap::new();
    let mut by_album: HashMap<(usize, String), usize> = HashMap::new();

    for (i, f) in files.into_iter().enumerate() {
        let artist = tag(&f.artist).map(str::to_string);
        let ai = *by_artist.entry(artist.clone()).or_insert_with(|| {
            groups.push(ArtistGroup {
                artist,
                albums: Vec::new(),
                loose: Vec::new(),
                tracks: 0,
                size: 0,
            });
            groups.len() - 1
        });
        groups[ai].tracks += 1;
        groups[ai].size += f.size;

        match tag(&f.album) {
            Some(album) => {
                let bi = *by_album.entry((ai, album.to_string())).or_insert_with(|| {
                    groups[ai].albums.push(AlbumGroup {
                        album: album.to_string(),
                        idxs: Vec::new(),
                        size: 0,
                    });
                    groups[ai].albums.len() - 1
                });
                groups[ai].albums[bi].idxs.push(i);
                groups[ai].albums[bi].size += f.size;
            }
            None => groups[ai].loose.push(i),
        }
    }
    groups
}

// ---------------------------------------------------------------------------
// Receiver: classification (dedup / collision)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    /// No local file at this path.
    New,
    /// Local file has the same quick-hash — the receiver already has it.
    AlreadyHave,
    /// A *different* local file exists at this path — accepting would overwrite it.
    Collision,
}

#[derive(Debug, Clone)]
pub struct FileReview {
    pub file: ManifestFile,
    pub status: FileStatus,
    /// Default selection: New = on, AlreadyHave/Collision = off.
    pub selected: bool,
}

/// Classifies each manifest file against the local music folder.
pub fn review_files(lib: &Library, manifest: &ShareManifest) -> Vec<FileReview> {
    let base = data::music_dir(lib);
    manifest
        .files
        .iter()
        .map(|f| {
            // A memo lands in the memo store, not the music folder — compare
            // against the file it would actually replace, so an accepted
            // overwrite is always one the review showed as such.
            let local = match f.rel_path.strip_prefix(MEMO_PREFIX) {
                Some(name) => crate::core::mic::memos_dir()
                    .join(name)
                    .to_string_lossy()
                    .into_owned(),
                None => data::resolve(&f.rel_path, &base),
            };
            let status = match quick_hash(Path::new(&local)) {
                Ok((_, h)) if h == f.quick_hash => FileStatus::AlreadyHave,
                Ok(_) => FileStatus::Collision, // exists, different content
                Err(_) => FileStatus::New,      // no local file
            };
            FileReview {
                file: f.clone(),
                selected: matches!(status, FileStatus::New),
                status,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Receiver: apply an accepted manifest
// ---------------------------------------------------------------------------

/// Applies an accepted manifest into `lib`. The audio bytes were already
/// transferred to the music folder by the worker; this applies the library-data
/// blobs (gated per facet by `decision`) and the YouTube items (only when local
/// YouTube is enabled). `decision.files` is honoured by the worker, not here.
/// Registers the **file-dependent** content (timeshift recordings + voice
/// memos) whose audio has already landed locally. Idempotent (skips rows whose
/// file is missing, and the DB inserts dedupe), so it is safe to call twice:
/// the server-as-receiver applies the rest of the manifest at accept time but
/// re-runs this once the peer's upload finished. Returns `(recordings, memos)`.
pub fn apply_files(lib: &Library, manifest: &ShareManifest) -> (usize, usize) {
    let base = data::music_dir(lib);
    let recordings = data::import_recordings(lib, &base, &manifest.recordings);
    let memos = data::import_memos(lib, &manifest.memos);
    (recordings, memos)
}

pub fn apply_manifest(
    lib: &Library,
    manifest: &ShareManifest,
    decision: &ShareDecision,
) -> Result<ImportStats> {
    let base = data::music_dir(lib);
    let mut stats = ImportStats::default();

    if decision.favorites
        && let Some(favs) = &manifest.library.favorites
    {
        stats.favorites = data::import_favorites(lib, &base, favs);
    }
    if decision.playlists
        && let Some(pls) = &manifest.library.playlists
    {
        stats.playlists = data::import_playlists(lib, &base, pls);
    }
    if decision.podcasts
        && let Some(pcs) = &manifest.library.podcasts
    {
        stats.podcasts = data::import_podcasts(lib, pcs);
    }
    if decision.categories
        && let Some(cats) = &manifest.library.categories
    {
        stats.categories = data::import_categories(lib, &base, cats);
    }
    if decision.eq
        && let Some(eqs) = &manifest.library.eq
    {
        stats.eq = data::import_eq(lib, &base, eqs);
    }

    // Metadata (artist photos, album covers + year) — applied automatically: it
    // only enriches the files that were just transferred, never overwrites audio.
    stats.meta = data::import_meta_artists(lib, &manifest.meta_artists)
        + data::import_meta_albums(lib, &manifest.meta_albums);

    // Saved radio stations.
    stats.stations = data::import_stations(lib, &manifest.stations);

    // File-dependent content (timeshift recordings, voice memos): only registers
    // the rows whose audio already arrived. On the client-as-receiver that is
    // true here (files downloaded first); the server-as-receiver re-runs
    // [`apply_files`] once the upload finished (see the TransferDone handler).
    let (rec, memo) = apply_files(lib, manifest);
    stats.recordings = rec;
    stats.memos = memo;

    // YouTube only if this device has it enabled.
    let yt_enabled = lib.get_setting("youtube_enabled").ok().flatten().as_deref() == Some("1");
    if yt_enabled {
        for item in &manifest.yt {
            if !decision.yt.contains(&item.id) {
                continue;
            }
            apply_yt_item(lib, item);
            stats.yt += 1;
        }
        for live in &manifest.yt_live {
            if decision.yt_live.contains(&live.video_id)
                && lib
                    .add_live(
                        &live.video_id,
                        &live.title,
                        live.channel.as_deref(),
                        live.thumbnail.as_deref(),
                    )
                    .is_ok()
            {
                stats.yt += 1;
            }
        }
    }

    Ok(stats)
}

fn apply_yt_item(lib: &Library, item: &ManifestYt) {
    match item.kind {
        YtKind::Channel => {
            if let Ok(new_id) = lib.subscribe_channel(&item.id, &item.title, &item.url, None) {
                let videos: Vec<YtVideo> = item
                    .items
                    .iter()
                    .map(|v| YtVideo {
                        video_id: v.video_id.clone(),
                        title: v.title.clone(),
                        url: v.url.clone(),
                        duration: v.duration,
                        published: None,
                        thumbnail: None,
                    })
                    .collect();
                let _ = lib.set_channel_videos(new_id, &videos);
            }
        }
        YtKind::Playlist => {
            let paths: Vec<String> = item
                .items
                .iter()
                .map(|v| youtube::yt_path(&v.video_id))
                .collect();
            let _ = lib.replace_yt_playlist(&item.id, &item.title, &paths);
            for v in &item.items {
                let _ = lib.set_yt_meta(&v.video_id, &v.title, v.duration);
            }
        }
        YtKind::Song => {
            for v in &item.items {
                let _ = lib.set_yt_meta(&v.video_id, &v.title, v.duration);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Human-readable byte size (binary units, 1 decimal above KiB).
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A schema-3 peer that reported YouTube disabled at pairing (the v3 content
    /// blocks are allowed) — the common case for these tests.
    fn caps() -> crate::core::sync::protocol::Capabilities {
        crate::core::sync::protocol::Capabilities {
            schema: SCHEMA_VERSION,
            youtube_enabled: false,
        }
    }

    fn music_dir_with(tag: &str, files: &[(&str, &[u8])]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("emilia-share-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            let p = dir.join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::File::create(&p).unwrap().write_all(bytes).unwrap();
        }
        dir
    }

    fn mf(rel: &str, artist: Option<&str>, album: Option<&str>, size: u64) -> ManifestFile {
        ManifestFile {
            rel_path: rel.into(),
            size,
            quick_hash: String::new(),
            title: rel.into(),
            artist: artist.map(str::to_string),
            album: album.map(str::to_string),
            duration_ms: None,
        }
    }

    #[test]
    fn group_files_builds_artist_album_tree_in_first_seen_order() {
        let files = vec![
            mf("h/rek/01.mp3", Some("Helden"), Some("Reklamation"), 10),
            mf("hosen/kuss/01.mp3", Some("Hosen"), Some("Kuss"), 20),
            mf("h/rek/02.mp3", Some("Helden"), Some("Reklamation"), 30),
            mf("hosen/opium/01.mp3", Some("Hosen"), Some("Opium"), 40),
            mf("hosen/single.mp3", Some("Hosen"), None, 50),
            mf("memo.ogg", None, None, 60),
        ];
        let g = group_files(&files);

        assert_eq!(g.len(), 3);
        assert_eq!(g[0].artist.as_deref(), Some("Helden"));
        assert_eq!(g[0].tracks, 2);
        assert_eq!(g[0].size, 40);
        assert_eq!(g[0].albums.len(), 1);
        assert_eq!(g[0].albums[0].idxs, vec![0, 2]);

        // Second artist keeps album order, and the album-less track stays loose.
        assert_eq!(g[1].artist.as_deref(), Some("Hosen"));
        assert_eq!(g[1].tracks, 3);
        let albums: Vec<&str> = g[1].albums.iter().map(|a| a.album.as_str()).collect();
        assert_eq!(albums, vec!["Kuss", "Opium"]);
        assert_eq!(g[1].loose, vec![4]);
        assert_eq!(g[1].idxs(), vec![1, 3, 4]);

        // Untagged files land in their own trailing group.
        assert_eq!(g[2].artist, None);
        assert_eq!(g[2].loose, vec![5]);
        assert_eq!(g[2].size, 60);
    }

    #[test]
    fn group_files_treats_blank_tags_as_missing() {
        let files = vec![mf("x.mp3", Some("  "), Some(""), 7)];
        let g = group_files(&files);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].artist, None);
        assert!(g[0].albums.is_empty());
        assert_eq!(g[0].loose, vec![0]);
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn build_manifest_selects_album_and_keeps_yt_for_the_receiver_to_decide() {
        let dir = music_dir_with("album", &[("a/x.mp3", b"hello-x"), ("a/y.mp3", b"hello-y")]);
        let base = dir.to_string_lossy().to_string();
        let lib = Library::open_in_memory().unwrap();
        lib.set_setting("music_dir", &base).unwrap();
        for name in ["x", "y"] {
            let t = crate::model::Track {
                path: dir
                    .join(format!("a/{name}.mp3"))
                    .to_string_lossy()
                    .into_owned(),
                title: name.to_string(),
                artist: Some("Artist".into()),
                album: Some("Album".into()),
                ..Default::default()
            };
            lib.upsert_track(&t).unwrap();
        }
        let sel = Selection {
            albums: vec![("Artist".into(), "Album".into())],
            yt_songs: vec!["abc".into()],
            include_favorites: true,
            ..Default::default()
        };
        let m = build_manifest(&lib, &sel, &caps()).unwrap();
        assert_eq!(m.files.len(), 2, "both album tracks");
        assert!(m.files.iter().all(|f| !f.rel_path.starts_with('/')));
        assert!(m.total_size > 0);
        // The peer's pairing-time capability may be stale: the receiver gates.
        assert_eq!(m.yt.len(), 1, "YT offered even if the peer reported it off");
        assert!(m.library.favorites.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A subscription and a live stream picked on one device end up in the
    /// other's YouTube section — only while YouTube is on there.
    #[test]
    fn youtube_subscription_and_live_stream_round_trip() {
        let sender = Library::open_in_memory().unwrap();
        let cid = sender
            .subscribe_channel("@handle", "Kanal", "https://www.youtube.com/@handle", None)
            .unwrap();
        sender
            .add_live(
                "live1",
                "Lofi Radio",
                Some("Girl"),
                Some("/home/x/.cache/thumb.jpg"),
            )
            .unwrap();
        sender.add_live("live2", "Other", None, None).unwrap();
        let sel = Selection {
            yt_channels: vec![cid],
            yt_live: vec!["live1".into()],
            ..Default::default()
        };
        let m = build_manifest(&sender, &sel, &caps()).unwrap();
        assert!(!m.is_empty());
        assert_eq!(m.yt.len(), 1);
        // The id it is stored under, not a URL fallback.
        assert_eq!(m.yt[0].id, "@handle");
        assert_eq!(m.yt_live.len(), 1);
        assert_eq!(m.yt_live[0].video_id, "live1");
        assert_eq!(
            m.yt_live[0].thumbnail, None,
            "a local cache path stays home"
        );

        // Through the wire format, as the peer receives it.
        let m: ShareManifest = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        let decision = ShareDecision {
            accept: true,
            yt: vec!["@handle".into()],
            yt_live: vec!["live1".into()],
            ..Default::default()
        };

        let off = Library::open_in_memory().unwrap();
        let stats = apply_manifest(&off, &m, &decision).unwrap();
        assert_eq!(stats.yt, 0);
        assert!(off.channels().unwrap().is_empty());
        assert!(off.live_streams().unwrap().is_empty());

        let on = Library::open_in_memory().unwrap();
        on.set_setting("youtube_enabled", "1").unwrap();
        let stats = apply_manifest(&on, &m, &decision).unwrap();
        assert_eq!(stats.yt, 2);
        let channels = on.channels().unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].1, "Kanal");
        let live = on.live_streams().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].title, "Lofi Radio");
        assert_eq!(live[0].channel.as_deref(), Some("Girl"));
    }

    /// An offer from an Emilia without live streams still parses.
    #[test]
    fn manifest_without_live_streams_parses() {
        let m: ShareManifest =
            serde_json::from_str(r#"{"schema":3,"device_name":"old","total_size":0}"#).unwrap();
        assert!(m.yt_live.is_empty());
        let d: ShareDecision = serde_json::from_str(r#"{"accept":true}"#).unwrap();
        assert!(d.yt_live.is_empty());
    }

    #[test]
    fn schema2_peer_gets_no_v3_content() {
        let dir = music_dir_with("v2gate", &[("Streaming/r.opus", b"rec")]);
        let base = dir.to_string_lossy().to_string();
        let lib = Library::open_in_memory().unwrap();
        lib.set_setting("music_dir", &base).unwrap();
        let rec_path = dir.join("Streaming/r.opus").to_string_lossy().into_owned();
        lib.add_recording(&rec_path, None, "S", None, false)
            .unwrap();
        let rid = lib.recordings().unwrap()[0].id;
        lib.add_stream("R", "http://x", None, None, None, None, None)
            .unwrap();
        let sid = lib.streams().unwrap()[0].id;
        let sel = Selection {
            recordings: vec![rid],
            stations: vec![sid],
            ..Default::default()
        };
        // A schema-2 peer must not receive the v3 content blocks.
        let v2 = crate::core::sync::protocol::Capabilities {
            schema: 2,
            youtube_enabled: false,
        };
        let m2 = build_manifest(&lib, &sel, &v2).unwrap();
        assert!(m2.stations.is_empty(), "no stations for a schema-2 peer");
        assert!(
            m2.recordings.is_empty(),
            "no recordings for a schema-2 peer"
        );
        // A schema-3 peer gets them.
        let m3 = build_manifest(&lib, &sel, &caps()).unwrap();
        assert_eq!(m3.stations.len(), 1);
        assert_eq!(m3.recordings.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recording_share_includes_file_and_row() {
        let dir = music_dir_with("rec", &[("Streaming/r.opus", b"recording-bytes")]);
        let base = dir.to_string_lossy().to_string();
        let lib = Library::open_in_memory().unwrap();
        lib.set_setting("music_dir", &base).unwrap();
        let rec_path = dir.join("Streaming/r.opus").to_string_lossy().into_owned();
        lib.add_recording(&rec_path, Some("Artist"), "Song", Some("Radio"), false)
            .unwrap();
        let rid = lib.recordings().unwrap()[0].id;
        let m = build_manifest(
            &lib,
            &Selection {
                recordings: vec![rid],
                ..Default::default()
            },
            &caps(),
        )
        .unwrap();
        assert_eq!(m.recordings.len(), 1);
        assert_eq!(m.recordings[0].rel_path, "Streaming/r.opus");
        assert_eq!(m.recordings[0].title, "Song");
        // The audio rides along as a normal file.
        assert!(m.files.iter().any(|f| f.rel_path == "Streaming/r.opus"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn memo_share_is_memo_prefixed() {
        let dir = music_dir_with("memo", &[("voice.opus", b"memo-bytes")]);
        let base = dir.to_string_lossy().to_string();
        let lib = Library::open_in_memory().unwrap();
        lib.set_setting("music_dir", &base).unwrap();
        // The memo file sits anywhere readable; build_manifest hashes m.path
        // directly and only the basename + memo prefix go on the wire.
        let memo_path = dir.join("voice.opus").to_string_lossy().into_owned();
        let cid = lib.add_memo_category("Notes").unwrap();
        let mid = lib.add_memo(&memo_path, "My note", Some(cid), 0).unwrap();
        let m = build_manifest(
            &lib,
            &Selection {
                memos: vec![mid],
                ..Default::default()
            },
            &caps(),
        )
        .unwrap();
        assert_eq!(m.memos.len(), 1);
        assert_eq!(m.memos[0].name, "voice.opus");
        assert_eq!(m.memos[0].category.as_deref(), Some("Notes"));
        // The audio rides along, marked with the memo prefix.
        assert!(
            m.files
                .iter()
                .any(|f| f.rel_path == ".emilia-memo/voice.opus")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn review_marks_new_have_and_collision() {
        // Sender side files.
        let sdir = music_dir_with(
            "snd",
            &[
                ("song.mp3", b"the-same-bytes"),
                ("only.mp3", b"only-on-sender"),
            ],
        );
        let slib = Library::open_in_memory().unwrap();
        slib.set_setting("music_dir", &sdir.to_string_lossy())
            .unwrap();
        for name in ["song", "only"] {
            slib.upsert_track(&crate::model::Track {
                path: sdir
                    .join(format!("{name}.mp3"))
                    .to_string_lossy()
                    .into_owned(),
                title: name.into(),
                ..Default::default()
            })
            .unwrap();
        }
        let m = build_manifest(
            &slib,
            &Selection {
                whole_library: true,
                ..Default::default()
            },
            &caps(),
        )
        .unwrap();

        // Receiver: has an identical song.mp3 (AlreadyHave) but a *different* file
        // would have to exist at only.mp3 to be a collision; here only.mp3 is new.
        let rdir = music_dir_with("rcv", &[("song.mp3", b"the-same-bytes")]);
        let rlib = Library::open_in_memory().unwrap();
        rlib.set_setting("music_dir", &rdir.to_string_lossy())
            .unwrap();
        let reviews = review_files(&rlib, &m);
        let by: HashMap<_, _> = reviews
            .iter()
            .map(|r| (r.file.rel_path.clone(), r))
            .collect();
        assert_eq!(by["song.mp3"].status, FileStatus::AlreadyHave);
        assert!(!by["song.mp3"].selected);
        assert_eq!(by["only.mp3"].status, FileStatus::New);
        assert!(by["only.mp3"].selected);

        // Now place a *different* file at song.mp3 → collision, unselected.
        std::fs::File::create(rdir.join("song.mp3"))
            .unwrap()
            .write_all(b"DIFFERENT")
            .unwrap();
        let reviews = review_files(&rlib, &m);
        let song = reviews
            .iter()
            .find(|r| r.file.rel_path == "song.mp3")
            .unwrap();
        assert_eq!(song.status, FileStatus::Collision);
        assert!(!song.selected, "collisions are not selected by default");

        let _ = std::fs::remove_dir_all(sdir);
        let _ = std::fs::remove_dir_all(rdir);
    }
}
