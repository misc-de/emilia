//! Device-to-device sync over the LAN (port of the DrivePulse logic).
//!
//! Flow: one device starts an HTTPS server ([`server`]) and shows a
//! QR code ([`qr`]); the other scans it ([`scanner`]), pins the certificate
//! fingerprint ([`crypto`]) and pairs ([`client`]). Afterwards
//! library metadata and audio files are transferred ([`data`], [`protocol`]).

pub mod client;
pub mod crypto;
pub mod data;
pub mod hash;
pub mod protocol;
pub mod qr;
pub mod scanner;
pub mod server;
pub mod share;

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::core::sync::protocol::Capabilities;
use crate::core::sync::share::{ShareDecision, ShareManifest};

/// Preferred TCP port of the sync server (falls back if taken).
pub const PORT: u16 = 8765;
/// Number of fallback ports to try if [`PORT`] is taken.
pub const PORT_ATTEMPTS: u16 = 10;
/// Session expires if the client makes no request for a while.
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
/// Validity period of the QR code (also the wait time for a pairing).
pub const QR_TTL: Duration = Duration::from_secs(120);
/// Accept loop: maximum blocking time, after which the stop flag is checked.
pub const ACCEPT_POLL: Duration = Duration::from_millis(500);
/// Abort after this many failed pairing attempts (brute-force protection).
pub const MAX_FAILED_PAIR: u32 = 5;

/// Events from the server thread or the client worker to the UI.
///
/// Must be `Debug + Send` (transported inside `Cmd`).
#[derive(Debug)]
pub enum SyncEvent {
    /// Server is running; `pair_url` should be shown as a QR code.
    ServerReady {
        pair_url: String,
        host: String,
        port: u16,
    },
    /// Another device paired successfully (with its advertised capabilities).
    PeerPaired {
        peer_name: String,
        peer_caps: Capabilities,
    },
    /// Connection was dropped (by the peer or by timeout).
    PeerDisconnected,
    /// A connection worker ended (`server`: the server thread returned after a
    /// timeout, stop or error; else the peer/client session closed). Stamped by
    /// the UI with the session it started, so a late event from an older
    /// session cannot tear down a newer one.
    SessionEnded { session: u64, server: bool },
    /// An incoming metadata import was applied (server side).
    ImportReceived { stats: ImportStats },
    /// Metadata was sent to the peer.
    /// Not emitted yet (sender-side metadata export/import is unwired); the UI
    /// already handles it.
    #[allow(dead_code)]
    ExportSent,
    /// The peer offered a selective share → show the review screen (receiver).
    ShareOffered { manifest: ShareManifest },
    /// The peer responded to our offer with its decision (sender).
    OfferAccepted {
        // The transfer is driven elsewhere; the UI only reacts to the event.
        #[allow(dead_code)]
        decision: ShareDecision,
    },
    /// The peer declined our offer (rejected everything) — nothing will be
    /// transferred (sender).
    OfferDeclined,
    /// Our selection was resolved to a manifest → show the size confirmation.
    /// Carries the full manifest so the sender side can park/send it on confirm.
    ManifestReady { manifest: ShareManifest },
    /// Progress of a file transfer.
    FileProgress { done: u64, total: u64, name: String },
    /// File transfer finished.
    TransferDone { files: usize },
    /// Error (shown as a toast).
    Error(String),
}

/// Counters of what was created/updated during an import.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportStats {
    pub favorites: usize,
    pub playlists: usize,
    pub podcasts: usize,
    pub categories: usize,
    pub eq: usize,
    pub files: usize,
    /// Saved radio stations imported.
    #[serde(default)]
    pub stations: usize,
    /// Artist photos / album covers + years applied.
    #[serde(default)]
    pub meta: usize,
    /// Timeshift recordings registered (their audio rode along as files).
    #[serde(default)]
    pub recordings: usize,
    /// Voice memos registered (their audio rode along as files).
    #[serde(default)]
    pub memos: usize,
    /// YouTube subscriptions, playlists, videos and live streams applied.
    #[serde(default)]
    pub yt: usize,
}

