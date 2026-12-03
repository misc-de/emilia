//! YouTube integration via the `yt-dlp` zipapp.
//!
//! The Flatpak ships a **pinned, checksum-verified** `yt-dlp` in `/app/bin` (see
//! the manifest), so the feature works out of the box once the user enables
//! YouTube — no unverified runtime download. Because YouTube frequently breaks
//! older `yt-dlp` versions, a newer copy can be fetched on demand into the app
//! data dir ([`download_ytdlp`], stable release or nightly depending on how old
//! stable is). Such a copy is only installed after its OpenPGP-signed checksum
//! list checks out against the embedded yt-dlp release key ([`verify`]); it then
//! **takes precedence** over the bundled baseline. Outside the Flatpak a
//! `yt-dlp` on `PATH` is used (or the on-demand download). The managed zipapp
//! is run via `python3` (provided by the GNOME runtime); a `PATH` binary runs
//! via its own shebang.
//!
//! Nothing here ever reads or writes the user's audio files. Streaming hands a
//! direct `https` audio URL (resolved via `yt-dlp -g -f bestaudio`) to
//! `playbin3`; offline copies land under the data dir. The module shells out to
//! the binary exactly like [`crate::core::fingerprint`] (fpcalc) and
//! [`crate::core::output`] (pactl). All operations are **blocking** – call them
//! only from worker/background threads.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde::Deserialize;

use crate::core::net;
use crate::core::proc;
use crate::core::xml;

mod verify;

/// Asset directory of the official "latest" release. The zipapp (`yt-dlp`, a
/// self-contained Python program; needs the runtime's `python3`, which the
/// GNOME Platform provides) is fetched from here together with `SHA2-256SUMS`
/// and its signature `SHA2-256SUMS.sig`.
const YTDLP_RELEASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";
/// Same assets built from master (signed with the same key). Used when the
/// stable release has gone stale – see [`download_ytdlp`].
const YTDLP_NIGHTLY_RELEASE: &str =
    "https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/";
/// Upper bound for the checksum list and its signature (both ~2 KB).
const YTDLP_SUMS_CAP: u64 = 64 * 1024;
/// How old the stable release may be before the nightly is preferred. YouTube
/// breaks extractors far more often than yt-dlp cuts stable releases: in August
/// 2026 the six-week-old stable still *resolved* formats but every download died
/// with `HTTP 403`, and no newer stable existed — so an update could not fix the
/// very breakage it was invoked for. A stale stable is treated as suspect.
const STABLE_MAX_AGE_DAYS: i64 = 14;

/// `yt-dlp --version` (a `python3` cold start, no network) — generous probe.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
/// Resolving a stream URL hits the network but downloads no media.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(90);
/// Listing playlist/search entries (`--dump-json`) over the network.
const DUMP_TIMEOUT: Duration = Duration::from_secs(120);
/// A full audio download / ffmpeg transcode can legitimately take minutes on a
/// long track or slow link; this is only a backstop against a fully hung
/// process. Network stalls are caught sooner by yt-dlp's `--socket-timeout`.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(1800);
/// Per-socket stall timeout passed to yt-dlp so a dead connection aborts in
/// seconds instead of waiting out the wall-clock backstop.
const SOCKET_TIMEOUT_SECS: &str = "30";

/// From this runtime on, a video is treated as **long-form** — a talk, stream,
/// mix or podcast rather than a song. Only those remember a watch position and
/// show a progress line in the lists; resuming a 3-minute track mid-way is not
/// what anyone expects.
pub const LONGFORM_SECS: i64 = 600;

/// Whether a runtime (in seconds, `None` = unknown) counts as long-form.
pub fn is_longform(duration_secs: Option<i64>) -> bool {
    duration_secs.is_some_and(|d| d > LONGFORM_SECS)
}

/// `$XDG_DATA_HOME/emilia/bin` – where the managed `yt-dlp` zipapp lives.
pub fn ytdlp_dir() -> PathBuf {
    let mut dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    dir.push("emilia");
    dir.push("bin");
    dir
}

/// Path of the managed `yt-dlp` zipapp.
pub fn ytdlp_path() -> PathBuf {
    ytdlp_dir().join("yt-dlp")
}

/// Marker written next to the managed zipapp once a signature-verified copy is
/// installed (holds its SHA-256). Copies downloaded by older app versions,
/// which skipped verification, lack it and are therefore not run.
fn ytdlp_verified_marker() -> PathBuf {
    ytdlp_dir().join("yt-dlp.verified")
}

