//! App-side glue for the embedded MCP server: starting/stopping the backend and
//! translating the abstract [`McpCommand`]s it issues into player actions.
//!
//! The server runs on its own thread (see [`crate::core::mcp`]). Its control
//! sink posts `Msg::Mcp(..)` into the relm4 main loop via `self.input`; the
//! handler below then runs on the UI thread with full access to the player,
//! queue and library — the same entry points the buttons use.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use relm4::{ComponentController, ComponentSender};

use crate::core::mcp::{self, McpCommand, McpContext, McpMode};
use crate::ui::app::{App, McpState, Msg, SleepChoice};
use crate::ui::app_covers::CoverMsg;
use crate::ui::app_episode_playback::PodcastMsg;
use crate::ui::app_eq::EqMsg;
use crate::ui::app_memo::MemoMsg;
use crate::ui::app_playback::TransportMsg;
use crate::ui::app_playlist::PlaylistMsg;
use crate::ui::app_settings::SettingMsg;
use crate::ui::app_streaming::StreamMsg;
use crate::ui::podcasts_page::PodcastsInput;
use crate::ui::stream_page::StreamInput;
use crate::ui::sync_page::SyncInput;
use crate::ui::yt_page::YtInput;

/// MCP-server settings messages, dispatched by [`App::update_mcp_setting`].
/// Grouped out of the flat `Msg` enum (see `app.rs`); each persists a setting and
/// restarts the embedded server. (The server's own commands are `Msg::Mcp`.)
#[derive(Debug)]
pub(crate) enum McpSettingMsg {
    /// Change the MCP backend (off / JSON-RPC / SDK) → persist + restart.
    SetMode(crate::core::mcp::McpMode),
    /// Toggle LAN exposure of the MCP server → persist + restart.
    SetPublic(bool),
    /// Store a freshly generated MCP bearer token → persist + restart
    /// (existing connections drop).
    SetToken(String),
}

impl App {
    /// Dispatch an [`McpSettingMsg`]. Split out of the monolithic `App::update`.
    pub(crate) fn update_mcp_setting(&mut self, msg: McpSettingMsg) {
        match msg {
            McpSettingMsg::SetMode(mode) => {
                let _ = self.library.set_setting("mcp_mode", mode.as_setting());
                self.start_mcp_if_enabled();
            }
            McpSettingMsg::SetPublic(on) => {
                let _ = self
                    .library
                    .set_setting("mcp_public", if on { "1" } else { "0" });
                self.start_mcp_if_enabled();
            }
            McpSettingMsg::SetToken(token) => {
                self.store_mcp_token(&token);
                // Restart so the new token takes effect and existing connections drop.
                self.start_mcp_if_enabled();
            }
        }
    }

