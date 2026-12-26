//! The post-`view_output!()` wiring of the root component, split out of the
//! ~1000-line `init()` for readability. Pure move; `model` is the running
//! `App` (here `self`).

use adw::prelude::*;
use relm4::prelude::*;
use relm4::{adw, gtk};

use crate::core::db::Library;
use crate::i18n::gettext;
use crate::ui::app::{
    ActiveSource, App, AppWidgets, Cmd, Msg, SECTIONS, SORTABLE_SECTIONS, SortCrit, guarded_resume,
    initial_gallery_columns, online_available, relaunch_for_language_change, save_window_state,
    section_meta,
};
use crate::ui::app_playback::{CURRENT_PATH_KEY, CURRENT_POS_KEY, TransportMsg};
use crate::ui::app_settings::SettingMsg;
use crate::ui::app_sort::SortMsg;
use crate::ui::theme::DesignMsg;

/// The settings/state read from the library DB at startup, before the model
/// exists. Produced by [`App::read_init_state`] and destructured back into
/// locals in `init()`, so the model literal stays untouched.
pub(crate) struct InitState {
    pub music_dir: Option<String>,
    pub root_dir: Option<std::path::PathBuf>,
    pub browse_dir: Option<std::path::PathBuf>,
    pub sources: Vec<crate::model::Source>,
    pub first_run: bool,
    pub saved_w: Option<i32>,
    pub saved_h: Option<i32>,
    pub saved_max: bool,
    pub concert_hint_dismissed: bool,
    pub hidden_sections: std::collections::HashSet<String>,
    pub youtube_enabled: bool,
    pub section_order: Vec<&'static str>,
    pub auto_enrich: bool,
    pub repeat_on: bool,
    pub ui_language: String,
    pub sort: std::collections::HashMap<&'static str, (SortCrit, bool)>,
    pub no_group: std::collections::HashMap<&'static str, bool>,
    pub gallery_view: bool,
    pub section_gallery: std::collections::HashMap<&'static str, bool>,
    pub gallery_desc: std::collections::HashMap<&'static str, bool>,
    pub gallery_columns: u32,
    pub recording_buffer_minutes: u32,
    pub saved_section: Option<String>,
    /// How compound artist credits ("A feat. B") are listed. Already applied
    /// process-wide by [`App::read_init_state`]; carried along only so the
    /// settings page can preselect it.
    pub artist_credit_mode: crate::core::artist::CreditMode,
}

/// Mobile top-bar nav icon size for a user offset (-50..=50 %, the mobile-only
/// "Menu icon size" setting). Base is 34 px (see the nav build below).
/// Whether GTK draws with the Cairo software renderer — set by `main` when the
/// Flatpak sandbox has no GPU render node (the phone), or forced by the user.
fn software_rendering() -> bool {
    std::env::var("GSK_RENDERER").is_ok_and(|r| r.eq_ignore_ascii_case("cairo"))
}

/// libadwaita's cards and boxed lists carry a soft drop shadow (two blurred
/// layers, 3 px and 6 px). The Cairo renderer blurs those in software on every
/// frame that touches them, and while scrolling that is every frame: measured on
/// the phone (1080×2400 at scale 2.27) a podcast episode list took 131 ms per
/// frame, 34 ms with the boxed-list shadow gone and 29 ms with sharp outlines
/// instead of all blurred shadows. So under Cairo the shadows keep their
/// outline but lose the blur; the `.osd` variants keep having none.
const SHARP_SHADOWS_CSS: &str = "\
    list.boxed-list, list.content, list.boxed-list-separate > row, .card \
      { box-shadow: 0 0 0 1px alpha(black, 0.03), 0 1px 0 1px alpha(black, 0.07); }\
    .osd list.boxed-list, .osd list.content, .osd list.boxed-list-separate > row, \
    list.osd.boxed-list, list.osd.content, list.boxed-list-separate > row.osd, \
    .osd .card, .card.osd { box-shadow: none; }\
    box.emilia-fastscroll { box-shadow: 0 0 0 1px alpha(black, 0.2); }";

pub(crate) fn mobile_nav_icon_px(offset: i32) -> i32 {
    let f = 1.0 + (offset.clamp(-50, 50) as f64) / 100.0;
    (34.0 * f).round().clamp(10.0, 64.0) as i32
}

/// Re-apply the mobile menu-icon size to the already-built top-bar buttons
/// (each holds a single `gtk::Image`). Used for live updates from settings.
pub(crate) fn apply_menu_icon_scale(top_nav: &gtk::Box, offset: i32) {
    let px = mobile_nav_icon_px(offset);
    let mut child = top_nav.first_child();
    while let Some(c) = child {
        let next = c.next_sibling();
        if let Some(img) = c
            .downcast_ref::<gtk::ToggleButton>()
            .and_then(|b| b.child())
            .and_then(|w| w.downcast::<gtk::Image>().ok())
        {
            img.set_pixel_size(px);
        }
        child = next;
    }
}