/// `$XDG_DATA_HOME/emilia/youtube` – offline audio downloads (under the data
/// dir, next to the library DB, so the OS won't purge them like `~/.cache`).
pub fn yt_download_dir() -> PathBuf {
    let mut dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    dir.push("emilia");
    dir.push("youtube");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// A `Command` invoking `yt-dlp`. Prefers the user-updated copy in the data dir
/// (written by [`download_ytdlp`], and only if it was signature-verified — see
/// [`ytdlp_verified_marker`]); when that is absent it falls back to a
/// `yt-dlp` on `PATH` — in the Flatpak the bundled `/app/bin/yt-dlp`, natively a
/// system install. The managed zipapp is run via `python3`; the `PATH` variant
/// is self-executable via its shebang. Callers that parse output add
/// `--ignore-config`/`--no-warnings`.
fn ytdlp() -> Command {
    let managed = ytdlp_path();
    if managed.exists() && ytdlp_verified_marker().exists() {
        let mut c = Command::new("python3");
        c.arg(managed);
        c
    } else {
        Command::new("yt-dlp")
    }
}

/// Cached answer of [`available`] plus when it was probed. Probing spawns
/// `yt-dlp --version` — a full `python3` cold start (~0.6 s) — which is far too
/// expensive for a question asked on every listing, every page open and every
/// MCP call.
static AVAILABLE: std::sync::Mutex<Option<(bool, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// How long a *negative* probe is trusted. A "yes" cannot become a "no" while we
/// run, but a yt-dlp installed from the outside should be picked up without an
/// app restart — so a "no" is re-probed after a while.
const AVAILABLE_MISS_TTL: Duration = Duration::from_secs(60);

/// Whether a usable `yt-dlp` is present — the user-updated copy, or one on
/// `PATH` (e.g. the bundled `/app/bin/yt-dlp` in the Flatpak). The answer is
/// cached (see [`AVAILABLE`]); [`fetch_ytdlp`] drops the cache after installing.
pub fn available() -> bool {
    let mut slot = AVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((yes, probed_at)) = *slot
        && (yes || probed_at.elapsed() < AVAILABLE_MISS_TTL)
    {
        return yes;
    }
    // Held across the probe on purpose: concurrent callers wait for this answer
    // instead of each spawning their own `--version` process.
    let yes = version().is_some();
    *slot = Some((yes, std::time::Instant::now()));
    yes
}

/// Forgets the cached [`available`] answer (after installing/replacing yt-dlp).
fn reset_available_cache() {
    *AVAILABLE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The installed `yt-dlp` version string (e.g. `2026.03.17`), or `None` if it is
/// not installed/runnable. Spawns the binary – cheap, but prefer a worker thread.
pub fn version() -> Option<String> {
    let mut cmd = ytdlp();
    cmd.arg("--version");
    let out = proc::output_timeout(&mut cmd, VERSION_TIMEOUT).ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// Installs the newest usable `yt-dlp` zipapp: the stable release when it is
/// fresh, otherwise the nightly. Falling back matters because a stale stable is
/// exactly the case where "update yt-dlp" would otherwise be a no-op against a
/// broken extractor (see [`STABLE_MAX_AGE_DAYS`]). Returns the installed
/// version. **Network – worker threads only.**
pub fn download_ytdlp() -> Result<String> {
    // Several triggers can fire at once (new-app-version refresh, the 12-h
    // auto-update, the settings button); they would all write the same `.part`
    // file. Whoever comes second just waits and reports what the first one
    // installed.
    static FETCH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = match FETCH.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::WouldBlock) => {
            drop(FETCH.lock());
            return version().ok_or_else(|| anyhow!("yt-dlp is not installed"));
        }
        // A panicked fetch left nothing half-done behind (`fetch_ytdlp` only
        // renames a complete download), so the lock is safe to reuse.
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
    };
    let stable = fetch_ytdlp(YTDLP_RELEASE);
    if let Ok(v) = &stable {
        // An unparseable version is not evidence of staleness – keep stable.
        if release_age_days(v).is_none_or(|age| age <= STABLE_MAX_AGE_DAYS) {
            return stable;
        }
    }
    // Stable is unusable or stale; the nightly tracks extractor fixes. If even
    // that fails, report the stable outcome – it is what is on disk.
    fetch_ytdlp(YTDLP_NIGHTLY_RELEASE).or(stable)
}

/// Fetches the `yt-dlp` zipapp from the release asset directory `base` into the
/// managed path: downloads it to a temporary `*.part` file, verifies it against
/// the release's signed `SHA2-256SUMS` ([`verify::verify_update`]), makes it
/// executable and renames it into place, then checks it runs. Returns the
/// installed version.
fn fetch_ytdlp(base: &str) -> Result<String> {
    let dir = ytdlp_dir();
    std::fs::create_dir_all(&dir)?;
    let dest = ytdlp_path();
    let tmp = crate::core::net::part_path(&dest);

    // Never leave a half-written or unverified zipapp behind: `dest` keeps
    // whatever copy already worked (or the bundled one stays in use), and the
    // next attempt (or channel) starts clean.
    let staged = (|| -> Result<[u8; 32]> {
        let sums = download_bytes(&format!("{base}SHA2-256SUMS"), YTDLP_SUMS_CAP)?;
        let sig = download_bytes(&format!("{base}SHA2-256SUMS.sig"), YTDLP_SUMS_CAP)?;
        download_to(&format!("{base}{}", verify::ZIPAPP_NAME), &tmp)?;
        let zipapp = std::fs::read(&tmp)?;
        let digest = verify::verify_update(&zipapp, &sums, &sig)?;
        set_executable(&tmp)?;
        Ok(digest)
    })();
    let digest = match staged {
        Ok(d) => d,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!("yt-dlp update from {base} not installed: {e:#}");
            return Err(e);
        }
    };
    std::fs::rename(&tmp, &dest)?;
    // Written after the rename: a crash in between leaves the copy unmarked,
    // i.e. ignored until the next successful update — never the reverse.
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(ytdlp_verified_marker(), format!("{hex}  yt-dlp\n"))?;
    // A copy just appeared (or replaced an unusable one) — a cached "not
    // installed" from before must not stick around.
    reset_available_cache();

    version().ok_or_else(|| anyhow!("yt-dlp was downloaded but does not run"))
}

/// HTTP agent for the yt-dlp downloads. A stalled connection (e.g. a Wi-Fi
/// switch on the phone) must not hang the worker forever – that would leave the
/// "updating" state stuck.
fn ytdlp_agent() -> ureq::Agent {
    crate::core::tls::http_agent()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .timeout(Duration::from_secs(10 * 60))
        .build()
}

/// Fetches a small file (at most `cap` bytes) into memory.
fn download_bytes(url: &str, cap: u64) -> Result<Vec<u8>> {
    let resp = ytdlp_agent().get(url).call()?;
    let expected = crate::core::net::check_content_length(&resp, cap)?;
    let mut out = Vec::new();
    resp.into_reader().take(cap).read_to_end(&mut out)?;
    crate::core::net::check_complete(out.len() as u64, expected)?;
    Ok(out)
}

/// Streams `url` into `tmp`, treating an empty response as a failure.
fn download_to(url: &str, tmp: &Path) -> Result<()> {
    let resp = ytdlp_agent().get(url).call()?;
    // generous cap; the zipapp is only a few MB
    const CAP: u64 = 64 * 1024 * 1024;
    let expected = crate::core::net::check_content_length(&resp, CAP)?;
    let mut reader = resp.into_reader().take(CAP);
    let mut file = std::fs::File::create(tmp)?;
    let written = std::io::copy(&mut reader, &mut file)?;
    file.sync_all()?;
    if written == 0 {
        return Err(anyhow!("downloaded yt-dlp is empty"));
    }
    // A half-transferred zipapp would fail the `version()` probe later anyway;
    // catching it here reports the real cause instead of "does not run".
    crate::core::net::check_complete(written, expected)?;
    Ok(())
}

/// Age in days of a `yt-dlp` release, read from its date-based version string
/// (`YYYY.MM.DD`; nightlies append a `.HHMMSS` build stamp). `None` when the
/// string is not such a date – callers must then not infer staleness.
fn release_age_days(version: &str) -> Option<i64> {
    let mut parts = version.trim().split('.');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let now_days = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64 / 86_400;
    Some(now_days - days_from_civil(y, m, d))
}

/// Days since the Unix epoch for a civil date (algorithm after Howard Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Re-downloads `yt-dlp` (YouTube changes frequently break older versions).
/// Identical to [`download_ytdlp`]; kept separate for a clear call site /
/// intent at the UI layer.
pub fn update_ytdlp() -> Result<String> {
    download_ytdlp()
}

/// Age of the **managed** (app-downloaded) `yt-dlp` copy since it was last
/// written, or `None` when there is no managed copy. A system/Flatpak `yt-dlp`
/// on `PATH` is intentionally not reported here — it is not ours to update, so
/// the auto-updater leaves it alone.
pub fn managed_age() -> Option<Duration> {
    let modified = std::fs::metadata(ytdlp_path()).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

/// What a search/listing hit represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum YtKind {
    Video,
    Playlist,
    Channel,
}

/// A single video with everything a full dump gives: [`YtResult`] plus its
/// description and jump marks (`ms` → label), the YouTube counterpart of a
/// podcast episode's shownotes and chapters.
#[derive(Debug, Clone)]
pub struct YtDetails {
    pub meta: YtResult,
    pub description: Option<String>,
    pub chapters: Vec<(i64, String)>,
}

/// A single search or listing result: enough to display it and act on it
/// (subscribe a channel, open a playlist, play/add a video). Serializable so a
/// fetched playlist's song list can be cached in the DB (see
/// `Library::set_yt_playlist_cache`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct YtResult {
    pub kind: YtKind,
    /// Video id | playlist id | channel id (or handle) – stable identifier.
    pub id: String,
    /// Canonical watch/playlist/channel URL (what yt-dlp should be handed).
    pub url: String,
    pub title: String,
    /// Uploader/channel name (for videos and playlists).
    pub uploader: Option<String>,
    /// Duration in seconds (videos only).
    pub duration: Option<i64>,
    pub thumbnail: Option<String>,
}

/// Canonical watch URL for a video id.
pub fn watch_url(video_id: &str) -> String {
    format!("https://www.youtube.com/watch?v={video_id}")
}

/// Extracts the 11-character video id from a pasted YouTube **video** URL
/// (`watch?v=`, `youtu.be/<id>`, `shorts/<id>`, `embed/<id>`, `live/<id>`),
/// tolerating `www.`/`m.`/`music.` hosts and extra query parameters. Returns
/// `None` for non-URL search terms and for playlist/channel URLs – so the search
/// box can resolve a direct link to that exact video instead of running it as a
/// free-text query.
pub fn video_id_from_url(s: &str) -> Option<String> {
    let s = s.trim();
    let after = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let (host, rest) = after.split_once('/').unwrap_or((after, ""));
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);

    // youtu.be/<id>[?…]
    if host == "youtu.be" {
        return clean_video_id(rest);
    }
    if !(host == "youtube.com" || host == "m.youtube.com" || host == "music.youtube.com") {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    // Path-based players: /shorts/<id>, /embed/<id>, /live/<id>, /v/<id>.
    for prefix in ["shorts/", "embed/", "live/", "v/"] {
        if let Some(id) = path.strip_prefix(prefix) {
            return clean_video_id(id);
        }
    }
    // /watch?v=<id>
    if path == "watch" {
        return query
            .split('&')
            .find_map(|kv| kv.strip_prefix("v="))
            .and_then(clean_video_id);
    }
    None
}

/// Whether `s` is exactly a YouTube video id: 11 characters of `[A-Za-z0-9_-]`.
/// Ids end up in file names and in yt-dlp's output template, so anything else
/// (path separators, `%(…)s` fields) must never get that far.
pub fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Takes the leading run of valid YouTube-id characters and accepts it only when
/// it yields the canonical 11-character id (so trailing path/query bits are
/// ignored, and a too-short fragment is rejected).
fn clean_video_id(s: &str) -> Option<String> {
    let id: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(11)
        .collect();
    (id.len() == 11).then_some(id)
}

/// Normalises a channel/uploader name into an artist name: YouTube Music
/// auto-channels are `"<Artist> - Topic"` and official channels often end in
/// `"VEVO"` or `" Official"` – strip those so the external-DB
/// (Deezer/MusicBrainz) query matches.
pub fn clean_channel_name(name: &str) -> String {
    let mut s = name.trim();
    if let Some(stripped) = s.strip_suffix(" - Topic") {
        s = stripped.trim();
    }
    for suffix in ["VEVO", " Official"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim_end();
        }
    }
    s.to_string()
}

/// Drops a trailing tag group like "(Official Video)", "[Lyrics]" or
/// "(Official Audio)" from a video title. Only groups that clearly look like a
/// production tag (by keyword) are removed, so real bracketed names survive.
fn strip_title_noise(raw: &str) -> String {
    const NOISE: &[&str] = &[
        "official",
        "offiziell",
        "video",
        "audio",
        "lyric",
        "visualizer",
        "remaster",
        "explicit",
    ];
    let mut s = raw.trim().to_string();
    loop {
        let trimmed = s.trim_end();
        let (open, close) = match trimmed.chars().last() {
            Some(')') => ('(', ')'),
            Some(']') => ('[', ']'),
            _ => break,
        };
        let Some(open_idx) = trimmed.rfind(open) else {
            break;
        };
        // `open`/`close` are ASCII (1 byte), so these byte slices are valid.
        let inner = trimmed[open_idx + 1..trimmed.len() - close.len_utf8()].to_lowercase();
        if NOISE.iter().any(|k| inner.contains(k)) {
            s = trimmed[..open_idx].trim_end().to_string();
        } else {
            break;
        }
    }
    s
}