    /// Runs a single MCP command on the UI thread. `root` is the main window,
    /// needed by the sync flows that present their dialog on it.
    pub(crate) fn handle_mcp(
        &mut self,
        cmd: McpCommand,
        root: &relm4::adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        match cmd {
            // Idempotent play/pause: only toggle when the state actually differs.
            McpCommand::Play => {
                if !self.mini.playing && self.mini.now_playing.is_some() {
                    self.on_toggle_play();
                }
            }
            McpCommand::Pause => {
                if self.mini.playing {
                    self.on_toggle_play();
                }
            }
            McpCommand::TogglePlay => self.on_toggle_play(),
            McpCommand::Next => self.skip_next(),
            McpCommand::Prev => self.skip_prev(),
            // Re-dispatch through the normal message path (same as the seek bar).
            McpCommand::Seek(ms) => {
                let _ = self.input.send(Msg::Transport(TransportMsg::Seek(ms)));
            }
            McpCommand::PlayAlbum { artist, album } => self.on_play_album(artist, album),
            McpCommand::PlayArtist(name) => self.mcp_play_artist(name),
            McpCommand::PlayTrack(path) => self.on_play_one_track(path, false),
            McpCommand::PlayTracks { paths, shuffle } => self.mcp_play_tracks(paths, shuffle),
            McpCommand::PlayEpisode { url, title } => self.play_episode(&url, &title),
            McpCommand::PlayMemo(path) => self.play_recording(path),
            McpCommand::PlayYoutube { video_id, title } => self.yt_play_video(video_id, title),
            // Route through the existing messages so the DB change and the UI
            // refresh (reload_playlists) both happen, exactly as in the menu.
            McpCommand::PlayPlaylist { id, shuffle } => {
                let _ = self.input.send(if shuffle {
                    Msg::Playlist(PlaylistMsg::PlayShuffled(id))
                } else {
                    Msg::Playlist(PlaylistMsg::Play(id))
                });
            }
            McpCommand::RenamePlaylist { id, name } => {
                let _ = self
                    .input
                    .send(Msg::Playlist(PlaylistMsg::Rename { id, name }));
            }
            McpCommand::DeletePlaylist(id) => {
                let _ = self
                    .input
                    .send(Msg::Playlist(PlaylistMsg::DeleteConfirmed(id)));
            }
            McpCommand::SetPlaylistCover { id, path } => {
                let _ = self
                    .input
                    .send(Msg::Playlist(PlaylistMsg::SetCover { id, path }));
            }
            McpCommand::Enqueue(paths) => self.mcp_enqueue(paths),
            McpCommand::ToggleEpisodeListened { url, title } => {
                let _ = self
                    .input
                    .send(Msg::Podcast(PodcastMsg::ToggleEpisode { url, title }));
            }
            McpCommand::DeleteMemo(id) => {
                let _ = self.input.send(Msg::Memo(MemoMsg::DeleteConfirmed(id)));
            }
            McpCommand::DeleteRecording(id) => {
                let _ = self
                    .input
                    .send(Msg::Stream(StreamMsg::StreamRecordingReallyDelete(id)));
            }
            McpCommand::SetAlbumCover {
                artist,
                album,
                path,
            } => {
                let _ = self.input.send(Msg::Cover(CoverMsg::SetAlbumCover {
                    artist,
                    album,
                    path,
                }));
            }
            McpCommand::SetArtistImage { name, path } => {
                let _ = self
                    .input
                    .send(Msg::Cover(CoverMsg::SetArtistImage { name, path }));
            }
            McpCommand::SetAreas { scope, key, value } => {
                // `Msg::Setting(SettingMsg::SetAreas)` needs a `&'static` scope; map the known ones.
                let scope: Option<&'static str> = match scope.as_str() {
                    "track" => Some("track"),
                    "album" => Some("album"),
                    "artist" => Some("artist"),
                    _ => None,
                };
                if let Some(scope) = scope {
                    let _ =
                        self.input
                            .send(Msg::Setting(SettingMsg::SetAreas { scope, key, value }));
                }
            }
            McpCommand::SetSleepTimer(minutes) => {
                let choice = if minutes == 0 {
                    SleepChoice::Off
                } else {
                    SleepChoice::Minutes(minutes as i64)
                };
                let _ = self.input.send(Msg::SetSleepTimer(choice));
            }
            // --- radio stations ---
            McpCommand::PlayStation(id) => {
                // Idempotent: a running station keeps running, a paused one
                // resumes, anything else starts it (the same path as a tap).
                if self.streaming.playing_stream != Some(id) || !self.mini.playing {
                    self.toggle_stream(id);
                }
            }
            McpCommand::ToggleStationRecording(id) => {
                let _ = self
                    .input
                    .send(Msg::Stream(StreamMsg::StreamRecordToggle(id)));
            }
            McpCommand::DeleteStation(id) => {
                let _ = self
                    .input
                    .send(Msg::Stream(StreamMsg::StreamDeleteConfirmed(id)));
            }
            McpCommand::ReloadStations => self.stream_page.emit(StreamInput::Reload),
            // --- podcasts ---
            McpCommand::DeletePodcast(id) => {
                let _ = self
                    .input
                    .send(Msg::Podcast(PodcastMsg::PodcastReallyDelete(id)));
            }
            McpCommand::ReloadPodcasts => self.podcasts_page.emit(PodcastsInput::Reload),
            McpCommand::RefreshPodcasts => self.podcasts_page.emit(PodcastsInput::RefreshAll),
            // --- library rows changed behind the UI's back (tags / deletions) ---
            McpCommand::LibraryChanged => self.reload_library_overviews(),
            // --- device sync (the SyncPage component owns the flow) ---
            McpCommand::SyncStartServer => {
                // Same as the "Offer connection" button: the QR dialog opens on
                // the main window so the code can be scanned from the phone.
                self.sync_page.emit(SyncInput::SetWindow(root.clone()));
                self.sync_page.emit(SyncInput::StartServer);
            }
            McpCommand::SyncPair(code) => {
                self.sync_page.emit(SyncInput::SetWindow(root.clone()));
                self.sync_page.emit(SyncInput::PasteCode(code));
            }
            McpCommand::SyncShare(selection) => {
                self.sync_page.emit(SyncInput::ShareHeadless {
                    window: root.clone(),
                    selection,
                });
            }
            McpCommand::SyncRespond { accept } => {
                self.sync_page.emit(SyncInput::RespondHeadless { accept });
            }
            McpCommand::SyncDisconnect => self.sync_page.emit(SyncInput::Disconnect),
            // --- YouTube ---
            McpCommand::PlayYoutubePlaylist { url, title } => {
                self.yt_start_playlist(sender, url, title)
            }
            McpCommand::PlayLive { video_id, title } => {
                // Idempotent like `play_station`: a running stream keeps running.
                let current = self.youtube.playing_live.as_deref() == Some(video_id.as_str());
                if !(current && self.mini.playing) {
                    self.yt_toggle_live(video_id, title);
                }
            }
            McpCommand::PlayYoutubeChannel(id) => self.yt_play_channel(id),
            McpCommand::RefreshYoutube(Some(id)) => self.yt_page.emit(YtInput::RefreshChannel(id)),
            McpCommand::RefreshYoutube(None) => self.yt_page.emit(YtInput::RefreshAll),
            McpCommand::DeleteYoutubeChannel(id) => {
                self.yt_page.emit(YtInput::DeleteChannelConfirmed(id))
            }
            McpCommand::ReloadYoutube => self.yt_page.emit(YtInput::Reload),
            // --- favorites / audiobooks / concerts ---
            McpCommand::PlayEntry { scope, key, is_dir } => self.play_entry(&scope, &key, is_dir),
            McpCommand::ReloadFavorites => self.load_favorites(sender),
            // --- memos (through the page's own messages, which also redraw) ---
            McpCommand::RenameMemo { id, title } => {
                let _ = self.input.send(Msg::Memo(MemoMsg::Rename { id, title }));
            }
            McpCommand::SetMemoCategory { id, category_id } => {
                let _ = self
                    .input
                    .send(Msg::Memo(MemoMsg::SetCategory { id, category_id }));
            }
            McpCommand::RenameMemoCategory { id, name } => {
                let _ = self
                    .input
                    .send(Msg::Memo(MemoMsg::CategoryRename { id, name }));
            }
            McpCommand::DeleteMemoCategory { id, with_memos } => {
                let _ = self.input.send(Msg::Memo(if with_memos {
                    MemoMsg::CategoryDeleteWithMemos(id)
                } else {
                    MemoMsg::CategoryDeleteKeepMemos(id)
                }));
            }
            McpCommand::StartMemo {
                stop_after_s,
                title,
                category_id,
            } => self.mcp_start_memo(sender, stop_after_s, title, category_id),
            McpCommand::StopMemo { title, category_id } => {
                self.mcp_stop_memo(sender, title, category_id)
            }
            McpCommand::ReloadMemos => {
                self.reload_memo_categories(sender);
                self.reload_memos(sender);
            }
            // --- queue + transport modes ---
            McpCommand::ClearQueue => {
                let _ = self.input.send(Msg::Transport(TransportMsg::QueueClear));
            }
            McpCommand::SetShuffle(on) => {
                if self.transport.shuffle != on {
                    let _ = self.input.send(Msg::Transport(TransportMsg::ToggleShuffle));
                }
            }
            McpCommand::SetRepeat(on) => {
                if self.transport.repeat != on {
                    let _ = self.input.send(Msg::Transport(TransportMsg::ToggleRepeat));
                }
            }
            McpCommand::SetPlaybackRate(rate) => {
                let _ = self
                    .input
                    .send(Msg::Transport(TransportMsg::SetPlaybackRate(rate)));
            }
            // --- equalizer (default output = the basis for every output) ---
            McpCommand::SetEqualizer { scope, key, bands } => {
                // `EqMsg` wants a `&'static` scope; map the known ones.
                let scope: &'static str = match scope.as_str() {
                    "global" => "global",
                    "artist" => "artist",
                    "album" => "album",
                    "track" => "track",
                    "stream" => "stream",
                    "podcast" => "podcast",
                    "episode" => "episode",
                    _ => return,
                };
                let output = String::new();
                let _ = self.input.send(Msg::Eq(match bands {
                    Some(bands) => EqMsg::Set {
                        output,
                        scope,
                        key,
                        bands,
                    },
                    None => EqMsg::Clear { output, scope, key },
                }));
            }
        }
        // Reflect any resulting playback change in the snapshot immediately.
        self.publish_now_playing();
    }

    /// Play all tracks of an artist (queue = every track in overview order),
    /// reusing the artist-track entry point so behaviour matches the UI.
    fn mcp_play_artist(&mut self, name: String) {
        let first = self
            .artist_albums(&name)
            .into_iter()
            .flat_map(|(_, tracks)| tracks)
            .map(|t| t.path)
            .next();
        if let Some(path) = first {
            self.on_play_artist_track(name, path, false);
        }
    }

    /// Plays tracks as the queue, like a playlist's "Play" or "Shuffle": in the
    /// given order from the first, or from a random one in a random order.
    fn mcp_play_tracks(&mut self, paths: Vec<String>, shuffle: bool) {
        if paths.is_empty() {
            return;
        }
        let len = paths.len();
        self.transport.queue = paths.into_iter().map(std::path::PathBuf::from).collect();
        self.transport.shuffle = shuffle;
        if shuffle {
            self.transport.queue_pos = relm4::gtk::glib::random_int_range(0, len as i32) as usize;
            self.rebuild_shuffle_order();
        } else {
            self.transport.queue_pos = 0;
        }
        self.play_current();
        self.refresh_queue_icons();
    }

    /// Appends tracks to the user queue (play next), mirroring the context-menu
    /// "Add to queue" action but addressed by path from MCP.
    fn mcp_enqueue(&mut self, paths: Vec<String>) {
        let mut paths: Vec<std::path::PathBuf> =
            paths.into_iter().map(std::path::PathBuf::from).collect();
        self.transport.user_queue.append(&mut paths);
        self.reload_queue_list();
        self.refresh_queue_icons();
        self.save_queue();
    }

    /// Copies the live mini-player state into the shared now-playing snapshot the
    /// server thread reads. Cheap; called from the tick and after commands.
    pub(crate) fn publish_now_playing(&self) {
        let (kind, id) = self.now_playing_ref();
        let Ok(mut np) = self.mcp.now.lock() else {
            return;
        };
        np.playing = self.mini.playing;
        np.title = self.mini.now_playing.clone();
        np.album = self.mini.current_album.clone().map(|(_, album)| album);
        np.position_ms = self.mini.position_ms;
        np.duration_ms = self.mini.track_duration_ms;
        // The artist is a DB read — only when the item changed, not every tick.
        if np.kind != kind || np.id != id {
            np.artist = match (kind, id.as_deref()) {
                (Some("track"), Some(path)) => self
                    .library
                    .track_by_path(path)
                    .ok()
                    .flatten()
                    .and_then(|t| t.artist),
                (Some("youtube_live"), Some(vid)) => self
                    .library
                    .live_streams()
                    .ok()
                    .and_then(|l| l.into_iter().find(|l| l.video_id == vid))
                    .and_then(|l| l.channel),
                (Some("youtube"), Some(vid)) => self
                    .library
                    .yt_video_info(vid)
                    .ok()
                    .flatten()
                    .map(|(channel, _, _)| channel),
                _ => None,
            };
            np.kind = kind;
            np.id = id;
        }
        // Queue: copied only when it changed (a long context is not cloned
        // every second).
        let differs = |a: &[String], b: &[std::path::PathBuf]| {
            a.len() != b.len() || a.iter().zip(b).any(|(x, y)| std::path::Path::new(x) != y)
        };
        if differs(&np.queue, &self.transport.queue) {
            np.queue = paths_to_strings(&self.transport.queue);
        }
        if differs(&np.user_queue, &self.transport.user_queue) {
            np.user_queue = paths_to_strings(&self.transport.user_queue);
        }
        np.queue_pos = self.transport.queue_pos;
        np.shuffle = self.transport.shuffle;
        np.repeat = self.transport.repeat;
        np.playback_rate = self.mini.playback_rate;
        np.memo_recording = self.memo.recorder.is_some();
        np.memo_started_at = self.memo.rec_started_at;
    }

    /// What is loaded, as (kind, id) in the MCP tools' terms.
    fn now_playing_ref(&self) -> (Option<&'static str>, Option<String>) {
        if let Some(vid) = &self.youtube.playing_live {
            (Some("youtube_live"), Some(vid.clone()))
        } else if let Some(id) = self.streaming.playing_stream {
            (Some("station"), Some(id.to_string()))
        } else if let Some(url) = &self.podcasts.playing_episode_url {
            (Some("episode"), Some(url.clone()))
        } else if self.files.playing_remote {
            let rel = self
                .files
                .remote_queue
                .get(self.files.remote_pos)
                .map(|t| t.rel_path.clone());
            (Some("remote"), rel)
        } else if let Some(vid) = &self.youtube.playing_video_id {
            (Some("youtube"), Some(vid.clone()))
        } else if let Some(p) = self.transport.queue.get(self.transport.queue_pos) {
            (Some("track"), Some(p.to_string_lossy().into_owned()))
        } else {
            (None, None)
        }
    }

    /// Starts the configured MCP backend if `mcp_mode` is not `off`. Stops any
    /// server already running first, so it doubles as "restart with new settings".
    pub(crate) fn start_mcp_if_enabled(&mut self) {
        // A just-stopped server still holds the port for up to ~1.5 s; wait for
        // it rather than drifting to the next port (see `mcp::bind_server`).
        let wait_for_port = if self.stop_mcp_server() {
            std::time::Duration::from_millis(2500)
        } else {
            std::time::Duration::ZERO
        };

        let mode = self
            .library
            .get_setting("mcp_mode")
            .ok()
            .flatten()
            .map(|s| McpMode::from_setting(&s))
            .unwrap_or(McpMode::Off);
        if mode == McpMode::Off {
            return;
        }

        let public = self
            .library
            .get_setting("mcp_public")
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        let token = self.mcp_token();
        // Public mode serves TLS with the persistent identity, so clients can
        // pin the certificate the settings page shows (a fresh one per start
        // would leave them nothing to pin).
        let tls = if public {
            match mcp::tls::identity(&self.library)
                .and_then(|id| crate::core::sync::crypto::server_config(&id))
            {
                Ok(cfg) => Some(cfg),
                Err(e) => {
                    tracing::error!("MCP server failed to start: TLS identity: {e}");
                    return;
                }
            }
        } else {
            None
        };

        let input = self.input.clone();
        let control: mcp::ControlFn = Arc::new(move |cmd| {
            let _ = input.send(Msg::Mcp(cmd));
        });
        let ctx = Arc::new(McpContext {
            now: self.mcp.now.clone(),
            control,
            jobs: self.mcp.jobs.clone(),
            sync: self.mcp.sync.clone(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let bind = if public { "0.0.0.0" } else { "127.0.0.1" };
        // Fill the snapshot once up front — the tick only publishes while
        // something plays, so an idle app would otherwise answer with defaults.
        self.publish_now_playing();

        match mode {
            McpMode::JsonRpc => {
                match mcp::server_jsonrpc::JsonRpcServer::start(
                    ctx,
                    token,
                    tls,
                    stop.clone(),
                    wait_for_port,
                ) {
                    Ok(server) => {
                        let port = server.port();
                        std::thread::spawn(move || server.run());
                        self.mcp.stop = Some(stop);
                        // Publish the actual port so it can be checked/matched.
                        let _ = self.library.set_setting("mcp_port", &port.to_string());
                        tracing::info!("MCP JSON-RPC server listening on {bind}:{port}");
                    }
                    Err(e) => tracing::error!("MCP server failed to start: {e}"),
                }
            }
            #[cfg(feature = "mcp-sdk")]
            McpMode::Sdk => {
                match mcp::server_sdk::start(ctx, token, tls, stop.clone(), wait_for_port) {
                    Ok(port) => {
                        self.mcp.stop = Some(stop);
                        // Publish the actual port so it can be checked/matched.
                        let _ = self.library.set_setting("mcp_port", &port.to_string());
                        tracing::info!("MCP SDK (rmcp) server listening on {bind}:{port}");
                    }
                    Err(e) => tracing::error!("MCP SDK server failed to start: {e}"),
                }
            }
            // `from_setting` never yields `Sdk` in a build without the backend;
            // the arm only keeps the match exhaustive.
            #[cfg(not(feature = "mcp-sdk"))]
            McpMode::Sdk => {
                tracing::warn!("MCP SDK backend is not compiled into this build");
            }
            McpMode::Off => {}
        }
    }

    /// Stops a running MCP server (best effort; the thread exits on its next
    /// poll). Returns whether one was running.
    pub(crate) fn stop_mcp_server(&mut self) -> bool {
        match self.mcp.stop.take() {
            Some(stop) => {
                stop.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// The stored bearer token, or "" while none exists yet. Read from the
    /// keyring once, then kept in [`McpState::token`].
    pub(crate) fn stored_mcp_token(&self) -> String {
        if let Some(t) = self.mcp.token.borrow().as_ref() {
            return t.clone();
        }
        let token = self
            .library
            .get_secret_setting("mcp_token")
            .ok()
            .flatten()
            .unwrap_or_default();
        *self.mcp.token.borrow_mut() = Some(token.clone());
        token
    }

    /// Persists `token` (Secret Service when available, like the other
    /// credentials) and keeps it as the in-memory copy.
    fn store_mcp_token(&self, token: &str) {
        let _ = self.library.set_secret_setting("mcp_token", token);
        *self.mcp.token.borrow_mut() = Some(token.to_string());
    }

    /// The bearer token for the server, generated and stored on first use.
    fn mcp_token(&self) -> String {
        let token = self.stored_mcp_token();
        if !token.is_empty() {
            return token;
        }
        let token = crate::core::sync::crypto::generate_token(32);
        self.store_mcp_token(&token);
        token
    }
}

fn paths_to_strings(paths: &[std::path::PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

/// Constructs the initial (server-off) MCP state for the `App` literal.
impl McpState {
    pub(crate) fn new() -> Self {
        Self {
            now: mcp::new_handle(),
            jobs: std::sync::Arc::new(mcp::jobs::Jobs::default()),
            stop: None,
            sync: mcp::new_sync_handle(),
            token: std::cell::RefCell::new(None),
        }
    }
}