impl App {
    /// Read all persisted startup settings from the library DB into an
    /// [`InitState`]. Pure reads (plus a one-time `setup_complete` backfill);
    /// extracted from `init()`'s prologue.
    pub(crate) fn read_init_state(library: &Library) -> InitState {
        let music_dir = library.get_setting("music_dir").ok().flatten();
        let root_dir = music_dir.as_ref().map(std::path::PathBuf::from);
        // Restore the most recently opened folder – only if it still exists
        // and lies under the start folder; otherwise the start folder itself.
        let browse_dir = library
            .get_setting("browse_dir")
            .ok()
            .flatten()
            .map(std::path::PathBuf::from)
            .filter(|p| root_dir.as_ref().is_some_and(|r| p.starts_with(r)) && p.is_dir())
            .or_else(|| root_dir.clone());

        // Additional music sources (local secondary folder / Nextcloud) for the tabs.
        let sources = library.list_sources().unwrap_or_default();

        // First-run setup: shown once when nothing is configured yet. Existing
        // installations (a music folder or sources already set) are silently
        // marked complete instead, so the assistant never appears for them.
        let setup_done = matches!(
            library
                .get_setting("setup_complete")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        );
        let first_run = !setup_done && music_dir.is_none() && sources.is_empty();
        if !setup_done && !first_run {
            let _ = library.set_setting("setup_complete", "1");
        }

        // Most recently saved window size / maximization.
        let saved_w = library
            .get_setting("win_width")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i32>().ok());
        let saved_h = library
            .get_setting("win_height")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i32>().ok());
        let saved_max = matches!(
            library
                .get_setting("win_maximized")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        );
        // Concert options.
        let concert_hint_dismissed = matches!(
            library
                .get_setting("concert_hint_dismissed")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        );
        // Hidden menu items (comma-separated). The old key
        // "concerts_hidden=1" is still honored.
        let mut hidden_sections: std::collections::HashSet<String> = library
            .get_setting("hidden_sections")
            .ok()
            .flatten()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if matches!(
            library
                .get_setting("concerts_hidden")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        ) {
            hidden_sections.insert("concerts".to_string());
        }
        // YouTube is an opt-in feature (off by default; may be restricted in some
        // countries). The yt-dlp extractor is bundled in the Flatpak. When
        // disabled, hide its section – toggling the setting adds/removes "youtube"
        // from `hidden_sections`.
        let youtube_enabled = matches!(
            library
                .get_setting("youtube_enabled")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        );
        if !youtube_enabled {
            hidden_sections.insert("youtube".to_string());
        }
        // Menu order (comma-separated stack names). Unknown names are
        // discarded, new sections appended at the end in default order – so
        // future menu items appear automatically.
        let mut section_order: Vec<&'static str> = library
            .get_setting("section_order")
            .ok()
            .flatten()
            .map(|s| {
                s.split(',')
                    .filter_map(|name| {
                        SECTIONS
                            .iter()
                            .find(|(n, _, _)| *n == name.trim())
                            .map(|(n, _, _)| *n)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Insert sections missing from the saved order at their SECTIONS-relative
        // position — right after the nearest preceding section already present —
        // instead of appending. So a newly added category (e.g. Singles between
        // Artists and Albums) lands next to its neighbours, not at the very end.
        for (i, (name, _, _)) in SECTIONS.iter().enumerate() {
            if section_order.contains(name) {
                continue;
            }
            let insert_at = SECTIONS[..i]
                .iter()
                .rev()
                .find_map(|(prev, _, _)| section_order.iter().position(|n| n == prev))
                .map_or(section_order.len(), |pos| pos + 1);
            section_order.insert(insert_at, *name);
        }
        // Automatic online fetch (default: on; only "0" turns it off).
        let auto_enrich = !matches!(
            library.get_setting("auto_enrich").ok().flatten().as_deref(),
            Some("0")
        );
        // Repeat state (default: off).
        let repeat_on = matches!(
            library.get_setting("repeat").ok().flatten().as_deref(),
            Some("1")
        );
        // Display language (default: system locale). It already took effect
        // at startup in `main` via `i18n::init`; here only for the display in
        // the settings switcher.
        let ui_language = library
            .get_setting("ui_language")
            .ok()
            .flatten()
            .unwrap_or_else(|| "system".to_string());
        // Per-section sort (criterion + direction). Each sortable section keeps
        // its own choice in the settings DB ("sort_<section>" / "..._desc").
        let mut sort: std::collections::HashMap<&'static str, (SortCrit, bool)> =
            std::collections::HashMap::new();
        for &section in SORTABLE_SECTIONS {
            let crit = library
                .get_setting(&format!("sort_{section}"))
                .ok()
                .flatten()
                .map(|s| SortCrit::from_key(&s));
            let desc = matches!(
                library
                    .get_setting(&format!("sort_{section}_desc"))
                    .ok()
                    .flatten()
                    .as_deref(),
                Some("1")
            );
            // Only store a non-default entry, so `sort_for` keeps its fallback.
            if crit.is_some() || desc {
                sort.insert(section, (crit.unwrap_or(SortCrit::Name), desc));
            }
        }
        // Memos default to newest-first (recording date, descending) – unlike the
        // generic name-ascending fallback – unless the user chose otherwise above.
        sort.entry("memo").or_insert((SortCrit::Release, true));
        // Favorites default to the manual drag order, not name-ascending.
        sort.entry("favorites").or_insert((SortCrit::Manual, false));
        // Per-section "no grouping" flag ("nogroup_<section>"); default grouped.
        let mut no_group: std::collections::HashMap<&'static str, bool> =
            std::collections::HashMap::new();
        for &section in SORTABLE_SECTIONS {
            if matches!(
                library
                    .get_setting(&format!("nogroup_{section}"))
                    .ok()
                    .flatten()
                    .as_deref(),
                Some("1")
            ) {
                no_group.insert(section, true);
            }
        }
        // Gallery view (default: off) and tiles/row (default: 3 mobile / 4 desktop).
        let gallery_view = matches!(
            library
                .get_setting("gallery_view")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        );
        // Per-section gallery override ("gallery_<section>"): a stored "0"/"1"
        // pins that section to list/gallery regardless of the global flag; an
        // absent entry follows the global `gallery_view`.
        let mut section_gallery: std::collections::HashMap<&'static str, bool> =
            std::collections::HashMap::new();
        for &section in SORTABLE_SECTIONS {
            match library
                .get_setting(&format!("gallery_{section}"))
                .ok()
                .flatten()
                .as_deref()
            {
                Some("1") => {
                    section_gallery.insert(section, true);
                }
                Some("0") => {
                    section_gallery.insert(section, false);
                }
                _ => {}
            }
        }
        // Per-section "Show description" ("gallery_desc_<section>"): only a
        // stored "0" hides the tile titles; absent means shown.
        let mut gallery_desc: std::collections::HashMap<&'static str, bool> =
            std::collections::HashMap::new();
        for &section in SORTABLE_SECTIONS {
            if library
                .get_setting(&format!("gallery_desc_{section}"))
                .ok()
                .flatten()
                .as_deref()
                == Some("0")
            {
                gallery_desc.insert(section, false);
            }
        }
        // Tiles per row (2–8). Initial default depends on the form factor:
        // 3 on phone-sized screens, 4 on the desktop (see `initial_gallery_columns`).
        let gallery_columns = library
            .get_setting("gallery_columns")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_else(initial_gallery_columns)
            .clamp(2, 8);
        // Timeshift buffer for stations in minutes (default 5, 0 = off, max. 60).
        let recording_buffer_minutes = library
            .get_setting("recording_buffer_minutes")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(5)
            .min(60);
        // How compound artist credits are listed (split guests / main artist
        // only / as tagged). Applied right here rather than handed to the model
        // first: the artist views are built further down in `init()`, and the
        // splitting happens deep in the library queries, which have no access to
        // the UI settings.
        let artist_credit_mode = crate::core::artist::CreditMode::from_key(
            library
                .get_setting("artist_credit_mode")
                .ok()
                .flatten()
                .unwrap_or_default()
                .as_str(),
        );
        crate::core::artist::set_credit_mode(artist_credit_mode);

        // Most recently open navigation item (only allow valid section names).
        let saved_section = library
            .get_setting("active_section")
            .ok()
            .flatten()
            .filter(|s| SECTIONS.iter().any(|(name, _, _)| name == s));

        InitState {
            music_dir,
            root_dir,
            browse_dir,
            sources,
            first_run,
            saved_w,
            saved_h,
            saved_max,
            concert_hint_dismissed,
            hidden_sections,
            youtube_enabled,
            section_order,
            auto_enrich,
            repeat_on,
            ui_language,
            sort,
            no_group,
            gallery_view,
            section_gallery,
            gallery_desc,
            gallery_columns,
            recording_buffer_minutes,
            saved_section,
            artist_credit_mode,
        }
    }

    /// Brings the extracted page components (podcasts / YouTube / stream) up to
    /// the current chrome state, seeds the memo categories, and kicks off the
    /// startup background work — the library scan, the optional YouTube refresh,
    /// and the remote re-index. Called from `init` once `model` is built, before
    /// `view_output!` (it touches no widgets).
    pub(crate) fn startup_configure(
        &mut self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        // Bring the PodcastsPage component up to the current chrome state. The
        // final `SetGalleryView` triggers exactly one (correctly-moded) reload.
        {
            use crate::ui::podcasts_page::PodcastsInput as PI;
            self.podcasts_page.emit(PI::SetWindow(root.clone()));
            self.podcasts_page.emit(PI::SetMobile(self.is_mobile()));
            self.podcasts_page
                .emit(PI::SetGalleryColumns(self.libview.gallery_columns));
            self.podcasts_page
                .emit(PI::SetGalleryView(self.libview.gallery_view));
        }
        // Same for the YtPage component.
        {
            use crate::ui::yt_page::YtInput as YI;
            self.yt_page.emit(YI::SetWindow(root.clone()));
            self.yt_page.emit(YI::SetMobile(self.is_mobile()));
            self.yt_page
                .emit(YI::SetGalleryColumns(self.libview.gallery_columns));
            self.yt_page
                .emit(YI::SetGalleryView(self.libview.gallery_view));
        }
        self.fm_page
            .emit(crate::ui::fm_page::FmInput::SetWindow(root.clone()));
        // FM radio shows only where the platform supports it. The tuner check
        // is a single ioctl; whether the sound server carries the tuner's
        // sound takes a moment to ask, so that runs off the GTK thread and
        // the section appears when it is confirmed.
        if crate::core::fm::tuner_present() {
            let input = sender.input_sender().clone();
            std::thread::spawn(move || {
                let ok = crate::core::fm::probe_support();
                input.emit(Msg::Fm(crate::ui::app_fm::FmMsg::Supported(ok)));
            });
        }
        // Bring the StreamPage component up to the current chrome state + load.
        {
            use crate::ui::stream_page::StreamInput as SI;
            self.stream_page.emit(SI::SetWindow(root.clone()));
            self.stream_page.emit(SI::SetMobile(self.is_mobile()));
            self.stream_page.emit(SI::SetBufferMinutes(
                self.streaming.recording_buffer_minutes,
            ));
            self.stream_page.emit(SI::Reload);
            self.stream_page.emit(SI::ReloadRecordings);
            self.stream_page.emit(SI::ReloadHeard);
        }
        // Seed the starter memo categories once (localized; i18n is ready here),
        // then load categories + memos for the Memo page.
        {
            let names = [gettext("Idea"), gettext("Task"), gettext("Note")];
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let _ = self.library.seed_memo_categories(&refs);
            // One-time: the former default "Music" category was dropped from the
            // seed set; remove an existing one (its memos fall back to General).
            if self
                .library
                .get_setting("memo_music_default_removed")
                .ok()
                .flatten()
                .is_none()
            {
                let music = gettext("Music");
                for c in self
                    .library
                    .memo_categories()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| c.name == music)
                {
                    let _ = self.library.delete_memo_category(c.id);
                }
                let _ = self.library.set_setting("memo_music_default_removed", "1");
            }
        }
        self.reload_memo_categories(sender);
        self.reload_memos(sender);
        // (Statistics build themselves in the StatsPage component's init; the
        // podcast feed-image cache runs in the PodcastsPage component's init; the
        // station-logo cache runs in the StreamPage component's init.)
        // YouTube (optional, opt-in): load the subscribed channels; yt-dlp and
        // the newest videos are refreshed in `on_startup_online`.
        if self.youtube.enabled {
            self.yt_page.emit(crate::ui::yt_page::YtInput::Reload);
        }
        // Automatically read the library at startup and – on Wi-Fi/LAN and
        // with the switch enabled – fetch missing covers/metadata in the background.
        self.start_scan(sender, true, false);
        // The network-dependent part (yt-dlp/channel refresh, remote re-index)
        // runs once a connection is reported — at once, or as soon as the
        // Flatpak's network portal has answered. Never while offline, so a launch
        // without a connection spins up no pointless workers.
        let input = sender.input_sender().clone();
        crate::ui::app_helpers::when_online(move || {
            let _ = input.send(Msg::StartupOnline);
        });
    }

    /// First network availability after launch (see [`Self::startup_configure`]).
    pub(crate) fn on_startup_online(&mut self, sender: &ComponentSender<Self>) {
        // YouTube (optional, opt-in): verify/refresh yt-dlp and the newest videos
        // in the background. yt-dlp is re-fetched once per new app version
        // (YouTube changes frequently break older versions).
        if self.youtube.enabled {
            sender.spawn_oneshot_command(move || {
                let Ok(lib) = Library::open() else {
                    return Cmd::YtReload;
                };
                if !crate::core::youtube::available() {
                    return Cmd::YtReload;
                }
                let prev = lib.get_setting("yt_dlp_app_version").ok().flatten();
                let cur = env!("CARGO_PKG_VERSION");
                if prev.as_deref() != Some(cur) {
                    let _ = crate::core::youtube::update_ytdlp();
                    // Marked only once the refresh could actually run: with no
                    // managed copy on disk the weekly auto-update never takes
                    // over, so a burnt attempt would leave the install stuck on
                    // the bundled baseline until the next app version.
                    let _ = lib.set_setting("yt_dlp_app_version", cur);
                }
                crate::core::pool::for_each(
                    &lib.channels().unwrap_or_default(),
                    crate::ui::yt_channels::CHANNEL_REFRESH_THREADS,
                    |_, (id, title, url, thumb, _)| {
                        if let Ok(lib) = Library::open() {
                            crate::ui::yt_page::ensure_channel_image(
                                &lib,
                                *id,
                                title,
                                thumb.as_deref(),
                            );
                        }
                        let _ = crate::ui::yt_page::refresh_channel_videos(*id, title, url);
                    },
                );
                Cmd::YtReload
            });
        }
        // Podcasts: pull new episodes of every subscription in the background,
        // like the YouTube channels above — otherwise they only ever arrived
        // via the refresh button, and "Newest" (the last month) ran dry.
        self.podcasts_page
            .emit(crate::ui::podcasts_page::PodcastsInput::RefreshInBackground);
        // Check the remote sources for new content (silent, non-manual: respects
        // the auto-enrich setting).
        self.reindex_cloud_sources(sender, false);
        // A startup scan that finished before the connection was known skipped
        // its online enrichment; catch up on it now.
        if !self.scanning
            && self.enrich_state.auto_enrich
            && !self.enrich_state.enriching
            && self.files.music_dir.is_some()
        {
            self.run_enrich(sender, false, false);
        }
    }

    /// Wires up everything that needs the built `widgets`: seek-bar/chapter
    /// hover, scroll restore, the adaptive breakpoint, the icon navigation, and
    /// the window-state restore. The `saved_*` values come from the settings DB
    /// (read in `init()` before the model existed).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_init(
        &mut self,
        widgets: &AppWidgets,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
        saved_w: Option<i32>,
        saved_h: Option<i32>,
        saved_max: bool,
        saved_section: Option<String>,
    ) {
        self.nav.view_stack = widgets.view_stack.clone();
        self.nav.nav_view = widgets.nav_view.clone();
        self.nav.split = widgets.split.clone();
        // Runtime theming: wire the blurred-background layer, then apply the saved
        // scale + design. The UI rides as a *measured* overlay so the window sizes
        // to the content, not to the tiny background texture. `refresh_background`
        // also reapplies colors/scale through the shared choke point.
        self.theme
            .set_bg_widgets(widgets.bg_picture.clone(), widgets.bg_scrim.clone());
        widgets.bg_overlay.set_measure_overlay(&widgets.split, true);
        self.theme.apply_scale_dpi();
        self.refresh_background();
        // Appearance (background + colours) is stored per theme; when the
        // light/dark preference flips, reload the new theme's values and apply
        // them (this also re-resolves the light/dark default background).
        {
            let sender = sender.clone();
            adw::StyleManager::default().connect_dark_notify(move |_| {
                sender.input(Msg::Design(DesignMsg::Reload));
            });
        }
        self.mini.seek_scale = widgets.seek_scale.clone();
        self.mini.chapter_label = widgets.chapter_label.clone();
        self.files.source_tabs = widgets.source_tabs.clone();
        self.rebuild_source_tabs();
        // The banner suggesting a Nextcloud account of Settings › Online
        // Accounts sits below the header; the lookup runs on a worker once the
        // window is up.
        widgets.content_view.add_top_bar(self.cloud_page.widget());
        {
            let cloud = self.cloud_page.sender().clone();
            let window = root.clone();
            gtk::glib::timeout_add_seconds_local_once(2, move || {
                let _ = cloud.send(crate::ui::cloud_page::CloudInput::Suggest { window });
            });
        }
        // Build the sleep-timer popover (presets) onto the header zzz button.
        self.setup_sleep_button(&widgets.sleep_btn, sender);
        // Device picker for playing on network speakers.
        self.setup_cast_button(&widgets.cast_btn, sender);
        // Emilia as a network speaker, if switched on.
        self.apply_dmr(sender);

        // Hover over the seek bar → temporarily show the hovered chapter below the
        // title; on leaving, back to the current chapter (at the
        // playback position). Updates only the label (no view rebuild).
        // A small helper function sets the label from a time value.
        fn show_chapter_at(
            label: &gtk::Label,
            chapters: &std::cell::RefCell<Vec<(i64, String)>>,
            val_ms: i64,
        ) {
            let chaps = chapters.borrow();
            let name = chaps
                .iter()
                .rev()
                .find(|(ms, _)| *ms <= val_ms)
                .map(|(_, n)| n.clone())
                .filter(|n| !n.is_empty());
            match name {
                Some(n) => {
                    label.set_text(&n);
                    label.set_visible(true);
                }
                None => label.set_visible(false),
            }
        }
        {
            let chapters = self.mini.chapters.clone();
            let hovering = self.mini.hovering_seek.clone();
            let scale = widgets.seek_scale.clone();
            let label = widgets.chapter_label.clone();
            let motion = gtk::EventControllerMotion::new();
            {
                let (chapters, scale, label, hovering) = (
                    chapters.clone(),
                    scale.clone(),
                    label.clone(),
                    hovering.clone(),
                );
                motion.connect_motion(move |_, x, _| {
                    if chapters.borrow().is_empty() {
                        return;
                    }
                    let adj = scale.adjustment();
                    let w = scale.width() as f64;
                    let span = adj.upper() - adj.lower();
                    if w <= 0.0 || span <= 0.0 {
                        return;
                    }
                    hovering.set(true);
                    let val = adj.lower() + (x / w).clamp(0.0, 1.0) * span;
                    show_chapter_at(&label, &chapters, val as i64);
                });
            }
            motion.connect_leave(move |_| {
                hovering.set(false);
                // Back to the chapter at the current playback position.
                let pos = scale.adjustment().value() as i64;
                show_chapter_at(&label, &chapters, pos);
            });
            widgets.seek_scale.add_controller(motion);
        }

        // Seek bar: dragging/clicking jumps to the position in the running track.
        // `change-value` fires only on user interaction (not on the
        // programmatic `set_value` of the tick), so there is no tug-of-war.
        {
            let sender = sender.clone();
            widgets.seek_scale.connect_change_value(move |_, _, value| {
                sender.input(Msg::Transport(TransportMsg::Seek(value as i64)));
                gtk::glib::Propagation::Proceed
            });
        }

        // Preserve the scroll position of the overview across navigation:
        // `adw::NavigationView` resets the position to 0 when shown again.
        // Therefore, when returning to the root page, restore the remembered value
        // (slightly delayed, after the re-layout).
        {
            let saved = self.nav.overview_scroll.clone();
            widgets.nav_view.connect_popped(move |nav, _page| {
                // Only when we return to the root overview.
                let is_root = nav
                    .visible_page()
                    .and_then(|p| p.tag())
                    .is_some_and(|t| t == "main");
                if !is_root {
                    return;
                }
                if let Some((sc, value)) = saved.borrow().clone() {
                    // Restore with a short delay (only after the re-layout, which
                    // otherwise resets the scroller to 0); second attempt as
                    // a safeguard against timing fluctuations.
                    for delay in [50u64, 250] {
                        let sc = sc.clone();
                        gtk::glib::timeout_add_local_once(
                            std::time::Duration::from_millis(delay),
                            move || sc.vadjustment().set_value(value),
                        );
                    }
                }
            });
        }

        // Content-header title, centralised so the breakpoint and every
        // navigation callback stay in sync. On the main page (desktop *and*
        // mobile) we show only the current section (category) — no "Emilia" app
        // name — discreetly via the dimmed subtitle slot. On a pushed subpage the
        // desktop shows the page's own title; mobile stays blank (its back arrow
        // gives the context).
        // Narrow mode keeps the same section label: the top icon nav shows it
        // only as an icon, so the label is the one place that spells it out.
        let refresh_title: std::rc::Rc<dyn Fn()> = {
            let win_title = widgets.win_title.clone();
            let nav_view = widgets.nav_view.clone();
            let stack = widgets.view_stack.clone();
            let narrow = self.nav.narrow.clone();
            std::rc::Rc::new(move || {
                let on_main = nav_view
                    .visible_page()
                    .and_then(|p| p.tag())
                    .is_some_and(|t| t == "main");
                if on_main {
                    // The title bar shows just the section (category) name, dimmed
                    // + centred (the empty title hides the bold primary label).
                    win_title.set_title("");
                    let cur = stack.visible_child_name();
                    let cur = cur.as_deref().unwrap_or("files");
                    win_title.set_subtitle(
                        &section_meta(cur)
                            .map(|(l, _)| gettext(l))
                            .unwrap_or_default(),
                    );
                } else if narrow.get() {
                    // Mobile subpage: keep it quiet (the back arrow gives context).
                    win_title.set_title("");
                    win_title.set_subtitle("");
                } else {
                    // Desktop subpage: the pushed page's own title.
                    let t = nav_view
                        .visible_page()
                        .map(|p| p.title().to_string())
                        .unwrap_or_default();
                    win_title.set_title(&t);
                    win_title.set_subtitle("");
                }
            })
        };

        // Adaptive: only at mobile (narrow) width collapse the sidebar and
        // show the top nav. On the desktop the left sidebar remains initially.
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            550.0,
            adw::LengthUnit::Sp,
        ));
        // The desktop spacing between title bar and content is dropped in narrow mode.
        breakpoint.add_setter(
            &widgets.content_overlay,
            "margin-top",
            Some(&0i32.to_value()),
        );
        // The transport bar would otherwise overflow on narrow phones: hide the
        // EQ button there (still reachable via the track's context menu).
        breakpoint.add_setter(&widgets.eq_btn, "visible", Some(&false.to_value()));

        // The sidebar / top-nav / Settings visibility is reconciled in one place
        // from the narrow **and** the nav-hidden state, instead of plain
        // breakpoint setters: when only one menu item is visible the whole
        // navigation is suppressed even on the desktop, and Settings then moves
        // to the title bar. The breakpoint itself only flips the `narrow` flag.
        let apply_chrome: std::rc::Rc<dyn Fn()> = {
            let split = widgets.split.clone();
            // Toggle the scroller (parent of the icon strip), not the strip itself,
            // so a hidden nav leaves no empty scroll area behind.
            let top_nav_scroller = widgets.top_nav_scroller.clone();
            let settings_top = widgets.settings_top_btn.clone();
            let narrow = self.nav.narrow.clone();
            let nav_hidden = self.nav.nav_hidden.clone();
            std::rc::Rc::new(move || {
                let single = nav_hidden.get();
                let narrow = narrow.get();
                // Sidebar gone in narrow mode or when the nav is suppressed.
                let collapsed = narrow || single;
                split.set_collapsed(collapsed);
                split.set_show_sidebar(!collapsed);
                // Top nav only in narrow mode, and never when the nav is hidden.
                top_nav_scroller.set_visible(narrow && !single);
                // Settings sits in the title bar whenever the sidebar is gone.
                settings_top.set_visible(collapsed);
            })
        };
        self.nav.apply_chrome = apply_chrome.clone();
        {
            let narrow = self.nav.narrow.clone();
            let apply = apply_chrome.clone();
            let rt = refresh_title.clone();
            let pods = self.podcasts_page.sender().clone();
            let yt = self.yt_page.sender().clone();
            let stream = self.stream_page.sender().clone();
            breakpoint.connect_apply(move |_| {
                narrow.set(true);
                apply();
                rt();
                let _ = pods.send(crate::ui::podcasts_page::PodcastsInput::SetMobile(true));
                let _ = yt.send(crate::ui::yt_page::YtInput::SetMobile(true));
                let _ = stream.send(crate::ui::stream_page::StreamInput::SetMobile(true));
            });
        }
        {
            let narrow = self.nav.narrow.clone();
            let apply = apply_chrome.clone();
            let rt = refresh_title.clone();
            let pods = self.podcasts_page.sender().clone();
            let yt = self.yt_page.sender().clone();
            let stream = self.stream_page.sender().clone();
            breakpoint.connect_unapply(move |_| {
                narrow.set(false);
                apply();
                rt();
                let _ = pods.send(crate::ui::podcasts_page::PodcastsInput::SetMobile(false));
                let _ = yt.send(crate::ui::yt_page::YtInput::SetMobile(false));
                let _ = stream.send(crate::ui::stream_page::StreamInput::SetMobile(false));
            });
        }
        root.add_breakpoint(breakpoint);

        // Create the icon-only navigation (sidebar + top) in the **saved
        // order** and couple it to the stack. All buttons
        // are created; hidden menu items are merely invisible.
        self.nav.sidebar_nav = widgets.sidebar_nav.clone();
        self.nav.top_nav = widgets.top_nav.clone();
        let mut nav_buttons: Vec<(&'static str, bool, gtk::ToggleButton)> = Vec::new();
        // Mobile menu-icon size: base 34 px, adjusted by the saved offset
        // (-50..=50 %, the mobile-only "Menu icon size" setting).
        let menu_icon_px = mobile_nav_icon_px(
            self.library
                .get_setting("menu_icon_scale")
                .ok()
                .flatten()
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0),
        );
        for (is_sidebar, container) in [
            (true, widgets.sidebar_nav.clone()),
            (false, widgets.top_nav.clone()),
        ] {
            let mut group_leader: Option<gtk::ToggleButton> = None;
            for &name in &self.nav.section_order {
                let Some((label, icon)) = section_meta(name) else {
                    continue;
                };
                let btn = gtk::ToggleButton::builder().build();
                btn.set_visible(
                    !self.nav.hidden_sections.contains(name)
                        && crate::ui::app::section_available(name),
                );
                btn.add_css_class("flat");
                // Highlight the active menu item blue on the icon (CSS `:checked`).
                btn.add_css_class("emilia-nav-btn");
                if is_sidebar {
                    // Desktop sidebar: icon **with label**. A slightly
                    // larger icon (clearly visible, never smaller than the default).
                    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                    let img = gtk::Image::from_icon_name(icon);
                    img.set_pixel_size(22);
                    inner.append(&img);
                    inner.append(&gtk::Label::new(Some(&gettext(label))));
                    btn.set_child(Some(&inner));
                    btn.set_hexpand(true);
                } else {
                    // Mobile top bar: icon only, enlarged a further ~30% (26 → 34px,
                    // ≈2.1× the default) so the menu items are easier to hit on a
                    // phone. The strip lives in a horizontal scroller, so wider
                    // icons just scroll instead of overflowing.
                    let img = gtk::Image::from_icon_name(icon);
                    img.set_pixel_size(menu_icon_px);
                    btn.set_child(Some(&img));
                    btn.set_tooltip_text(Some(&gettext(label)));
                }
                match &group_leader {
                    Some(leader) => btn.set_group(Some(leader)),
                    None => group_leader = Some(btn.clone()),
                }
                {
                    let stack = widgets.view_stack.clone();
                    let nav = widgets.nav_view.clone();
                    let sender = sender.clone();
                    btn.connect_clicked(move |b| {
                        if b.is_active() {
                            // If a subpage (artist/album/track detail) is open in the
                            // content area, close it first – otherwise the section
                            // switch would happen hidden behind it.
                            nav.pop_to_tag("main");
                            stack.set_visible_child_name(name);
                            // Click on the menu item = to the start of the section.
                            if name == "files" {
                                sender.input(Msg::FilesGoStart);
                            }
                        }
                    });
                }
                container.append(&btn);
                nav_buttons.push((name, is_sidebar, btn));
            }
        }
        self.nav.nav_buttons = nav_buttons.clone();
        // Apply the initial navigation visibility (hidden sections + the
        // single-item suppression with Settings moved to the title bar).
        self.refresh_nav_visibility();

        // Desktop sidebar: "Settings" at the very bottom – layout/design like
        // the menu items above (icon + label). A stretchable spacer
        // pushes the button to the bottom end.
        let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        spacer.set_vexpand(true);
        widgets.sidebar_nav.append(&spacer);
        let settings_btn = gtk::Button::builder().build();
        settings_btn.add_css_class("flat");
        settings_btn.set_hexpand(true);
        let settings_inner = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        settings_inner.append(&gtk::Image::from_icon_name("xsi-view-more-symbolic"));
        settings_inner.append(&gtk::Label::new(Some(&gettext("Settings"))));
        settings_btn.set_child(Some(&settings_inner));
        {
            let sender = sender.clone();
            settings_btn.connect_clicked(move |_| sender.input(Msg::OpenSettings));
        }
        widgets.sidebar_nav.append(&settings_btn);

        // The title-bar sort button; its popover is (re)built per section.
        self.nav.sort_btn = widgets.sort_btn.clone();

        // The album & artist overviews are virtualised `CardList`s: they draw
        // their own section headings per row (see `crate::ui::card_list`), so
        // they need no `set_header_func` here.
        let header_func = crate::ui::app_gallery::list_section_header_func;
        // Concert & audiobook entry lists: same alphabetical headings (by name)
        // as the albums; the labels are filled in `load_concerts`/`load_audiobooks`.
        self.concerts
            .concerts_list
            .set_header_func(header_func(self.libview.concert_headers.clone()));
        self.favorites
            .audiobooks_list
            .set_header_func(header_func(self.libview.audiobook_headers.clone()));
        // Favorites/playlists/memo (Recent)/files lists: alphabetical headings by
        // name (filled in their reload functions); same `set_header_func` machinery.
        self.favorites
            .favorites_list
            .set_header_func(header_func(self.libview.favorite_headers.clone()));
        self.playlists
            .playlists_list
            .set_header_func(header_func(self.libview.playlist_headers.clone()));
        self.memo
            .memos_list
            .set_header_func(header_func(self.libview.memo_headers.clone()));
        self.libview
            .entries
            .widget()
            .set_header_func(header_func(self.libview.files_headers.clone()));

        // Set the active button to match the visible stack page and show the name
        // of the menu item discreetly as the subtitle of the header.
        let sync_active =
            |stack: &adw::ViewStack, buttons: &[(&'static str, bool, gtk::ToggleButton)]| {
                let cur = stack.visible_child_name();
                let cur = cur.as_deref().unwrap_or("files");
                for (name, _is_sidebar, btn) in buttons {
                    btn.set_active(*name == cur);
                }
            };
        // Restore the most recently open navigation item – but not a
        // hidden one. As a fallback, fall to the first visible menu item (in the
        // chosen order).
        let restore = saved_section
            .as_deref()
            .filter(|s| !self.nav.hidden_sections.contains(*s))
            .or_else(|| {
                self.nav
                    .section_order
                    .iter()
                    .copied()
                    .find(|n| !self.nav.hidden_sections.contains(*n))
            });
        if let Some(section) = restore {
            widgets.view_stack.set_visible_child_name(section);
        }
        sync_active(&widgets.view_stack, &nav_buttons);
        refresh_title();
        // Build the sort popover for the section shown at startup.
        self.rebuild_sort_menu();
        {
            let stats_sender = self.stats_page.sender().clone();
            let sender = sender.clone();
            let rt = refresh_title.clone();
            widgets
                .view_stack
                .connect_visible_child_notify(move |stack| {
                    sync_active(stack, &nav_buttons);
                    rt();
                    // Rebuild (or hide) the title-bar sort control for the section.
                    sender.input(Msg::Sort(SortMsg::MenuRefresh));
                    // Recompute the statistics fresh when opening the section.
                    if stack.visible_child_name().as_deref() == Some("stats") {
                        stats_sender.emit(crate::ui::stats_page::StatsInput::Refresh);
                    }
                });
        }

        // Shared-header sync: a pushed subpage (album/track list, …) shows a back
        // arrow + the page title in the single header; on the root the back arrow
        // hides and the section name returns as the subtitle. Keeps the top/bottom
        // navigation visible across subpages.
        {
            let back_btn = widgets.nav_back_btn.clone();
            let rt = refresh_title.clone();
            widgets.nav_view.connect_visible_page_notify(move |nv| {
                let on_main = nv
                    .visible_page()
                    .and_then(|p| p.tag())
                    .is_some_and(|t| t == "main");
                back_btn.set_visible(!on_main);
                rt();
            });
        }

        // Swipe-to-go-back on the file system page: a rightward horizontal drag
        // moves one folder up. Capture phase (see `attach_swipe_back`) so it also
        // works when the swipe starts on a row — the row's tap/long-press no
        // longer swallows it. At the root `NavUp` is a no-op.
        crate::ui::app::attach_swipe_back(&widgets.files_page, || true, {
            let sender = sender.clone();
            move || sender.input(Msg::NavUp)
        });

        // Tab carousel: on a category whose page carries a tab menu, a sideways
        // swipe steps through its tabs (Podcasts, Streaming, YouTube, Memo,
        // Statistics …) and wraps around at the ends. Pages without a tab menu
        // never claim the drag, so this is harmless on the plain library
        // sections. "Files" is left out on purpose: there a rightward swipe
        // already means "one folder up" (see above), and the two would fight
        // over the same drag — its source tabs stay tap-only.
        {
            let pages = widgets.view_stack.pages();
            for i in 0..pages.n_items() {
                let Some(page) = pages
                    .item(i)
                    .and_then(|o| o.downcast::<adw::ViewStackPage>().ok())
                else {
                    continue;
                };
                if page.name().as_deref() == Some("files") {
                    continue;
                }
                crate::ui::app::attach_tab_swipe(&page.child());
            }
        }

        // Same swipe-back on the top navigation strip, but only while a subpage
        // is open — on the root the strip keeps its sideways scroll (the gesture
        // does not claim there). Pops the pushed subpage.
        {
            let nav_for_guard = widgets.nav_view.clone();
            let nav_for_pop = widgets.nav_view.clone();
            crate::ui::app::attach_swipe_back(
                &widgets.top_nav_scroller,
                move || {
                    nav_for_guard
                        .visible_page()
                        .and_then(|p| p.tag())
                        .is_none_or(|t| t != "main")
                },
                move || {
                    nav_for_pop.pop();
                },
            );
        }

        // Sideways swipe-to-scroll for the top navigation strip. The icon buttons
        // would otherwise eat the touch and the strip feels stuck whenever a swipe
        // lands on an icon (which is most of the time). This capture-phase drag
        // claims a clearly horizontal swipe and scrolls the strip even when it
        // starts on an icon, while a plain tap still activates the section. Only
        // active on the root, where the swipe-back gesture above stays passive.
        {
            let nav_for_guard = widgets.nav_view.clone();
            crate::ui::app::attach_hscroll_swipe(&widgets.top_nav_scroller, move || {
                nav_for_guard
                    .visible_page()
                    .and_then(|p| p.tag())
                    .is_some_and(|t| t == "main")
            });
        }

        // Restore the window size and save it on close.
        if let (Some(w), Some(h)) = (saved_w, saved_h) {
            root.set_default_size(w, h);
        }
        if saved_max {
            root.maximize();
        }
        let stack_for_close = widgets.view_stack.clone();
        let close_resume = self.transport.close_resume.clone();
        let close_session = self.transport.close_session.clone();
        root.connect_close_request(move |win| {
            // Save the last listening position (covers the gap to the 5-s save).
            // Mirrors `App::save_resume`: the playback state is written for every
            // track, so the running song is picked back up where it stood on the
            // next start; the track's own resume point only for material that
            // keeps one (audiobooks, long-form).
            if let Some((path, pos, dur)) = close_resume.borrow().clone()
                && let Ok(lib) = Library::open()
            {
                let at = guarded_resume(pos, dur);
                let _ = lib.set_setting(CURRENT_PATH_KEY, &path);
                let _ = lib.set_setting(CURRENT_POS_KEY, &at.to_string());
                let keeps_one = lib
                    .track_by_path(&path)
                    .ok()
                    .flatten()
                    .is_some_and(|t| lib.track_resumable(&t));
                if keeps_one {
                    let _ = lib.set_resume_path(&path, at);
                }
            }
            // Save the running listening session as the last event (otherwise the
            // currently playing track would be lost on a hard exit).
            if let Some((path, started_at, played_ms, dur)) = close_session.borrow().clone()
                && played_ms > 0
                && let Ok(lib) = Library::open()
            {
                let _ = lib.log_play(&path, started_at, played_ms, dur, false, None);
            }
            let section = stack_for_close.visible_child_name();
            save_window_state(
                win.default_width(),
                win.default_height(),
                win.is_maximized(),
                section.as_deref(),
            );
            // Close-to-tray: when the tray is on and "close hides" is set, hide
            // the window instead of quitting (the tray + app-hold keep the
            // process alive). Read live from the DB so the toggle takes effect
            // without a restart.
            if let Ok(lib) = Library::open() {
                let tray_on = matches!(
                    lib.get_setting("tray_enabled").ok().flatten().as_deref(),
                    Some("1")
                );
                let close_hides = matches!(
                    lib.get_setting("tray_close_hides")
                        .ok()
                        .flatten()
                        .as_deref(),
                    Some("1")
                );
                if tray_on && close_hides {
                    win.set_visible(false);
                    return gtk::glib::Propagation::Stop;
                }
            }
            // Explicitly quit so the process reliably exits when the main window
            // is closed. `app.quit()` alone is NOT enough on Flatpak/mobile: the
            // MPRIS/zbus service runs an endless task on its own executor and
            // keeps the process — PID 1 of the Flatpak sandbox — alive even after
            // the GApplication has already released its `de.cais.Emilia` bus name.
            // The result is an invisible "ghost" instance whose stale MPRIS player
            // stays on the bus; because the app name is now free, the next launch
            // is no longer caught by GTK's single-instance guard and starts a
            // fresh instance with its own player, so the lock screen/media keys
            // end up talking to the wrong (idle) instance. A hard exit tears the
            // whole sandbox down. The resume/session state was already saved
            // above, so exiting here loses nothing.
            if let Some(app) = win.application() {
                app.quit();
            }
            std::process::exit(0);
        });

        // --- Tray icon + window behavior (optional) ---
        if self.tray.enabled {
            self.start_tray(root, sender);
        }
        if self.tray.start_hidden {
            root.set_visible(false);
        }
        // Apply the skip-taskbar hint on realize AND map. Setting the EWMH
        // property at realize (before the WM maps the surface) makes it honored
        // from the very first show — including "start hidden → first reveal" —
        // not only after a later settings toggle. The map handler covers
        // re-shows; the setting is read live each time.
        root.connect_realize(crate::ui::app_tray::apply_skip_taskbar_from_db);
        root.connect_map(crate::ui::app_tray::apply_skip_taskbar_from_db);
    }

    /// Set the primary music folder: persist it, re-root the file view (only on
    /// the primary tab) and start a background scan.
    pub(crate) fn on_set_music_dir(
        &mut self,
        path: std::path::PathBuf,
        sender: &ComponentSender<Self>,
    ) {
        let dir = path.to_string_lossy().into_owned();
        if let Err(e) = self.library.set_setting("music_dir", &dir) {
            tracing::error!("Failed to save music folder: {e}");
        }
        self.files.music_dir = Some(dir);
        // Only re-root the file view if the primary tab is currently active
        // – on an additional source the user would otherwise be left stranded.
        if self.files.active_source == ActiveSource::Primary {
            self.files.root_dir = Some(path.clone());
            self.files.browse_dir = Some(path);
            self.load_dir(sender);
        }
        // Read the new folder and (Wi-Fi + switch) fetch automatically. The
        // user just picked it: show the import progress.
        self.overlay_requested_at = Some(std::time::Instant::now());
        self.start_scan(sender, true, false);
    }

    /// The first-run setup assistant completed: persist language, music folder
    /// and the enabled menu items, then scan (or relaunch for a language change).
    pub(crate) fn on_setup_finished(
        &mut self,
        lang_code: String,
        music_dir: std::path::PathBuf,
        enabled_sections: Vec<String>,
        sender: &ComponentSender<Self>,
    ) {
        // Which menu items the user keeps. At least one must stay visible.
        let mut enabled: std::collections::HashSet<String> = enabled_sections.into_iter().collect();
        if !SECTIONS.iter().any(|(n, _, _)| enabled.contains(*n)) {
            enabled.insert("files".to_string());
        }
        let hidden_value = SECTIONS
            .iter()
            .map(|(n, _, _)| *n)
            .filter(|n| !enabled.contains(*n))
            .collect::<Vec<_>>()
            .join(",");
        let _ = self.library.set_setting("hidden_sections", &hidden_value);
        // The YouTube section is the opt-in feature: its menu item mirrors
        // the `youtube_enabled` flag.
        let yt_on = enabled.contains("youtube");
        let _ = self
            .library
            .set_setting("youtube_enabled", if yt_on { "1" } else { "0" });
        self.youtube.enabled = yt_on;
        // Persist the rest before any possible restart below.
        let _ = self.library.set_setting("setup_complete", "1");
        let _ = self.library.set_setting("ui_language", &lang_code);
        self.settings.ui_language = lang_code.clone();
        let dir = music_dir.to_string_lossy().into_owned();
        let _ = self.library.set_setting("music_dir", &dir);

        if lang_code != crate::i18n::startup_language_code() {
            // The chosen language differs from the one the app started in. The
            // setup wizard already switched its *own* widgets live, but the main
            // window was built at startup in the old language, so relaunch to
            // rebuild it in the chosen language; setup is complete now (persisted
            // above), so the assistant won't reappear and the normal startup
            // re-roots the folder and scans. (Compared against the *startup*
            // language, not the live `system_language_code()`, because the live
            // switch already changed the `LANGUAGE` env the latter reads.)
            relaunch_for_language_change();
        }

        // Same language → keep running: apply the navigation and folder now.
        self.nav.hidden_sections = SECTIONS
            .iter()
            .map(|(n, _, _)| *n)
            .filter(|n| !enabled.contains(*n))
            .map(str::to_string)
            .collect();
        self.refresh_nav_visibility();
        let cur = self.nav.view_stack.visible_child_name();
        let on_hidden = cur
            .as_deref()
            .map(|c| self.nav.hidden_sections.contains(c))
            .unwrap_or(true);
        if on_hidden
            && let Some(next) = self
                .nav
                .section_order
                .iter()
                .copied()
                .find(|n| !self.nav.hidden_sections.contains(*n))
        {
            self.nav.view_stack.set_visible_child_name(next);
        }
        // Re-root the file view to the chosen folder and start the scan.
        sender.input(Msg::Setting(SettingMsg::SetMusicDir(music_dir)));
    }

    /// The source list changed: reload it, fall back if the active one vanished,
    /// rebuild the tabs and the settings "Other sources" list.
    pub(crate) fn on_sources_changed(&mut self, sender: &ComponentSender<Self>) {
        self.files.sources = self.library.list_sources().unwrap_or_default();
        // If the active source is no longer valid (removed, or the
        // primary "Music" tab dropped because no music folder is set),
        // fall back to the first available folder.
        if let Some(s) = self.active_source_fallback() {
            self.apply_source(s, sender);
        }
        self.rebuild_source_tabs();
        // Indexed cloud tracks may have been added/removed.
        self.reload_library_overviews();
    }

    /// Probe the reachability of all remote sources off-thread.
    pub(crate) fn on_check_sources(&mut self, sender: &ComponentSender<Self>) {
        let remotes: Vec<crate::model::Source> = self
            .files
            .sources
            .iter()
            .filter(|s| s.is_remote())
            .cloned()
            .collect();
        if !remotes.is_empty() && !self.checking_sources {
            self.checking_sources = true;
            sender.spawn_command(move |out| {
                let status: Vec<(i64, bool)> = crate::core::panic_guard::catch_or(
                    "source check",
                    || {
                        remotes
                            .iter()
                            .map(|s| {
                                let ok = crate::core::remote::Backend::from_source(s)
                                    .map(|b| b.test_connection().is_ok())
                                    .unwrap_or(false);
                                (s.id, ok)
                            })
                            .collect()
                    },
                    Vec::new,
                );
                let _ = out.send(Cmd::SourceStatus(status));
            });
        }
    }

    /// A newly indexed cloud source finished: rebuild the overviews and
    /// (if enabled) fetch covers/photos online.
    pub(crate) fn on_cloud_indexed(&mut self, sender: &ComponentSender<Self>) {
        // Cloud tracks are in the DB → rebuild albums/artists and
        // (if desired) fetch covers/photos online.
        self.reload_library_overviews();
        if self.enrich_state.auto_enrich && !self.enrich_state.enriching && online_available() {
            self.run_enrich(sender, false, false);
        }
    }

    /// Change the display language: persist it and offer to restart now (gettext
    /// only reads the catalog at startup).
    pub(crate) fn on_set_language(&mut self, lang: String, root: &adw::ApplicationWindow) {
        if lang != self.settings.ui_language {
            self.settings.ui_language = lang.clone();
            let _ = self.library.set_setting("ui_language", &lang);
            // gettext reads the language only at startup, so the choice
            // takes effect on the next launch. Ask whether to restart now
            // or later instead of restarting the running app unannounced.
            let confirm = adw::AlertDialog::new(
                Some(&gettext("Restart to change the language?")),
                Some(&gettext(
                    "The new language is loaded only after a restart. Restart now, or do it yourself later.",
                )),
            );
            confirm.add_response("later", &gettext("Later"));
            confirm.add_response("restart", &gettext("Restart now"));
            confirm.set_response_appearance("restart", adw::ResponseAppearance::Suggested);
            confirm.set_default_response(Some("restart"));
            confirm.set_close_response("later");
            confirm.connect_response(None, move |_, resp| {
                if resp == "restart" {
                    relaunch_for_language_change();
                }
            });
            confirm.present(Some(root));
        }
    }

    /// Register the bundled app icons and the application-wide CSS. Runs once at
    /// startup, before the model exists (hence an associated fn, no `self`).
    pub(crate) fn install_styles() {
        // Make custom app icons (e.g. the concert mic) discoverable.
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::IconTheme::for_display(&display)
                .add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons"));
            // App icon (logo.png under the app id name) for window/taskbar –
            // takes effect even without an installed .desktop file (e.g. `cargo run`).
            gtk::Window::set_default_icon_name("de.cais.Emilia");

            // Covers/photos in the album/artist list flush left (no indentation).
            let css = gtk::CssProvider::new();
            css.load_from_string(
                "row.emilia-flush > box.header { padding-left: 0px; margin-left: 0px; }\
                 row.emilia-flush > box.header > box.prefixes { margin-left: 0px; margin-right: 8px; }\
                 /* The gap left of the cover is the row's own padding (12 px in \
                    Adwaita), not the header's — so flushing the header alone left \
                    the thumbnail four times further from the left edge than from \
                    the top and bottom. Pin all three to the same value so the \
                    cover sits equally deep on every side. */\
                 row.emilia-flush { padding-top: 3px; padding-bottom: 3px; padding-left: 3px; }\
                 /* A song listed under its album row (playlist page): no cover, \
                    indented a little so it reads as part of the album above. */\
                 row.emilia-flush.emilia-nested { padding-left: 28px; min-height: 40px; }\
                 /* Still running in the background (its modal possibly tapped \
                    away): the refresh icon spins green, the sync icon pulses green. */\
                 @keyframes emilia-spin { from { -gtk-icon-transform: rotate(0turn); } to { -gtk-icon-transform: rotate(1turn); } }\
                 button.emilia-busy, button.emilia-sync-busy { color: @success_color; }\
                 button.emilia-busy image { animation: emilia-spin 1.2s linear infinite; }\
                 button.emilia-sync-busy image { animation: emilia-blink 1.4s ease-in-out infinite; }\
                 button.sleep-armed, button.emilia-casting { color: @accent_color; }\
                 /* FM radio page: the frequency large, the dial in a card, a \
                    large round play button, the station on the dial marked. */\
                 label.fm-freq { font-size: 3.6em; font-weight: 800; font-feature-settings: \"tnum\"; }\
                 frame.fm-dial-frame { border-radius: 12px; background-color: alpha(currentColor, 0.04); }\
                 button.fm-play { min-width: 56px; min-height: 56px; -gtk-icon-size: 24px; }\
                 row.fm-current { background-color: alpha(@accent_bg_color, 0.12); }\
                 /* The album header's play button is a blue pill: the running-entry \
                    accent of its play mark would vanish blue on blue. */\
                 button.emilia-album-play .accent { color: inherit; }\
                 button.emilia-bigplay, button.emilia-record-dot { min-width: 46px; min-height: 46px; padding: 0px; }\
                 button.emilia-songline { min-height: 0px; padding-top: 6px; padding-bottom: 6px; }\
                 button.emilia-bigplay image, button.emilia-record-dot image { -gtk-icon-size: 34px; }\
                 button.emilia-record-dot image { color: @error_color; }\
                 image.emilia-record-dot { color: @error_color; }\
                 @keyframes emilia-blink { 0% { opacity: 1; } 50% { opacity: 0.25; } 100% { opacity: 1; } }\
                 button.emilia-recording image { animation: emilia-blink 1.1s ease-in-out infinite; }\
                 image.emilia-recording { animation: emilia-blink 1.1s ease-in-out infinite; }\
                 button.emilia-nav-btn:checked image { color: @accent_color; }\
                 /* Active tab AND active top-menu category share the SAME \
                    foreground-tinted overlay (30 %) so the current item stands \
                    out the same way in both the in-page tab bar and the main \
                    navigation. As a background-image it sits on top of whatever \
                    background-color the button has (default-linked or, in blur \
                    mode, the field tint), so it works in both. */\
                 .emilia-tabbar button:checked, button.emilia-nav-btn:checked { background-image: linear-gradient(alpha(@window_fg_color, 0.30), alpha(@window_fg_color, 0.30)); }\
                 box.emilia-step { background-color: alpha(@window_fg_color, 0.12); border-radius: 999px; }\
                 box.emilia-step label { font-weight: bold; }\
                 box.emilia-step-active { background-color: @accent_bg_color; }\
                 box.emilia-step-active label { color: @accent_fg_color; }\
                 scrolledwindow.emilia-nav-scroller scrollbar { opacity: 0; min-width: 0px; min-height: 0px; }\
                 scrolledwindow.emilia-nav-scroller button.emilia-nav-btn { padding-left: 6px; padding-right: 6px; min-width: 0px; }\
                 /* The settings tab bar carries six categories — more than any \
                    other tab bar — so trim the button padding, or every name \
                    ends up an ellipsis. */\
                 box.emilia-settings-tabs button { padding-left: 6px; padding-right: 6px; min-width: 0px; }\
                 image.emilia-offline { color: white; background-color: @error_color; border-radius: 999px; padding: 2px; margin: 2px; }\
                 box.emilia-loading { background-color: alpha(@window_bg_color, 0.97); border-radius: 18px; padding: 22px 30px; }\
                 label.emilia-list-section { background-color: @window_bg_color; padding: 10px 13px 4px 13px; }\
                 /* Edge fast-scroll letter carousel (`fast_scroll.rs`). */\
                 box.emilia-fastscroll { background-color: alpha(@window_bg_color, 0.96); border-radius: 22px; padding: 8px 4px; box-shadow: 0 2px 12px alpha(black, 0.35); }\
                 box.emilia-fastscroll label { min-width: 52px; }\
                 label.emilia-fs-current { font-size: 26px; font-weight: 800; min-height: 52px; border-radius: 999px; color: @accent_fg_color; background-color: @accent_bg_color; }\
                 label.emilia-fs-near { font-size: 18px; font-weight: bold; opacity: 0.75; }\
                 label.emilia-fs-far { font-size: 13px; opacity: 0.45; }\
                 /* Runtimes and other figures (`numeric` + `dim-label` is this \
                    app's spelling for a duration label) keep the plain \
                    foreground colour instead of Adwaita's 55 % dimming: at that \
                    opacity a track length reads as grey rather than as \
                    information, and a custom text colour barely showed at all. \
                    They stay set apart by being right-aligned and tabular, not \
                    by being faint. */\
                 label.numeric.dim-label { opacity: 1; }\
                 progressbar.emilia-hourbar, progressbar.emilia-hourbar > trough, progressbar.emilia-hourbar > trough > progress { min-width: 0px; }\
                 label.emilia-gallery-title { background-color: alpha(black, 0.55); color: white; padding: 3px 8px; border-bottom-left-radius: 6px; border-bottom-right-radius: 6px; }\
                 box.emilia-gallery-bare { border-radius: 6px; }\
                 /* 'Add a source': Cancel is the first response, stacked at \
                    the bottom — push it down a row and tint it a muted red. */\
                 dialog.emilia-add-source .response-area.compact > button:first-child { margin-top: 18px; background-color: mix(@destructive_bg_color, @window_bg_color, 0.35); color: @destructive_fg_color; }\
                 dialog.emilia-add-source .response-area.compact > button:first-child:hover { background-color: mix(@destructive_bg_color, @window_bg_color, 0.45); }\
                 /* The '+' modals of Stations, YouTube and Podcasts (and their \
                    search / address steps): same muted-red Cancel; pushed a \
                    row down only when the buttons are stacked. */\
                 dialog.emilia-modal .response-area > button:first-child { background-color: mix(@destructive_bg_color, @window_bg_color, 0.35); color: @destructive_fg_color; }\
                 dialog.emilia-modal .response-area > button:first-child:hover { background-color: mix(@destructive_bg_color, @window_bg_color, 0.45); }\
                 dialog.emilia-modal .response-area.compact > button:first-child { margin-top: 18px; }\
                 flowbox.emilia-gallery > flowboxchild { padding: 0px; border-radius: 6px; }\
                 flowbox.emilia-gallery > flowboxchild:selected { background: none; }\
                 label.emilia-lyric-line { font-size: 1.15em; padding: 5px 4px; transition: color 150ms ease, font-size 150ms ease; }\
                 label.emilia-lyric-active { color: @accent_color; font-weight: bold; font-size: 1.5em; }\
                 box.emilia-bg-scrim { background-color: alpha(@window_bg_color, 0.45); }\
                 window.emilia-tray-popup { background-color: @popover_bg_color; border-radius: 12px; }\
                 .emilia-tray-popup-clip { border-radius: 12px; }\
                 list.emilia-sectioned, list.emilia-sectioned.boxed-list { background: none; border: none; box-shadow: none; }\
                 list.emilia-sectioned > row { background-color: @card_bg_color; border-left: 1px solid @card_shade_color; border-right: 1px solid @card_shade_color; border-bottom: 1px solid @card_shade_color; }\
                 list.emilia-sectioned > row.emilia-sec-top { border-top: 1px solid @card_shade_color; border-top-left-radius: 12px; border-top-right-radius: 12px; }\
                 list.emilia-sectioned > row.emilia-sec-bottom { border-bottom-left-radius: 12px; border-bottom-right-radius: 12px; margin-bottom: 6px; }\
                 /* Virtualised library overviews (see `crate::ui::card_list`). \
                    `boxed-list` styles a GtkListBox, so the card look is rebuilt \
                    here for GtkListView: the view and its item widgets stay \
                    transparent, and the ActionRow inside each item carries the \
                    background, borders and the per-section rounding. */\
                 listview.emilia-card-list { background: none; }\
                 listview.emilia-card-list > row { background: none; padding: 0; border: none; box-shadow: none; }\
                 listview.emilia-card-list > row:hover, listview.emilia-card-list > row:selected { background: none; }\
                 listview.emilia-card-list list.emilia-card-host { background: none; border: none; box-shadow: none; }\
                 /* The card outline is drawn as inset shadows, not as a \
                    `border`: a translucent border on only some sides takes the \
                    Cairo renderer (the phone) a slow masked path per row, \
                    ~90 ms a frame while scrolling, against ~0 for these. */\
                 listview.emilia-card-list row.emilia-card { background-color: @card_bg_color; box-shadow: inset 1px 0 @card_shade_color, inset -1px 0 @card_shade_color, inset 0 -1px @card_shade_color; }\
                 listview.emilia-card-list row.emilia-card.emilia-sec-top { box-shadow: inset 1px 0 @card_shade_color, inset -1px 0 @card_shade_color, inset 0 -1px @card_shade_color, inset 0 1px @card_shade_color; border-top-left-radius: 12px; border-top-right-radius: 12px; }\
                 listview.emilia-card-list row.emilia-card.emilia-sec-bottom { border-bottom-left-radius: 12px; border-bottom-right-radius: 12px; }\
                 listview.emilia-card-list.emilia-sectioned row.emilia-card.emilia-sec-bottom { margin-bottom: 6px; }",
            );
            gtk::style_context_add_provider_for_display(
                &display,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            if software_rendering() {
                let sharp = gtk::CssProvider::new();
                sharp.load_from_string(SHARP_SHADOWS_CSS);
                gtk::style_context_add_provider_for_display(
                    &display,
                    &sharp,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            }
        }
    }

    /// Worker result: the local library scan finished. Rebuild the views, fill
    /// embedded covers locally and (if enabled) start the online enrichment.
    pub(crate) fn on_cmd_scan_done(
        &mut self,
        then_enrich: bool,
        manual: bool,
        sender: &ComponentSender<Self>,
    ) {
        if manual {
            self.refresh_done();
        }
        // The (initial) scan finished → hide the explanatory loading overlay.
        self.scanning = false;
        // It was cancelled only to make room for a newer request: run that one
        // (its own `ScanDone` does the rest).
        if let Some((then_enrich, restart_manual)) = self.scan_restart.take() {
            self.scan_cancel
                .store(false, std::sync::atomic::Ordering::Relaxed);
            self.start_scan(sender, then_enrich, restart_manual && !manual);
            return;
        }
        // If the user cancelled, say so once and clear the flag for the next run.
        if self
            .scan_cancel
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            self.toast(&gettext("Import cancelled"));
        }
        // Library is read in → update the views.
        self.reload_library_overviews();
        // Fill in album covers from the embedded artwork in the files —
        // purely local, so they show even offline or with online
        // enrichment disabled (the online sweep below only runs when
        // connected).
        self.run_local_covers(sender);
        // Then automatically fetch online – without user action,
        // provided it is desired, no fetch is already running and there is any
        // connection at all (on any connection, even metered). The
        // local scan already ran, so here without re-reading.
        if then_enrich
            && self.enrich_state.auto_enrich
            && !self.enrich_state.enriching
            && self.files.music_dir.is_some()
            && online_available()
        {
            // Automatic run (without a renewed tag scan), full scope.
            self.run_enrich(sender, false, false);
        }
    }

    /// Worker result: a cloud source finished re-indexing. Rebuild the views and
    /// favorites, then fetch covers/photos (always on a manual refresh).
    pub(crate) fn on_cmd_cloud_reindexed(&mut self, manual: bool, sender: &ComponentSender<Self>) {
        if manual {
            self.refresh_done();
        }
        // Freshly indexed remote tracks → rebuild the library views and
        // favorites. Then fetch covers/photos (incl. the embedded covers
        // of the remote tracks). A manual refresh does this regardless of
        // the passive auto-enrich setting; the silent startup top-up only
        // when auto-enrich is on (like the local scan's `then_enrich`).
        self.reload_library_overviews();
        self.load_favorites(sender);
        if (manual || self.enrich_state.auto_enrich)
            && !self.enrich_state.enriching
            && online_available()
        {
            self.run_enrich(sender, false, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mobile_nav_icon_px;

    #[test]
    fn icon_size_scales_from_the_34px_base() {
        assert_eq!(mobile_nav_icon_px(0), 34);
        assert_eq!(mobile_nav_icon_px(50), 51);
        assert_eq!(mobile_nav_icon_px(-50), 17);
        assert_eq!(mobile_nav_icon_px(10), 37);
        assert_eq!(mobile_nav_icon_px(-10), 31);
        assert_eq!(mobile_nav_icon_px(20), 41);
        assert_eq!(mobile_nav_icon_px(-20), 27);
    }

    #[test]
    fn offsets_outside_the_setting_range_are_clamped() {
        assert_eq!(mobile_nav_icon_px(100), mobile_nav_icon_px(50));
        assert_eq!(mobile_nav_icon_px(-100), mobile_nav_icon_px(-50));
        assert_eq!(mobile_nav_icon_px(i32::MAX), 51);
        assert_eq!(mobile_nav_icon_px(i32::MIN), 17);
        let mut last = 0;
        for off in -50..=50 {
            let px = mobile_nav_icon_px(off);
            assert!((10..=64).contains(&px));
            assert!(px >= last, "size must not shrink at offset {off}");
            last = px;
        }
    }
}