/// Splits a YouTube video title into `(artist, album, title)` for display in the
/// detail view. Music titles are usually `"Artist - Title"`, sometimes
/// `"Artist - Album - Title"`; Topic/auto uploads often carry just the song
/// name, so the channel (cleaned of "- Topic"/"VEVO") is the artist fallback.
/// En/em dashes, `//`, `|` and `•` are treated like the `" - "` separator, the
/// quotes around a name are dropped; trailing tag groups (e.g. "(Official
/// Video)") are dropped first.
pub fn split_title(raw: &str, channel: Option<&str>) -> (Option<String>, Option<String>, String) {
    let cleaned = strip_title_noise(raw);
    // YouTube uses a spaced hyphen / en dash / em dash between artist and title;
    // splitting on the *spaced* form avoids breaking names like "Twenty-One".
    let normalized = [" – ", " — ", " // ", " | ", " • "]
        .iter()
        .fold(cleaned.clone(), |t, sep| t.replace(sep, " - "));
    let parts: Vec<&str> = normalized
        .split(" - ")
        .map(|p| p.trim().trim_matches(['"', '„', '“', '”', '«', '»']).trim())
        .filter(|s| !s.is_empty())
        .collect();
    let chan_artist = channel
        .map(clean_channel_name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match parts.as_slice() {
        [] => (chan_artist, None, cleaned),
        [only] => (chan_artist, None, (*only).to_string()),
        [artist, title] => (Some((*artist).to_string()), None, (*title).to_string()),
        [artist, album, rest @ ..] => (
            Some((*artist).to_string()),
            Some((*album).to_string()),
            rest.join(" - "),
        ),
    }
}

/// Deterministic thumbnail URL for a video id. Unlike the per-resolution URLs
/// from the listing (whose `maxresdefault` variant 404s for many videos),
/// `hqdefault.jpg` always exists – so caching it reliably succeeds.
pub fn thumbnail_url(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
}

/// Synthetic library path of a YouTube track: `yt:<video_id>`. The video id is
/// globally unique, so – unlike the WebDAV `nc:<source_id>:<rel>` scheme – no
/// source id is needed. Resolved to a stream/file in `start_track_playback`.
pub fn yt_path(video_id: &str) -> String {
    format!("yt:{video_id}")
}

/// Splits a synthetic path `yt:<video_id>` into the video id.
pub fn parse_yt_path(path: &str) -> Option<String> {
    let id = path.strip_prefix("yt:")?.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Searches YouTube. For videos this uses the native `ytsearchN:` prefix; for
/// channels/playlists a YouTube search-results URL with the corresponding type
/// filter is handed to yt-dlp. Best effort – returns an empty list rather than
/// erroring on a search that yields nothing. **Network – worker threads only.**
pub fn search(query: &str, kind: YtKind, n: usize) -> Result<Vec<YtResult>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    // A pasted video link resolves to that exact video instead of being run as a
    // free-text search – regardless of the selected kind, since a watch link is
    // unambiguously a single video.
    if let Some(id) = video_id_from_url(query) {
        return Ok(vec![video_meta(&id)?]);
    }
    let n = n.clamp(1, 50);
    let source = match kind {
        YtKind::Video => format!("ytsearch{n}:{query}"),
        // YouTube search-results URL with the `sp` type filter (channels /
        // playlists). yt-dlp's search-URL extractor returns flat entries.
        YtKind::Channel => search_results_url(query, "EgIQAg%3D%3D"),
        YtKind::Playlist => search_results_url(query, "EgIQAw%3D%3D"),
    };
    let entries = dump_entries(&[
        "--flat-playlist",
        "--playlist-end",
        &n.to_string(),
        "--",
        &source,
    ])?;
    Ok(entries
        .into_iter()
        .filter_map(|e| e.into_result())
        // Keep only the kind that was searched for (the channel/playlist filter
        // pages can still surface the odd video).
        .filter(|r| r.kind == kind)
        .take(n)
        .collect())
}

/// Drops the ` YYYY-MM-DD HH:MM` timestamp yt-dlp appends to the title of a
/// live stream in a full (non-flat) extraction, so a saved stream keeps its
/// plain name.
pub fn strip_live_timestamp(title: &str) -> String {
    let t = title.trim_end();
    let b = t.as_bytes();
    // " 2026-09-26 09:19" = 17 bytes.
    if b.len() > 17 {
        let tail = &b[b.len() - 17..];
        let digit = |i: usize| tail[i].is_ascii_digit();
        let shape = tail[0] == b' '
            && (1..5).all(digit)
            && tail[5] == b'-'
            && (6..8).all(digit)
            && tail[8] == b'-'
            && (9..11).all(digit)
            && tail[11] == b' '
            && (12..14).all(digit)
            && tail[14] == b':'
            && (15..17).all(digit);
        if shape {
            return t[..t.len() - 17].trim_end().to_string();
        }
    }
    t.to_string()
}

/// Searches YouTube for streams that are **live right now** (24/7 radio
/// channels such as lofi beats). Uses the search page's "Live" filter and then
/// keeps only entries yt-dlp reports as `is_live` — the filter also lets
/// finished broadcasts and upcoming premieres through. Hits come back as
/// [`YtKind::Video`] (a live stream is a video id); they are played through
/// [`resolve_audio_url`], which picks the audio-only HLS rendition, and never
/// downloaded. **Network – worker threads only.**
pub fn search_live(query: &str, n: usize) -> Result<Vec<YtResult>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    // A pasted watch link: take it as is (its live state is checked on play).
    if let Some(id) = video_id_from_url(query) {
        let mut hit = video_meta(&id)?;
        hit.title = strip_live_timestamp(&hit.title);
        return Ok(vec![hit]);
    }
    let n = n.clamp(1, 50);
    let source = search_results_url(query, "EgJAAQ%3D%3D");
    // The filter page mixes in ended/upcoming streams, so fetch a few more than
    // asked and cut back after dropping those.
    let entries = dump_entries(&[
        "--flat-playlist",
        "--playlist-end",
        &(n * 2).min(60).to_string(),
        "--",
        &source,
    ])?;
    Ok(entries
        .into_iter()
        .filter(RawEntry::is_live_now)
        .filter_map(|e| e.into_result())
        .filter(|r| r.kind == YtKind::Video)
        .take(n)
        .collect())
}

/// Lists the entries (videos) of a channel or playlist URL. For a channel the
/// uploads tab is targeted (`…/videos`). **Network – worker threads only.**
pub fn list_entries(url: &str, limit: usize) -> Result<Vec<YtResult>> {
    let limit = limit.clamp(1, 200);
    let target = channel_videos_url(url);
    let entries = dump_entries(&[
        "--flat-playlist",
        "--playlist-end",
        &limit.to_string(),
        "--",
        &target,
    ])?;
    Ok(entries
        .into_iter()
        .filter_map(|e| e.into_result())
        .filter(|r| r.kind == YtKind::Video)
        .take(limit)
        .collect())
}

/// Coalesces the yt-dlp lookups started per play: skipping quickly through a
/// playlist must not start one yt-dlp process per skipped video. Take a
/// [`ticket`](Self::ticket) on the UI thread when the play starts; the worker
/// then asks [`settled`](Self::settled) before running yt-dlp and skips the
/// lookup when a newer play came in meanwhile.
pub struct LatestOnly(std::sync::atomic::AtomicU64);

impl LatestOnly {
    pub const fn new() -> Self {
        Self(std::sync::atomic::AtomicU64::new(0))
    }

    /// Registers a new request and returns its ticket.
    pub fn ticket(&self) -> u64 {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    /// Waits `settle` (worker threads only), then reports whether `ticket` is
    /// still the newest request.
    pub fn settled(&self, ticket: u64, settle: Duration) -> bool {
        if !settle.is_zero() {
            std::thread::sleep(settle);
        }
        self.0.load(std::sync::atomic::Ordering::SeqCst) == ticket
    }
}

/// Gate for resolving the stream address of the video (or live stream) that is
/// about to play.
pub static PLAY_RESOLVE: LatestOnly = LatestOnly::new();
/// Gate for the per-play detail lookup (description, chapters, metadata).
pub static PLAY_DETAILS: LatestOnly = LatestOnly::new();
/// Short pause before resolving, so a burst of skips settles on its last video.
pub const RESOLVE_SETTLE: Duration = Duration::from_millis(250);
/// The detail lookup is not urgent; wait until playback has clearly settled.
pub const DETAILS_SETTLE: Duration = Duration::from_millis(1500);

/// Resolves a direct, playable `https` audio stream URL for a video (best audio
/// only – no ffmpeg muxing needed). The URL is short-lived (it expires), so it
/// is resolved fresh on every play and never cached. **Network – worker only.**
pub fn resolve_audio_url(video_id_or_url: &str) -> Result<String> {
    let url = to_url(video_id_or_url);
    let mut cmd = ytdlp();
    cmd.args([
        "--ignore-config",
        "--no-warnings",
        "--no-playlist",
        "--socket-timeout",
        SOCKET_TIMEOUT_SECS,
        "-f",
        "bestaudio/best",
        "-g",
    ])
    .arg("--")
    .arg(&url);
    let out = proc::output_timeout(&mut cmd, RESOLVE_TIMEOUT)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        note_extraction(false, &err);
        return Err(anyhow!("yt-dlp -g failed: {}", err.trim()));
    }
    note_extraction(true, "");
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("https://"))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("yt-dlp returned no stream URL"))
}