/// Current Unix timestamp in seconds.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Local IPv4 address via a UDP "connection attempt" (no real traffic).
pub fn local_ip() -> String {
    use std::net::UdpSocket;
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|sock| {
            sock.connect("8.8.8.8:80")?;
            Ok(sock.local_addr()?.ip().to_string())
        })
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// True if `rel` is a non-empty *relative* path whose every component is a plain
/// segment — no `..`, no `.`, no root or drive prefix. This is the robust
/// alternative to a `rel.contains("..")` string check, which both misses sneaky
/// inputs and needlessly rejects legitimate names that merely contain "..".
fn is_safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Reserved `rel_path` prefix marking a voice-memo file. Memos live **outside**
/// the music folder (in [`crate::core::mic::memos_dir`]); a `rel_path` starting
/// with this prefix is transparently resolved against the memo store instead, so
/// the regular file-transfer endpoints need no special casing. The remainder is
/// a plain file name validated like any other relative path.
pub const MEMO_PREFIX: &str = ".emilia-memo/";

/// If `rel` is a memo path (see [`MEMO_PREFIX`]), redirect the base to the memo
/// store (created on demand) and strip the prefix; otherwise pass through.
fn memo_redirect<'a>(dir: &'a str, rel: &'a str) -> (std::borrow::Cow<'a, str>, &'a str) {
    if let Some(name) = rel.strip_prefix(MEMO_PREFIX) {
        let md = crate::core::mic::memos_dir();
        let _ = std::fs::create_dir_all(&md);
        (
            std::borrow::Cow::Owned(md.to_string_lossy().into_owned()),
            name,
        )
    } else {
        (std::borrow::Cow::Borrowed(dir), rel)
    }
}

/// Resolve `rel` to an **existing** file strictly inside `dir`. The path is
/// component-validated (no traversal) and both ends are canonicalized, so a
/// symlink inside `dir` cannot be used to escape it. Returns the canonical
/// absolute path, or `None` if invalid / outside / missing. A memo `rel`
/// resolves against the memo store instead (see [`MEMO_PREFIX`]).
pub fn resolve_existing(dir: &str, rel: &str) -> Option<PathBuf> {
    let (dir, rel) = memo_redirect(dir, rel);
    if dir.is_empty() || !is_safe_rel(rel) {
        return None;
    }
    let base = std::fs::canonicalize(&*dir).ok()?;
    let abs = std::fs::canonicalize(base.join(rel)).ok()?;
    abs.starts_with(&base).then_some(abs)
}

/// Resolve `rel` to a (possibly **new**) file strictly inside `dir`, creating its
/// parent directory. Component-validated (no traversal); the **canonicalized
/// parent** is verified to stay within the base, so a symlinked sub-directory
/// cannot redirect the write outside `dir`. Returns the destination path (which
/// may not exist yet), or `None` if invalid / outside.
pub fn resolve_new(dir: &str, rel: &str) -> Option<PathBuf> {
    let (dir, rel) = memo_redirect(dir, rel);
    if dir.is_empty() || !is_safe_rel(rel) {
        return None;
    }
    let base = std::fs::canonicalize(&*dir).ok()?;
    let dest = base.join(rel);
    let parent = dest.parent()?;
    std::fs::create_dir_all(parent).ok()?;
    std::fs::canonicalize(parent)
        .ok()?
        .starts_with(&base)
        .then_some(dest)
}

/// True if `name` is a single plain file name (one normal path component): no
/// directory part, no traversal, not absolute. Memo names from a peer must be
/// this, so they can only ever address a file directly inside the memo store.
pub(crate) fn is_plain_file_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