/// Downloads the best audio of a video into [`yt_download_dir`] under the name
/// `<video_id>.<ext>` (yt-dlp picks the real extension) and returns the produced
/// file path. **Network – worker threads only.**
pub fn download_audio(video_id: &str) -> Result<PathBuf> {
    download_audio_progress(video_id, |_| {})
}

/// Like [`download_audio`], but reports the live download percentage (0–100)
/// via `on_pct`, called only when the rounded value changes. Streams yt-dlp's
/// `--newline` progress lines through a marker template so the percent is
/// unambiguous to parse. **Network – worker threads only.**
pub fn download_audio_progress(video_id: &str, mut on_pct: impl FnMut(u8)) -> Result<PathBuf> {
    // The id becomes part of a path and of yt-dlp's output template.
    if !is_video_id(video_id) {
        return Err(anyhow!("invalid YouTube video id"));
    }
    let dir = yt_download_dir();
    // Clear any stale fragment/previous copy for this id so the glob is unambiguous.
    if let Some(old) = find_download(video_id) {
        let _ = std::fs::remove_file(old);
    }
    let template = dir.join(format!("{video_id}.%(ext)s"));
    let mut cmd = ytdlp();
    cmd.args([
        "--ignore-config",
        "--no-warnings",
        "--no-playlist",
        // Emit progress as discrete `\n`-terminated lines (not `\r`-refreshed)
        // so a line reader sees each update; the `EMILIA_PCT ` marker lets us
        // pick our percent out of yt-dlp's other stdout chatter, and `--color`
        // off keeps ANSI codes out of the number.
        "--newline",
        "--color",
        "no_color",
        "--progress-template",
        "download:EMILIA_PCT %(progress._percent_str)s",
        "--socket-timeout",
        SOCKET_TIMEOUT_SECS,
        "-f",
        "bestaudio/best",
        "-o",
    ])
    .arg(&template)
    .arg("--")
    .arg(watch_url(video_id));
    let mut last = 101u8; // impossible value → first real reading always fires
    let status = proc::status_timeout_lines(&mut cmd, DOWNLOAD_TIMEOUT, |line| {
        if let Some(pct) = parse_progress_pct(line)
            && pct != last
        {
            last = pct;
            on_pct(pct);
        }
    })?;
    if !status.success() {
        return Err(anyhow!("yt-dlp download failed"));
    }
    find_download(video_id).ok_or_else(|| anyhow!("download produced no file"))
}

/// Parses a percent (0–100) out of a yt-dlp `--progress-template` line of the
/// form `EMILIA_PCT  42.3%`. Returns `None` for any other stdout line.
fn parse_progress_pct(line: &str) -> Option<u8> {
    let rest = line.trim().strip_prefix("EMILIA_PCT")?;
    let num = rest.split('%').next()?.trim();
    let val: f64 = num.parse().ok()?;
    Some(val.round().clamp(0.0, 100.0) as u8)
}

/// Locates an already downloaded offline audio file for a video id (any
/// extension), ignoring incomplete `*.part` files. Filesystem only – cheap.
pub fn find_download(video_id: &str) -> Option<PathBuf> {
    // An empty or odd id would prefix-match unrelated files.
    if !is_video_id(video_id) {
        return None;
    }
    let dir = yt_download_dir();
    let prefix = format!("{video_id}.");
    std::fs::read_dir(&dir).ok()?.flatten().find_map(|e| {
        let p = e.path();
        let name = p.file_name()?.to_string_lossy().into_owned();
        (name.starts_with(&prefix) && !name.ends_with(".part")).then_some(p)
    })
}

/// Transcodes a downloaded audio file to a tagged MP3 at `dest` via ffmpeg
/// (present in the GNOME runtime). Embeds the tags so the library scanner reads
/// proper metadata. **Blocking – worker threads only.**
#[allow(clippy::too_many_arguments)]
pub fn transcode_to_mp3_meta(
    source: &Path,
    dest: &Path,
    title: &str,
    artist: Option<&str>,
    album: Option<&str>,
    track_no: Option<u32>,
    disc: Option<u32>,
    year: Option<i32>,
    genre: Option<&str>,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y")
        .arg("-i")
        .arg(source)
        .arg("-vn")
        .args(["-c:a", "libmp3lame", "-q:a", "2", "-id3v2_version", "3"])
        .args(["-metadata", &format!("title={title}")]);
    if let Some(a) = artist.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-metadata", &format!("artist={a}")]);
    }
    if let Some(al) = album.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-metadata", &format!("album={al}")]);
    }
    if let Some(tn) = track_no {
        cmd.args(["-metadata", &format!("track={tn}")]);
    }
    if let Some(d) = disc {
        cmd.args(["-metadata", &format!("disc={d}")]);
    }
    if let Some(y) = year {
        cmd.args(["-metadata", &format!("date={y}")]);
    }
    if let Some(g) = genre.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-metadata", &format!("genre={g}")]);
    }
    cmd.arg(dest);
    let status = proc::status_timeout(&mut cmd, DOWNLOAD_TIMEOUT)?;
    if !status.success() {
        return Err(anyhow!("ffmpeg transcode failed"));
    }
    Ok(())
}

/// Sanitizes a string into a safe single-path-component filename.
pub fn sanitize_filename(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if "/\\:*?\"<>|\0\n\r\t".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    let base = if trimmed.is_empty() {
        "untitled"
    } else {
        trimmed
    };
    base.chars().take(120).collect()
}

/// The `UC…` channel id contained in a `/channel/UC…` URL, if present.
pub fn channel_id_from_url(url: &str) -> Option<String> {
    let rest = url.split("/channel/").nth(1)?;
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    id.starts_with("UC").then_some(id)
}

/// Fetches the channel's Atom feed (`feeds/videos.xml`) and returns a map
/// `video_id → published` (ISO-8601). The feed carries publication timestamps
/// that `--flat-playlist` omits; it covers roughly the newest 15 videos. Best
/// effort – empty on any error or for non-`UC…` ids. **Network – worker only.**
pub fn channel_rss_published(channel_id: &str) -> std::collections::HashMap<String, String> {
    if !channel_id.starts_with("UC") {
        return std::collections::HashMap::new();
    }
    let url = format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}");
    let agent = crate::core::tls::http_agent()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(20))
        .build();
    // Best effort: retry transient failures, but any final error (or a 404 →
    // Ok(None)) just yields an empty map — the caller treats it as "no dates".
    // `get_with_retry` sends the app-wide browser UA (None); YouTube's feed
    // returns 404 to the library's default UA, which used to drop all dates.
    let body = match net::get_with_retry(&agent, &url, None, "youtube channel feed") {
        Ok(Some(resp)) => {
            let mut s = String::new();
            if resp
                .into_reader()
                .take(4 * 1024 * 1024)
                .read_to_string(&mut s)
                .is_err()
            {
                return std::collections::HashMap::new();
            }
            s
        }
        _ => return std::collections::HashMap::new(),
    };
    parse_atom_published(&body)
}

/// Parses a YouTube channel Atom feed into `video_id → published` (ISO-8601).
fn parse_atom_published(body: &str) -> std::collections::HashMap<String, String> {
    use quick_xml::events::Event;
    let mut map = std::collections::HashMap::new();
    let mut reader = quick_xml::Reader::from_str(body);
    let mut in_entry = false;
    let mut field: Option<&'static str> = None;
    // A value arrives in pieces (`a &amp; b` is three events), so collect it
    // until the element closes. See `core::xml::push_text`.
    let mut text = String::new();
    let (mut cur_id, mut cur_pub): (Option<String>, Option<String>) = (None, None);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                match local_atom_name(e.name().as_ref()).as_str() {
                    "entry" => {
                        in_entry = true;
                        cur_id = None;
                        cur_pub = None;
                    }
                    "videoId" if in_entry => field = Some("id"),
                    "published" if in_entry => field = Some("published"),
                    _ => {}
                }
                text.clear();
            }
            Ok(ev @ (Event::Text(_) | Event::GeneralRef(_))) => {
                if field.is_some() {
                    xml::push_text(&mut text, &ev);
                }
            }
            Ok(Event::End(e)) => {
                let name = local_atom_name(e.name().as_ref());
                let val = text.trim().to_string();
                match (name.as_str(), field) {
                    ("videoId", Some("id")) => cur_id = Some(val),
                    ("published", Some("published")) => cur_pub = Some(val),
                    ("entry", _) => {
                        if let (Some(id), Some(p)) = (cur_id.take(), cur_pub.take()) {
                            map.insert(id, p);
                        }
                        in_entry = false;
                    }
                    _ => {}
                }
                field = None;
                text.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    map
}

#[cfg(test)]
mod tests {
    #[test]
    fn latest_only_lets_just_the_newest_request_through() {
        let gate = super::LatestOnly::new();
        let first = gate.ticket();
        assert!(gate.settled(first, super::Duration::ZERO));
        let second = gate.ticket();
        assert!(!gate.settled(first, super::Duration::ZERO));
        assert!(gate.settled(second, super::Duration::ZERO));
    }

    #[test]
    fn longform_starts_above_ten_minutes() {
        // Songs: no watch position, no progress line.
        assert!(!is_longform(None));
        assert!(!is_longform(Some(0)));
        assert!(!is_longform(Some(210)));
        assert!(!is_longform(Some(LONGFORM_SECS)));
        // Talks, streams, video podcasts.
        assert!(is_longform(Some(LONGFORM_SECS + 1)));
        assert!(is_longform(Some(4656)));
    }

    use super::*;

    #[test]
    fn live_titles_lose_the_extraction_timestamp() {
        assert_eq!(
            strip_live_timestamp("jazz lofi radio 🎷 beats 2026-09-26 09:19"),
            "jazz lofi radio 🎷 beats"
        );
        // Anything else stays as it is.
        assert_eq!(strip_live_timestamp("Mix 2026-09-26"), "Mix 2026-09-26");
        assert_eq!(strip_live_timestamp("short"), "short");
    }