/// Removes `path` only if it lies inside one of `bases` (checked on the
/// canonicalized *parent*, since `remove_file` never follows the final symlink).
/// Defense in depth for deleting memo/recording rows: even a DB row pointing
/// somewhere else (e.g. planted by an older sync import) can never delete a
/// file outside the stores the app itself writes to. Returns whether the file
/// was removed.
pub fn remove_file_inside(path: &str, bases: &[PathBuf]) -> bool {
    let p = Path::new(path);
    let (Some(parent), Some(_)) = (p.parent(), p.file_name()) else {
        return false;
    };
    let Ok(parent) = std::fs::canonicalize(parent) else {
        return false;
    };
    let inside = bases
        .iter()
        .filter_map(|b| std::fs::canonicalize(b).ok())
        .any(|b| parent.starts_with(&b));
    if !inside {
        tracing::warn!("refusing to delete {path}: outside the app's stores");
        return false;
    }
    std::fs::remove_file(p).is_ok()
}

/// Display name of this device (hostname, otherwise "Emilia").
pub fn default_device_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "Emilia".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique scratch directory for one test, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "emilia-sync-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn str(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn safe_rel_accepts_plain_segments_only() {
        assert!(is_safe_rel("track.mp3"));
        assert!(is_safe_rel("Album/track.mp3"));
        // A name that merely *contains* dots is not a traversal.
        assert!(is_safe_rel("The B..sides/a..b.mp3"));

        assert!(!is_safe_rel(""));
        assert!(!is_safe_rel(".."));
        assert!(!is_safe_rel("../x.mp3"));
        assert!(!is_safe_rel("Album/../../x.mp3"));
        assert!(!is_safe_rel("/absolute.mp3"));
        assert!(!is_safe_rel("./x.mp3"));

        // `Path::components()` drops an interior `.`, so this normalises to
        // "Album/x.mp3" — the same file inside the base, hence still safe.
        assert!(is_safe_rel("Album/./x.mp3"));
        assert_eq!(
            Path::new("Album/./x.mp3").components().count(),
            Path::new("Album/x.mp3").components().count()
        );
    }

    /// The doc on [`resolve_existing`]/[`resolve_new`] promises that a symlink
    /// *inside* the music folder cannot be used to escape it. Component checks
    /// alone would not catch this — only canonicalising both ends does — so the
    /// guarantee is pinned down here.
    #[test]
    #[cfg(unix)]
    fn symlinked_subdirectory_cannot_redirect_out_of_the_base() {
        let base = Scratch::new("symlink-base");
        let outside = Scratch::new("symlink-outside");
        std::fs::write(outside.path().join("secret.mp3"), b"x").unwrap();

        // A symlink inside the music folder pointing at an unrelated directory.
        std::os::unix::fs::symlink(outside.path(), base.path().join("escape")).unwrap();

        // Reading through it must fail even though the file really exists.
        assert!(
            resolve_existing(&base.str(), "escape/secret.mp3").is_none(),
            "a symlinked subdirectory must not expose files outside the base"
        );
        // Writing through it must fail before anything is created.
        assert!(
            resolve_new(&base.str(), "escape/planted.mp3").is_none(),
            "a symlinked subdirectory must not accept writes outside the base"
        );
        assert!(
            !outside.path().join("planted.mp3").exists(),
            "nothing may be written outside the base"
        );
    }

    /// A symlinked *file* inside the base pointing outside is likewise refused:
    /// `resolve_existing` canonicalises the file itself, not just its parent.
    #[test]
    #[cfg(unix)]
    fn symlinked_file_pointing_outside_is_refused() {
        let base = Scratch::new("symlink-file-base");
        let outside = Scratch::new("symlink-file-outside");
        let secret = outside.path().join("secret.mp3");
        std::fs::write(&secret, b"x").unwrap();
        std::os::unix::fs::symlink(&secret, base.path().join("innocent.mp3")).unwrap();

        assert!(resolve_existing(&base.str(), "innocent.mp3").is_none());
    }

    /// Ordinary files inside the base still resolve — the guards above must not
    /// have made the happy path unreachable.
    #[test]
    fn plain_files_inside_the_base_still_resolve() {
        let base = Scratch::new("happy");
        std::fs::create_dir_all(base.path().join("Album")).unwrap();
        std::fs::write(base.path().join("Album/track.mp3"), b"x").unwrap();

        let found = resolve_existing(&base.str(), "Album/track.mp3").expect("existing file");
        assert!(found.starts_with(base.path().canonicalize().unwrap()));

        let fresh = resolve_new(&base.str(), "Album/new.mp3").expect("new file");
        assert!(fresh.starts_with(base.path().canonicalize().unwrap()));
        assert!(fresh.parent().unwrap().is_dir(), "parent is created");
    }

    /// The memo prefix deliberately redirects writes *out* of the music folder,
    /// so it is the one place where a caller-supplied path changes its base. The
    /// remainder after the prefix must still be a plain relative name.
    #[test]
    fn memo_prefix_redirects_but_still_rejects_traversal() {
        let base = Scratch::new("memo");

        // Traversal smuggled in behind the prefix is rejected, not redirected.
        for rel in [
            &format!("{MEMO_PREFIX}../escape.ogg"),
            &format!("{MEMO_PREFIX}../../etc/passwd"),
            &format!("{MEMO_PREFIX}/absolute.ogg"),
            MEMO_PREFIX, // nothing after the prefix
        ] {
            assert!(
                resolve_new(&base.str(), rel).is_none(),
                "{rel:?} must not resolve"
            );
        }

        // A plain memo name resolves into the memo store, never into the music
        // folder the caller passed.
        let memo = resolve_new(&base.str(), &format!("{MEMO_PREFIX}note.ogg"));
        if let Some(p) = memo {
            assert!(
                !p.starts_with(base.path()),
                "a memo must not land in the music folder"
            );
            assert!(p.ends_with("note.ogg"));
            let _ = std::fs::remove_file(&p);
        }
    }

    /// An empty base is refused outright — otherwise a relative join would
    /// resolve against the process working directory.
    #[test]
    fn empty_base_resolves_nothing() {
        assert!(resolve_existing("", "track.mp3").is_none());
        assert!(resolve_new("", "track.mp3").is_none());
    }

    #[test]
    fn plain_file_name_rejects_dirs_traversal_and_absolute() {
        assert!(is_plain_file_name("memo-1.opus"));
        assert!(is_plain_file_name("a..b.opus"));
        for bad in [
            "",
            "..",
            ".",
            "../x.opus",
            "sub/x.opus",
            "/home/u/.ssh/id_ed25519",
            ".emilia-memo/x.opus",
        ] {
            assert!(!is_plain_file_name(bad), "{bad:?} must be rejected");
        }
    }

    /// Deleting is confined to the given stores: a row path outside them (or
    /// reaching out via `..`) is left alone, one inside is removed.
    #[test]
    fn remove_file_inside_only_deletes_within_bases() {
        let store = Scratch::new("rm-store");
        let outside = Scratch::new("rm-outside");
        let victim = outside.path().join("id_ed25519");
        std::fs::write(&victim, b"key").unwrap();
        let bases = [store.path().to_path_buf()];

        assert!(!remove_file_inside(&victim.to_string_lossy(), &bases));
        let sneaky = store
            .path()
            .join("..")
            .join(outside.path().file_name().unwrap())
            .join("id_ed25519");
        assert!(!remove_file_inside(&sneaky.to_string_lossy(), &bases));
        assert!(victim.exists(), "a file outside the store must survive");

        let own = store.path().join("memo.opus");
        std::fs::write(&own, b"x").unwrap();
        assert!(remove_file_inside(&own.to_string_lossy(), &bases));
        assert!(!own.exists());
    }
}