    #[test]
    fn only_running_streams_count_as_live() {
        let entry = |json: &str| serde_json::from_str::<RawEntry>(json).unwrap();
        assert!(entry(r#"{"id":"a","live_status":"is_live"}"#).is_live_now());
        assert!(!entry(r#"{"id":"a","live_status":"was_live"}"#).is_live_now());
        assert!(!entry(r#"{"id":"a","live_status":"is_upcoming"}"#).is_live_now());
        // Older yt-dlp: only the boolean.
        assert!(entry(r#"{"id":"a","is_live":true}"#).is_live_now());
        assert!(!entry(r#"{"id":"a"}"#).is_live_now());
    }

    #[test]
    fn listing_entries_need_a_genuine_video_id() {
        let result = |json: &str| {
            serde_json::from_str::<RawEntry>(json)
                .unwrap()
                .into_result()
        };
        let ok = result(r#"{"id":"dQw4w9WgXcQ","title":"t"}"#).unwrap();
        assert_eq!((ok.kind, ok.id.as_str()), (YtKind::Video, "dQw4w9WgXcQ"));
        // Path tricks, template fields, wrong length → dropped.
        for bad in [
            "../../x/aaaa",
            "%(title)s__",
            "dQw4w9WgXcQx",
            "dQw4w9WgXc",
            "a/b-c_d.efg",
        ] {
            let json = serde_json::json!({ "id": bad }).to_string();
            assert!(result(&json).is_none(), "{bad}");
        }
        // Playlists and channels keep their own (longer) ids.
        let pl = result(r#"{"id":"PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG","_type":"playlist"}"#);
        assert_eq!(pl.unwrap().kind, YtKind::Playlist);
        let ch = result(
            r#"{"id":"UCuAXFkgsw1L7xaCfnd5JJOw","url":"https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw"}"#,
        );
        assert_eq!(ch.unwrap().kind, YtKind::Channel);
        // The download path guards on its own too.
        assert!(!is_video_id(""));
        assert!(find_download("").is_none());
        assert!(download_audio("../evil/x.y").is_err());
    }

    #[test]
    fn youtube_chapters_win_over_the_description() {
        let own = vec![
            RawChapter {
                start_time: Some(0.0),
                title: Some("Intro".into()),
            },
            RawChapter {
                start_time: Some(319.0),
                title: Some("Interview".into()),
            },
        ];
        let desc = "00:00 Something else\n05:19 And more";
        let got = chapters_from(Some(&own), Some(desc));
        assert_eq!(
            got,
            vec![(0, "Intro".to_string()), (319_000, "Interview".to_string())]
        );
    }

    #[test]
    fn without_own_chapters_the_description_timestamps_are_used() {
        let desc =
            "Kanal abonnieren: http://example.com\n\n00:00:00 - Anfang\n00:05:19 - Interview";
        let got = chapters_from(None, Some(desc));
        assert_eq!(
            got,
            vec![
                (0, "Anfang".to_string()),
                (319_000, "Interview".to_string())
            ]
        );
        // Nothing anywhere → no marks (and no panic on a missing description).
        assert!(chapters_from(None, None).is_empty());
        assert!(chapters_from(Some(&[]), Some("no timestamps here")).is_empty());
    }

    #[test]
    fn civil_dates_map_to_epoch_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1970, 1, 2), 1);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        // Leap day and the day after, to catch an off-by-one in the March-based
        // year shift.
        assert_eq!(days_from_civil(2024, 2, 29), 19_782);
        assert_eq!(days_from_civil(2024, 3, 1), 19_783);
        assert_eq!(days_from_civil(2026, 8, 18), 20_683);
    }

    #[test]
    fn release_age_reads_the_version_date() {
        let today = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            / 86_400;
        // Inverse of `days_from_civil`, so the test builds version strings from
        // day offsets instead of hard-coding dates it would age out of.
        let ymd = |days: i64| {
            let z = days + 719_468;
            let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let y = yoe + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            format!("{}.{m:02}.{d:02}", if m <= 2 { y + 1 } else { y })
        };
        assert_eq!(release_age_days(&ymd(today)), Some(0));
        assert_eq!(release_age_days(&ymd(today - 30)), Some(30));
        // Nightlies carry a build stamp after the date – still a valid date.
        assert_eq!(
            release_age_days(&format!("{}.073947", ymd(today - 3))),
            Some(3)
        );
        // Anything that is not a date must stay unknown, never "stale".
        assert_eq!(release_age_days("unknown"), None);
        assert_eq!(release_age_days("2026.13.01"), None);
        assert_eq!(release_age_days("2026.07"), None);
        assert_eq!(release_age_days(""), None);
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(a, t)| (a.to_string(), t.to_string()))
            .collect()
    }

    #[test]
    fn candidates_of_a_plain_artist_title_video() {
        assert_eq!(
            video_candidates(
                "Madonna & Sabrina Carpenter - Bring Your Love (Official Visualizer)",
                Some("Madonna"),
            ),
            pairs(&[
                ("Madonna & Sabrina Carpenter", "Bring Your Love"),
                ("Bring Your Love", "Madonna & Sabrina Carpenter"),
                ("Madonna", "Bring Your Love"),
                ("Madonna", "Madonna & Sabrina Carpenter"),
            ])
        );
    }

    #[test]
    fn candidates_of_titles_with_other_separators() {
        let c = video_candidates(
            "Die Toten Hosen // „Tage wie diese\" [Offizielles Musikvideo]",
            Some("DIE TOTEN HOSEN"),
        );
        assert_eq!(
            c[0],
            ("Die Toten Hosen".to_string(), "Tage wie diese".to_string())
        );
        let c = video_candidates(
            "Die Toten Hosen | Tage wie diese | English Subtitles & Original Lyrics",
            Some("LaLa Lyrics"),
        );
        assert!(c.contains(&("Die Toten Hosen".to_string(), "Tage wie diese".to_string())));
        let c = video_candidates("Die Toten Hosen • Tage wie diese • Karaoke", None);
        assert!(c.contains(&("Die Toten Hosen".to_string(), "Tage wie diese".to_string())));
    }

    #[test]
    fn candidates_turn_a_title_naming_the_channel_on_its_second_side() {
        let c = video_candidates(
            "Tom's Diner (Cover) - AnnenMayKantereit x Giant Rooks",
            Some("AnnenMayKantereit"),
        );
        assert_eq!(
            c[0],
            (
                "AnnenMayKantereit x Giant Rooks".to_string(),
                "Tom's Diner (Cover)".to_string()
            )
        );
    }

    #[test]
    fn candidates_of_a_song_name_without_an_artist() {
        assert_eq!(
            video_candidates("Song (Official Video)", Some("ArtistVEVO")),
            pairs(&[("Artist", "Song")])
        );
        assert_eq!(
            video_candidates("Song", Some("Queen Official")),
            pairs(&[("Queen", "Song")])
        );
        assert!(video_candidates("Song", None).is_empty());
    }

    #[test]
    fn candidates_trust_a_topic_channel_first() {
        let c = video_candidates("Song - Remastered 2011", Some("Artist - Topic"));
        assert_eq!(
            c[0],
            ("Artist".to_string(), "Song - Remastered 2011".to_string())
        );
    }

    #[test]
    fn candidates_without_the_channel_doubling_itself() {
        assert_eq!(
            video_candidates("Artist - Song", Some("Artist")),
            pairs(&[("Artist", "Song")])
        );
    }

    #[test]
    fn tags_keep_the_artist_a_song_list_asked_for() {
        use crate::core::online::TrackTags;
        let found = || TrackTags {
            artist: Some("P!NK".into()),
            title: "Song (Remastered)".into(),
            album: Some("Album".into()),
            year: Some(2001),
            ..Default::default()
        };
        let guess = || (Some("Pink".to_string()), "Song".to_string());
        // Named by the caller: its spelling stays, the rest is the database's.
        let t = resolve_tags(Some("Pink"), guess(), Some(found()));
        assert_eq!(t.artist.as_deref(), Some("Pink"));
        assert_eq!(t.title, "Song (Remastered)");
        assert_eq!(t.album.as_deref(), Some("Album"));
        assert_eq!(t.year, Some(2001));
        // Only guessed from the video: the database knows better.
        let t = resolve_tags(None, guess(), Some(found()));
        assert_eq!(t.artist.as_deref(), Some("P!NK"));
        // Unknown to the database: the cleaned-up guess.
        let t = resolve_tags(None, guess(), None);
        assert_eq!(t.artist.as_deref(), Some("Pink"));
        assert_eq!(t.title, "Song");
        assert_eq!(t.album, None);
    }

    #[test]
    fn tags_never_name_the_platform_as_album() {
        use crate::core::online::TrackTags;
        let found = TrackTags {
            title: "Song".into(),
            album: Some("YouTube".into()),
            ..Default::default()
        };
        let t = resolve_tags(None, (None, "Song".into()), Some(found));
        assert_eq!(t.album, None);
    }

    #[test]
    fn split_title_artist_and_title() {
        let (artist, album, title) = split_title("Daft Punk - Get Lucky", None);
        assert_eq!(artist.as_deref(), Some("Daft Punk"));
        assert_eq!(album, None);
        assert_eq!(title, "Get Lucky");
    }

    #[test]
    fn split_title_with_album() {
        let (artist, album, title) = split_title("Pink Floyd - The Wall - Hey You", None);
        assert_eq!(artist.as_deref(), Some("Pink Floyd"));
        assert_eq!(album.as_deref(), Some("The Wall"));
        assert_eq!(title, "Hey You");
    }

    #[test]
    fn progress_pct_parses_real_ytdlp_lines() {
        // Exact lines emitted by the `--progress-template` above (verified live).
        assert_eq!(parse_progress_pct("EMILIA_PCT   0.4%"), Some(0));
        assert_eq!(parse_progress_pct("EMILIA_PCT  12.6%"), Some(13));
        assert_eq!(parse_progress_pct("EMILIA_PCT  51.6%"), Some(52));
        assert_eq!(parse_progress_pct("EMILIA_PCT 100.0%"), Some(100));
    }

    #[test]
    fn progress_pct_ignores_other_stdout() {
        assert_eq!(
            parse_progress_pct("[download] Destination: test.webm"),
            None
        );
        assert_eq!(parse_progress_pct("[youtube] Extracting URL: …"), None);
        assert_eq!(parse_progress_pct(""), None);
    }

    #[test]
    fn split_title_strips_noise_and_uses_channel() {
        // Topic upload: title is just the song; artist comes from the channel.
        let (artist, album, title) =
            split_title("Get Lucky (Official Video)", Some("Daft Punk - Topic"));
        assert_eq!(artist.as_deref(), Some("Daft Punk"));
        assert_eq!(album, None);
        assert_eq!(title, "Get Lucky");
    }

    #[test]
    fn split_title_keeps_hyphenated_word() {
        // A spaced separator splits; an in-word hyphen must not.
        let (artist, _, title) = split_title("Twenty-One Pilots - Stressed Out", None);
        assert_eq!(artist.as_deref(), Some("Twenty-One Pilots"));
        assert_eq!(title, "Stressed Out");
    }

    #[test]
    fn video_id_from_url_handles_common_link_forms() {
        let id = "dQw4w9WgXcQ";
        assert_eq!(
            video_id_from_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").as_deref(),
            Some(id)
        );
        // Extra query params and a different host.
        assert_eq!(
            video_id_from_url("https://m.youtube.com/watch?v=dQw4w9WgXcQ&list=PL123&t=42s")
                .as_deref(),
            Some(id)
        );
        // Short link, shorts and youtu.be with trailing query.
        assert_eq!(
            video_id_from_url("https://youtu.be/dQw4w9WgXcQ?si=abc").as_deref(),
            Some(id)
        );
        assert_eq!(
            video_id_from_url("https://www.youtube.com/shorts/dQw4w9WgXcQ").as_deref(),
            Some(id)
        );
        // Not a video link → no id (plain search term, channel/playlist URL).
        assert_eq!(video_id_from_url("daft punk get lucky"), None);
        assert_eq!(
            video_id_from_url("https://www.youtube.com/@SomeChannel"),
            None
        );
        assert_eq!(
            video_id_from_url("https://www.youtube.com/playlist?list=PL123"),
            None
        );
    }

    #[test]
    fn parse_atom_extracts_video_dates() {
        // Trimmed YouTube channel feed: a channel-level <published> (must be
        // ignored) plus two <entry> elements with yt:videoId + published.
        let xml = r#"<?xml version="1.0"?>
        <feed xmlns:yt="http://www.youtube.com/xml/schemas/2015">
          <published>2015-03-18T15:36:55+00:00</published>
          <entry>
            <id>yt:video:AAA</id>
            <yt:videoId>AAA</yt:videoId>
            <title>First</title>
            <published>2026-06-04T06:49:58+00:00</published>
          </entry>
          <entry>
            <id>yt:video:BBB</id>
            <yt:videoId>BBB</yt:videoId>
            <title>Second</title>
            <published>2026-06-03T22:46:30+00:00</published>
          </entry>
        </feed>"#;
        let map = parse_atom_published(xml);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("AAA").map(String::as_str),
            Some("2026-06-04T06:49:58+00:00")
        );
        assert_eq!(
            map.get("BBB").map(String::as_str),
            Some("2026-06-03T22:46:30+00:00")
        );
        // The channel-level <published> must not leak in as an entry.
        assert!(!map.values().any(|v| v == "2015-03-18T15:36:55+00:00"));
    }

    #[test]
    fn channel_id_extracted_from_url() {
        assert_eq!(
            channel_id_from_url("https://www.youtube.com/channel/UCabc123/videos").as_deref(),
            Some("UCabc123")
        );
        assert_eq!(channel_id_from_url("https://www.youtube.com/@handle"), None);
    }
}

/// Local element name without namespace prefix (`yt:videoId` → `videoId`).
fn local_atom_name(qname: &str) -> String {
    match qname.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => qname.to_string(),
    }
}

/// Full metadata of a single video (title, uploader, duration, thumbnail) for
/// indexing it into the library with proper artist/title. **Network.**
pub fn video_meta(video_id_or_url: &str) -> Result<YtResult> {
    video_details(video_id_or_url).map(|d| d.meta)
}

/// Everything a single-video dump carries: the listing metadata plus the
/// description and its jump marks. One yt-dlp run — the caller that wants both
/// (playback, the detail dialog) must not pay for two. **Network.**
pub fn video_details(video_id_or_url: &str) -> Result<YtDetails> {
    let url = to_url(video_id_or_url);
    // No `--flat-playlist`: a full single-video dump carries uploader/duration,
    // the description and YouTube's chapter marks.
    let entries = dump_entries(&["--no-playlist", "--", &url])?;
    let entry = entries
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no metadata for {url}"))?;
    let description = entry.description.clone().filter(|d| !d.trim().is_empty());
    let chapters = chapters_from(entry.chapters.as_deref(), description.as_deref());
    let meta = entry
        .into_result()
        .ok_or_else(|| anyhow!("no metadata for {url}"))?;
    Ok(YtDetails {
        meta,
        description,
        chapters,
    })
}

/// Jump marks for a video: YouTube's own chapter list when it has one,
/// otherwise the timestamps in the description — the same "00:00 Intro" lines
/// podcast shownotes use, so both go through
/// [`crate::core::podcast::parse_chapters`].
fn chapters_from(chapters: Option<&[RawChapter]>, description: Option<&str>) -> Vec<(i64, String)> {
    let own: Vec<(i64, String)> = chapters
        .unwrap_or_default()
        .iter()
        .filter_map(|c| {
            let ms = (c.start_time? * 1000.0).round() as i64;
            let title = c.title.clone()?;
            (!title.trim().is_empty()).then(|| (ms.max(0), title))
        })
        .collect();
    if !own.is_empty() {
        return own;
    }
    description
        .map(crate::core::podcast::parse_chapters)
        .unwrap_or_default()
}

/// Lists a playlist's videos in playlist order (used by "add playlist to
/// collection"). Unlike [`list_entries`] the URL is taken as-is. **Network.**
pub fn list_playlist(url: &str, limit: usize) -> Result<Vec<YtResult>> {
    let limit = limit.clamp(1, 500);
    let entries = dump_entries(&[
        "--flat-playlist",
        "--playlist-end",
        &limit.to_string(),
        "--",
        url,
    ])?;
    Ok(entries
        .into_iter()
        .filter_map(|e| e.into_result())
        .filter(|r| r.kind == YtKind::Video)
        .collect())
}

// ---------------------------------------------------------------------------
// internals
// ---------------------------------------------------------------------------

/// A YouTube watch URL for a bare id; otherwise the string is already a URL.
fn to_url(video_id_or_url: &str) -> String {
    let s = video_id_or_url.trim();
    if s.starts_with("http://") || s.starts_with("https://") {
        s.to_string()
    } else {
        watch_url(s)
    }
}

/// YouTube search-results page URL with a type `sp` filter (channel/playlist).
fn search_results_url(query: &str, sp: &str) -> String {
    format!(
        "https://www.youtube.com/results?search_query={}&sp={sp}",
        crate::core::online::percent_encode(query),
    )
}

/// Targets a channel's uploads tab. Playlist URLs (carrying `list=`) and URLs
/// that already point at a tab are left untouched.
fn channel_videos_url(url: &str) -> String {
    let u = url.trim_end_matches('/');
    if u.contains("list=") || u.contains("watch?") {
        return url.to_string();
    }
    if u.ends_with("/videos") || u.ends_with("/streams") || u.ends_with("/shorts") {
        return u.to_string();
    }
    format!("{u}/videos")
}

/// Runs `yt-dlp --dump-json <extra args>` and parses one JSON object per line.
/// Lines that fail to parse are skipped (yt-dlp may interleave non-JSON notes).
/// Process-wide flag: the last extraction attempt failed in a way that looks
/// like YouTube changed and the installed yt-dlp can no longer parse it (the
/// recurring "cat and mouse" breakage), as opposed to a plain network error.
/// Set from the worker threads, read by the UI to show a banner.
static EXTRACTION_BROKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether YouTube extraction currently looks broken (see [`EXTRACTION_BROKEN`]).
pub fn extraction_broken() -> bool {
    EXTRACTION_BROKEN.load(std::sync::atomic::Ordering::Relaxed)
}

/// Heuristic: does this yt-dlp stderr indicate YouTube changed and yt-dlp needs
/// updating (vs. a transient network/availability error)? These are the typical
/// messages when the extractor breaks.
fn is_extraction_failure(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    [
        "unable to extract",
        "nsig extraction failed",
        "failed to extract any player response",
        "unable to download api page",
        "sign in to confirm",
        "precondition check failed",
        "requested format is not available",
        "http error 403",
    ]
    .iter()
    .any(|p| s.contains(p))
}

/// Records the outcome of an extraction attempt: a success clears the broken
/// flag, an extractor-style failure sets it. Transient errors leave it as is.
fn note_extraction(success: bool, stderr: &str) {
    use std::sync::atomic::Ordering::Relaxed;
    if success {
        EXTRACTION_BROKEN.store(false, Relaxed);
    } else if is_extraction_failure(stderr) {
        EXTRACTION_BROKEN.store(true, Relaxed);
    }
}

fn dump_entries(args: &[&str]) -> Result<Vec<RawEntry>> {
    if !available() {
        return Err(anyhow!("yt-dlp is not installed"));
    }
    // Prefer translated metadata (titles etc.) in the UI language, so a German
    // app doesn't show English titles when YouTube offers a localized one. Falls
    // back to the original when no translation exists; unknown extractor args are
    // ignored by yt-dlp.
    let lang_arg = format!("youtube:lang={}", crate::i18n::startup_language_code());
    let mut cmd = ytdlp();
    cmd.args([
        "--ignore-config",
        "--no-warnings",
        "--ignore-errors",
        "--socket-timeout",
        SOCKET_TIMEOUT_SECS,
        "--extractor-args",
        &lang_arg,
        "--dump-json",
    ])
    .args(args);
    let out = proc::output_timeout(&mut cmd, DUMP_TIMEOUT)?;
    // yt-dlp exits non-zero on partial failures (`--ignore-errors`); as long as
    // we got some parseable lines we use them.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let entries: Vec<RawEntry> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<RawEntry>(l).ok())
        .collect();
    // Any parseable entry means extraction still works; otherwise inspect stderr.
    note_extraction(!entries.is_empty(), &String::from_utf8_lossy(&out.stderr));
    if entries.is_empty() && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("yt-dlp failed: {}", err.trim()));
    }
    Ok(entries)
}

/// Raw flat-playlist JSON entry (only the fields we need; everything optional).
#[derive(Deserialize)]
struct RawEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    webpage_url: Option<String>,
    #[serde(default)]
    ie_key: Option<String>,
    #[serde(default, rename = "_type")]
    type_: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    thumbnails: Vec<RawThumb>,
    /// Full video description (single-video dumps only — a `--flat-playlist`
    /// entry has none).
    #[serde(default)]
    description: Option<String>,
    /// YouTube's own chapter marks, when the video has them.
    #[serde(default)]
    chapters: Option<Vec<RawChapter>>,
    /// `is_live` / `was_live` / `is_upcoming` / `not_live` / `post_live`.
    #[serde(default)]
    live_status: Option<String>,
    #[serde(default)]
    is_live: Option<bool>,
}

/// One chapter of yt-dlp's `chapters` array.
#[derive(Deserialize)]
struct RawChapter {
    #[serde(default)]
    start_time: Option<f64>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize)]
struct RawThumb {
    #[serde(default)]
    url: Option<String>,
}

impl RawEntry {
    /// Whether the entry is a stream broadcasting right now.
    fn is_live_now(&self) -> bool {
        match self.live_status.as_deref() {
            Some(status) => status == "is_live",
            None => self.is_live == Some(true),
        }
    }

    fn into_result(self) -> Option<YtResult> {
        let id = self.id.clone().filter(|s| !s.trim().is_empty())?;
        let url = self
            .webpage_url
            .clone()
            .or_else(|| self.url.clone())
            .filter(|s| !s.trim().is_empty());
        let kind = self.classify(url.as_deref());
        // A video id is joined into download paths and yt-dlp's output template
        // later; drop entries whose id is not a genuine one.
        if kind == YtKind::Video && !is_video_id(&id) {
            return None;
        }
        let title = self
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| id.clone());
        let canonical = match kind {
            YtKind::Video => watch_url(&id),
            YtKind::Playlist => url
                .clone()
                .filter(|u| u.contains("list="))
                .unwrap_or_else(|| format!("https://www.youtube.com/playlist?list={id}")),
            YtKind::Channel => url
                .clone()
                .unwrap_or_else(|| format!("https://www.youtube.com/channel/{id}")),
        };
        // For videos use the deterministic `hqdefault` thumbnail (always exists);
        // for channels/playlists take the largest from the listing.
        let thumbnail = match kind {
            YtKind::Video => Some(thumbnail_url(&id)),
            _ => self
                .thumbnails
                .iter()
                .rev()
                .find_map(|t| t.url.clone())
                .or(self.thumbnail.clone())
                .filter(|s| !s.trim().is_empty()),
        };
        Some(YtResult {
            kind,
            id,
            url: canonical,
            title,
            uploader: self
                .uploader
                .or(self.channel)
                .filter(|s| !s.trim().is_empty()),
            duration: self.duration.map(|d| d as i64),
            thumbnail,
        })
    }

    /// Classifies a flat entry as video/playlist/channel from its extractor key
    /// and URL shape.
    fn classify(&self, url: Option<&str>) -> YtKind {
        let u = url.unwrap_or("");
        let ie = self.ie_key.as_deref().unwrap_or("");
        if u.contains("list=")
            || ie.eq_ignore_ascii_case("youtubeplaylist")
            || self.type_.as_deref() == Some("playlist")
        {
            return YtKind::Playlist;
        }
        if u.contains("/channel/")
            || u.contains("/@")
            || u.contains("/user/")
            || u.contains("/c/")
            || self.type_.as_deref() == Some("channel")
        {
            return YtKind::Channel;
        }
        if ie.eq_ignore_ascii_case("youtubetab") {
            // A tab without a playlist marker is a channel.
            return YtKind::Channel;
        }
        YtKind::Video
    }
}

/// The `(artist, title)` pairs a video's title might stand for, best guess
/// first — to be tried against a music database. "Artist - Song" is the usual
/// form, but "Song - Artist" exists too, and a title naming the channel on its
/// second side is that form. An auto-generated "… - Topic" channel is the artist
/// and its title the plain song name, whatever dashes that has.
fn video_candidates(raw_title: &str, channel: Option<&str>) -> Vec<(String, String)> {
    let (first_side, album, second_side) = split_title(raw_title, channel);
    let chan = channel
        .map(clean_channel_name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |artist: &str, title: &str| {
        let pair = (artist.to_string(), title.to_string());
        if !out.contains(&pair) {
            out.push(pair);
        }
    };
    if let Some(c) = chan.as_deref()
        && channel.is_some_and(|name| name.trim_end().ends_with(" - Topic"))
    {
        push(c, &strip_title_noise(raw_title));
    }
    if let Some(a) = first_side.as_deref() {
        let b = second_side.as_str();
        // Not for a title with no separator, whose first side is the channel.
        let two_sided =
            album.is_none() && !chan.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(a));
        let mentions = |side: &str| {
            chan.as_deref()
                .is_some_and(|c| side.to_lowercase().contains(&c.to_lowercase()))
        };
        if two_sided && mentions(b) && !mentions(a) {
            push(b, a);
        }
        push(a, b);
        if two_sided {
            push(b, a);
        }
        // "Artist | Song | English Subtitles" reads like "Artist - Album - Song".
        if let Some(middle) = album.as_deref() {
            push(a, middle);
        }
        if let Some(c) = chan.as_deref() {
            push(c, b);
            if two_sided {
                push(c, a);
            }
        }
    }
    out
}

/// The tags a download gets: the music database's where it found the song (no
/// platform name as an album), else the best guess. An artist named by the
/// caller stays as it is — the song list it came from finds the new song only
/// under that name, and the database may well spell it differently.
fn resolve_tags(
    caller_artist: Option<&str>,
    guess: (Option<String>, String),
    found: Option<crate::core::online::TrackTags>,
) -> crate::core::online::TrackTags {
    let (guess_artist, guess_title) = guess;
    let named = caller_artist.map(str::to_string);
    match found {
        Some(t) => crate::core::online::TrackTags {
            artist: named.or(t.artist).or(guess_artist),
            album: t
                .album
                .filter(|a| !crate::core::placeholder::is_platform_tag(a)),
            ..t
        },
        None => crate::core::online::TrackTags {
            artist: named.or(guess_artist),
            title: guess_title,
            ..Default::default()
        },
    }
}

/// Result of [`add_to_library`].
pub enum AddOutcome {
    Added,
    Exists(PathBuf),
}

/// Coarse phase of an [`add_to_library_progress`] run, for live UI feedback.
#[derive(Clone, Copy, Debug)]
pub enum AddProgress {
    /// Resolving metadata / cover art before the download starts.
    Preparing,
    /// Downloading the audio; the payload is the percentage (0–100).
    Downloading(u8),
    /// Transcoding + tagging the downloaded file.
    Processing,
}

/// Downloads a video (if no local copy yet), transcodes it into the on-disk
/// music library under `<music>/YouTube/<Artist>/<Album>/<Title>.mp3`, tags it,
/// gives it the enriched cover, indexes it, and removes the temporary download.
/// UI-free, so both the YouTube page and the MCP download job use it.
pub fn add_to_library(
    video_id: &str,
    title_hint: &str,
    artist_hint: Option<&str>,
    music_dir: &str,
    cover: Option<&str>,
    overwrite: bool,
) -> Result<AddOutcome, String> {
    add_to_library_progress(
        video_id,
        title_hint,
        artist_hint,
        music_dir,
        cover,
        overwrite,
        |_| {},
    )
}

/// Like [`add_to_library`], but reports coarse progress (prepare → download %
/// → process) via `on`, so a caller can drive a live progress popup. The
/// download percentage is the only fine-grained signal; metadata/cover fetch
/// and transcoding are reported as single phase changes.
#[allow(clippy::too_many_arguments)]
pub fn add_to_library_progress(
    video_id: &str,
    title_hint: &str,
    artist_hint: Option<&str>,
    music_dir: &str,
    cover: Option<&str>,
    overwrite: bool,
    mut on: impl FnMut(AddProgress),
) -> Result<AddOutcome, String> {
    on(AddProgress::Preparing);
    let meta = video_meta(video_id).ok();
    let raw_title = meta
        .as_ref()
        .map(|m| m.title.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| title_hint.to_string());

    let channel = meta.as_ref().and_then(|m| m.uploader.as_deref());
    // A caller that passes an `artist_hint` took *both* hints from a better
    // source than YouTube (a song list, a station's song recognition), so its
    // pair wins over anything derived from the video. Otherwise there's only a
    // channel name and a title like "Artist - Song (Official Video)".
    let caller_artist = artist_hint.map(str::trim).filter(|s| !s.is_empty());
    let candidates = match caller_artist {
        Some(a) => vec![(
            a.to_string(),
            match title_hint.trim() {
                "" => split_title(&raw_title, channel).2,
                t => t.to_string(),
            },
        )],
        None => video_candidates(&raw_title, channel),
    };
    // The cleaned-up best guess, for a song the music database doesn't know.
    let guess = candidates
        .first()
        .cloned()
        .map(|(a, t)| (Some(a), t))
        .unwrap_or_else(|| (None, split_title(&raw_title, channel).2));
    // Finally let a music database have the say on the actual tags.
    let tags = resolve_tags(
        caller_artist,
        guess,
        crate::core::online::official_track_tags(&candidates),
    );
    let crate::core::online::TrackTags {
        artist,
        title,
        album,
        cover: dz_cover,
        year,
        track_no,
        disc_no,
        genre,
    } = tags;

    let mut dest = PathBuf::from(music_dir);
    dest.push("YouTube");
    if let Some(a) = artist.as_deref().filter(|s| !s.trim().is_empty()) {
        dest.push(sanitize_filename(a));
    }
    if let Some(al) = album.as_deref() {
        dest.push(sanitize_filename(al));
    }
    dest.push(format!("{}.mp3", sanitize_filename(&title)));

    if dest.exists() && !overwrite {
        // Already on disk — make sure the `video_id → path` link exists so the
        // detail dialog hides "Add to library" and playback uses the local file
        // (covers copies downloaded before this link was recorded).
        if let Ok(lib) = crate::core::db::Library::open() {
            let _ = lib.set_yt_download(video_id, &dest.to_string_lossy());
        }
        return Ok(AddOutcome::Exists(dest));
    }

    let source = match find_download(video_id) {
        Some(p) => p,
        None => download_audio_progress(video_id, |pct| on(AddProgress::Downloading(pct)))
            .map_err(|e| e.to_string())?,
    };
    on(AddProgress::Processing);
    transcode_to_mp3_meta(
        &source,
        &dest,
        &title,
        artist.as_deref(),
        album.as_deref(),
        track_no,
        disc_no,
        year,
        genre.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let dest_str = dest.to_string_lossy().into_owned();
    // The database's cover belongs to these tags; the one handed in was looked
    // up from what YouTube said (or is the video's thumbnail).
    if let Some(bytes) = dz_cover.or_else(|| cover.and_then(|c| std::fs::read(c).ok())) {
        crate::core::online::store_track_cover_bytes(&dest_str, &bytes);
    }
    if let Ok(lib) = crate::core::db::Library::open() {
        let track = crate::model::Track {
            id: 0,
            path: dest_str,
            title,
            artist,
            album,
            genre,
            track_no,
            disc_no,
            // The transcoded file is the truth (yt-dlp reports the *video*
            // length, which the mp3 need not match); its metadata is the fallback.
            duration_ms: crate::core::scanner::read_meta(&dest).2.or_else(|| {
                meta.and_then(|m| m.duration)
                    .map(|s| s.saturating_mul(1000))
            }),
            resume_ms: 0,
            year,
        };
        let _ = lib.upsert_track(&track);
        // Link the video id to its on-disk copy so a later `yt:<id>` selection
        // plays the local file instead of re-streaming, and the detail dialog
        // shows it as already in the library.
        let _ = lib.set_yt_download(video_id, &dest.to_string_lossy());
    }
    let _ = std::fs::remove_file(&source);
    Ok(AddOutcome::Added)
}

/// Downloads `video_id` and files it into an **existing album**: saved under
/// `dest_dir` as `NN Title.mp3`, tagged with the album's metadata
/// (title/artist/album/track/disc/year) + cover, then indexed into the library.
/// UI-free (blocking) — call from a worker thread (the caller resolves the video
/// id first, so it can show a separate "searching" phase). Returns the stored
/// path on success.
#[allow(clippy::too_many_arguments)]
pub fn add_video_to_album(
    video_id: &str,
    dest_dir: &Path,
    artist: &str,
    album: &str,
    title: &str,
    track_no: u32,
    disc: Option<u32>,
    year: Option<i32>,
    cover: Option<&str>,
) -> Result<PathBuf, String> {
    let source = match find_download(video_id) {
        Some(p) => p,
        None => download_audio(video_id).map_err(|e| e.to_string())?,
    };

    let mut dest = dest_dir.to_path_buf();
    dest.push(format!("{track_no:02} {}.mp3", sanitize_filename(title)));
    transcode_to_mp3_meta(
        &source,
        &dest,
        title,
        Some(artist),
        Some(album),
        Some(track_no),
        disc,
        year,
        None,
    )
    .map_err(|e| e.to_string())?;

    let dest_str = dest.to_string_lossy().into_owned();
    if let Some(bytes) = cover.and_then(|c| std::fs::read(c).ok()) {
        crate::core::online::store_track_cover_bytes(&dest_str, &bytes);
    }
    if let Ok(lib) = crate::core::db::Library::open() {
        let track = crate::model::Track {
            id: 0,
            path: dest_str,
            title: title.to_string(),
            artist: Some(artist.to_string()),
            album: Some(album.to_string()),
            genre: None,
            track_no: Some(track_no),
            disc_no: disc,
            // Read back from the transcoded file — there is no yt-dlp metadata
            // here, and without it the album list shows no runtime for the row.
            duration_ms: crate::core::scanner::read_meta(&dest).2,
            resume_ms: 0,
            year,
        };
        let _ = lib.upsert_track(&track);
        // Link the video id to its on-disk copy (see `add_to_library`).
        let _ = lib.set_yt_download(video_id, &dest.to_string_lossy());
    }
    let _ = std::fs::remove_file(&source);
    Ok(dest)
}
