//! Minimal, **read-only** WebDAV client (Nextcloud) via the blocking
//! `ureq`. Can list directories (PROPFIND), read the first kilobytes of a
//! file (range GET) and download files (GET).
//!
//! Deliberately kept lean and called exclusively from background workers via
//! [`crate::core::remote::Backend`], which owns everything shared with the
//! other remote kinds (tag parsing, indexing, the synthetic `nc:` paths, the
//! cache layout). The audio files in the cloud are never modified.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine;
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::core::goa::{GoaLink, GoaLogin};
use crate::core::net;
use crate::core::remote::{RangeBody, clamp_range};
use crate::core::scanner;
use crate::core::xml;
use crate::model::Source;

/// Characters to encode in a single path segment (excluding the `/` separator).
const PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'\\');

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop>
<d:resourcetype/><d:displayname/><d:getcontentlength/><d:getcontenttype/>
</d:prop></d:propfind>"#;

/// Asks the DAV root whose files the login opens (see [`user_id`]).
const PRINCIPAL_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#;

/// Credentials + music root of a Nextcloud/WebDAV source.
#[derive(Debug, Clone)]
pub struct Creds {
    /// Base URL without trailing slash, e.g. `https://cloud.example.com`
    /// (may contain a subpath, e.g. `https://host/nextcloud`).
    pub base_url: String,
    /// Login name, as typed at the Nextcloud login (may be an e-mail address).
    /// Empty for a source coupled to GNOME Online Accounts (`goa`), whose
    /// login is fetched from GOA when a request is made.
    pub user: String,
    pub pass: String,
    /// The Nextcloud user id that names the files path
    /// (`/remote.php/dav/files/<uid>/`), which differs from the login name for
    /// an e-mail or LDAP login. Resolved on the first request ([`user_id`]);
    /// `None` = not resolved yet (the login name stands in).
    pub uid: Option<String>,
    /// Subpath to the music (normalized: leading slash, no trailing slash;
    /// empty = cloud root), e.g. `/Music`.
    pub music_path: String,
    /// Set when the login comes from a GNOME Online Accounts account instead
    /// of being stored with the source.
    pub goa: Option<GoaLink>,
}

impl Creds {
    /// From a `webdav` source. `None` if required fields are missing. A source
    /// coupled to GNOME Online Accounts resolves without any D-Bus call here;
    /// its login is fetched when the first request is made (on a worker).
    pub fn from_source(s: &Source) -> Option<Self> {
        let base_url = ensure_scheme(s.base_url.as_deref()?);
        let music_path = normalize_path(s.music_path.as_deref().unwrap_or(""));
        if let Some(account) = crate::core::goa::source_account(s) {
            return Some(Self::coupled(base_url, GoaLink::new(account), music_path));
        }
        let pass = crate::core::secrets::resolve_source_password(s.id, s.password.as_deref()?)?;
        let user = crate::core::secrets::resolve_source_username(s.id, s.username.as_deref()?)?;
        Some(Self {
            base_url,
            user,
            pass,
            music_path,
            uid: None,
            goa: None,
        })
    }

    /// Credentials whose login comes from the GNOME Online Accounts account of
    /// `link`.
    pub fn coupled(base_url: String, link: GoaLink, music_path: String) -> Self {
        Self {
            base_url: ensure_scheme(&base_url),
            user: String::new(),
            pass: String::new(),
            music_path: normalize_path(&music_path),
            uid: None,
            goa: Some(link),
        }
    }

    /// These credentials signed in with `login` (for one request).
    fn signed_in(&self, login: &GoaLogin) -> Self {
        Self {
            user: login.user.clone(),
            pass: login.password.clone(),
            uid: None,
            goa: None,
            ..self.clone()
        }
    }
}

/// Comparable form of a server URL (scheme added, no trailing slash, lower
/// case), to tell whether two sources live on the same server.
pub fn server_key(base_url: &str) -> String {
    ensure_scheme(base_url).to_ascii_lowercase()
}

/// Ensures the base URL carries a scheme. Users routinely enter just a host
/// (`cloud.example.com`); without a scheme `ureq` rejects the request URL, so
/// the whole PROPFIND/listing silently fails. Default to HTTPS (Nextcloud is
/// always TLS); an explicit `http://`/`https://` is kept as-is.
fn ensure_scheme(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.contains("://") {
        b.to_string()
    } else {
        format!("https://{b}")
    }
}

/// An entry from a WebDAV directory (folder or audio file).
#[derive(Debug, Clone)]
pub struct DavEntry {
    /// Path **relative to the music root** (leading slash), e.g. `/Alben/X`.
    pub rel_path: String,
    /// Display name (last path segment or `displayname`).
    pub name: String,
    pub is_dir: bool,
}

// ---------------------------------------------------------------------------
// URL/path helpers
// ---------------------------------------------------------------------------

fn normalize_path(p: &str) -> String {
    let p = p.trim();
    if p.is_empty() || p == "/" {
        return String::new();
    }
    let p = p.trim_end_matches('/');
    if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{p}")
    }
}

fn scheme_rest(base: &str) -> (&str, &str) {
    base.split_once("://").unwrap_or(("https", base))
}

/// Splits `authority[/path]` into (authority, path) – path including leading
/// slash, or empty.
fn authority_and_path(rest: &str) -> (&str, &str) {
    match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    }
}

/// Encodes a path segment by segment (the `/` separators are preserved).
fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|seg| utf8_percent_encode(seg, PATH_SEGMENT).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// DAV path suffix (encoded) starting from the authority: `/remote.php/dav/files/USER/...`.
fn dav_suffix(c: &Creds, rel: &str) -> String {
    let enc_user = utf8_percent_encode(files_user(c), PATH_SEGMENT).to_string();
    let full = format!("{}{}", c.music_path, rel);
    format!("/remote.php/dav/files/{}{}", enc_user, encode_path(&full))
}

/// Full DAV URL (for `ureq`; authentication goes through a header).
fn url_for(c: &Creds, rel: &str) -> String {
    format!("{}{}", c.base_url, dav_suffix(c, rel))
}

// No playable URI with embedded credentials here: GStreamer streams WebDAV
// files through the local media proxy (`media_proxy::stream_uri` →
// [`open_range`]), so the password never appears in a URI that could end up in
// error details or logs.

/// Expected (decoded) path of the PROPFIND request – prefix of the child hrefs.
fn req_path_decoded(c: &Creds, rel: &str) -> String {
    let (_, rest) = scheme_rest(&c.base_url);
    let (_authority, base_path) = authority_and_path(rest);
    format!(
        "{}/remote.php/dav/files/{}{}{}",
        base_path.trim_end_matches('/'),
        files_user(c),
        c.music_path,
        rel
    )
}

/// The user segment of the files path: the resolved user id, else the login.
fn files_user(c: &Creds) -> &str {
    c.uid.as_deref().unwrap_or(&c.user)
}

/// Extracts the (decoded) path part from an href (path or full URL).
fn href_to_path(href: &str) -> String {
    let path = if href.starts_with("http") {
        href.split_once("://")
            .and_then(|(_, r)| r.find('/').map(|i| &r[i..]))
            .unwrap_or(href)
    } else {
        href
    };
    percent_decode_str(path).decode_utf8_lossy().to_string()
}

fn auth_header(c: &Creds) -> String {
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", c.user, c.pass));
    format!("Basic {token}")
}

fn agent() -> ureq::Agent {
    crate::core::tls::http_agent()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(30))
        .build()
}

/// What went wrong with a WebDAV request, so the UI can name it: a rejected
/// login, an untrusted certificate or an unreachable server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavFailure {
    /// `401`: the server rejected the login.
    Unauthorized,
    /// The TLS handshake failed on the server's certificate.
    Certificate,
    /// No connection (DNS, refused, timeout, reset …).
    Unreachable,
    /// Any other HTTP status.
    Status(u16),
    /// Anything else (e.g. an invalid URL).
    Other,
}

/// A failed WebDAV request. Displays as `<label> failed: <reason>`; the typed
/// [`DavFailure`] travels along inside the `anyhow::Error` (see [`failure`]).
#[derive(Debug)]
pub struct DavError {
    label: String,
    message: String,
    kind: DavFailure,
}

impl DavError {
    fn new(label: &str, err: &ureq::Error) -> Self {
        let kind = match err {
            ureq::Error::Status(401, _) => DavFailure::Unauthorized,
            ureq::Error::Status(code, _) => DavFailure::Status(*code),
            ureq::Error::Transport(t) => match t.kind() {
                ureq::ErrorKind::InvalidUrl | ureq::ErrorKind::UnknownScheme => DavFailure::Other,
                _ if is_certificate_error(err) => DavFailure::Certificate,
                _ => DavFailure::Unreachable,
            },
        };
        Self {
            label: label.to_string(),
            message: err.to_string(),
            kind,
        }
    }
}

impl std::fmt::Display for DavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: {}", self.label, self.message)
    }
}

impl std::error::Error for DavError {}

#[cfg(test)]
impl DavError {
    /// A failure of the given kind, for tests of the callers.
    pub(crate) fn of_kind(kind: DavFailure) -> Self {
        Self {
            label: "PROPFIND".into(),
            message: "test".into(),
            kind,
        }
    }
}

/// The kind of a failed WebDAV request, if `err` is one.
pub fn failure(err: &anyhow::Error) -> Option<DavFailure> {
    err.downcast_ref::<DavError>().map(|e| e.kind)
}

/// Whether a transport error was caused by the server's certificate: rustls'
/// typed error somewhere in the source chain (also wrapped in an `io::Error`),
/// or — as ureq may flatten it into text — the word in its message.
fn is_certificate_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(err);
    while let Some(e) = next {
        if let Some(tls) = e.downcast_ref::<rustls::Error>() {
            return matches!(
                tls,
                rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented
            );
        }
        if let Some(inner) = e
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
            && is_certificate_error(inner)
        {
            return true;
        }
        if e.to_string().to_ascii_lowercase().contains("certificate") {
            return true;
        }
        next = e.source();
    }
    false
}

/// Runs `op` with the login it needs: the stored one, or — for a source coupled
/// to GNOME Online Accounts — the account's current one, fetched on first use.
/// When the server rejects a coupled login, it is fetched once more (it may
/// just have been renewed in Settings) and the request is tried again.
///
/// Before the first request of a login its Nextcloud user id is resolved
/// ([`with_user_id`]), so the files path is right for an e-mail login too.
fn with_login<T>(c: &Creds, op: impl FnMut(&Creds) -> Result<T>) -> Result<T> {
    with_login_retries(c, net::RETRY_MAX, op)
}

/// [`with_login`] whose user id lookup retries at most `retries` times.
fn with_login_retries<T>(
    c: &Creds,
    retries: usize,
    mut op: impl FnMut(&Creds) -> Result<T>,
) -> Result<T> {
    let mut run = |c: &Creds| op(&with_user_id(c, retries)?);
    let Some(link) = &c.goa else {
        return run(c);
    };
    let login = link.login()?;
    match run(&c.signed_in(&login)) {
        Err(e) if failure(&e) == Some(DavFailure::Unauthorized) => {
            match link.refresh_after_rejection(&login)? {
                Some(fresh) => run(&c.signed_in(&fresh)),
                None => Err(e),
            }
        }
        other => other,
    }
}

/// Nextcloud user ids by server and login name, once resolved: the id does not
/// change, so it is asked once per run of Emilia (in memory only).
type UserIds = Option<HashMap<(String, String), String>>;
static USER_IDS: Mutex<UserIds> = Mutex::new(None);

fn user_ids() -> MutexGuard<'static, UserIds> {
    USER_IDS.lock().unwrap_or_else(|p| p.into_inner())
}

fn user_id_key(c: &Creds) -> (String, String) {
    (server_key(&c.base_url), c.user.clone())
}

fn cached_user_id(c: &Creds) -> Option<String> {
    user_ids().as_ref()?.get(&user_id_key(c)).cloned()
}

fn remember_user_id(c: &Creds, uid: &str) {
    user_ids()
        .get_or_insert_with(HashMap::new)
        .insert(user_id_key(c), uid.to_string());
}

/// `c` with its Nextcloud user id: from the cache, else asked from the server
/// (`current-user-principal` of the DAV root). A rejected login, an untrusted
/// certificate or an unreachable server fail here as they would on the request
/// itself. Where the server names no principal the login name is used — for
/// good when the answer is definite, for this request only when it was not
/// (e.g. a server error).
fn with_user_id(c: &Creds, retries: usize) -> Result<Creds> {
    if c.uid.is_some() {
        return Ok(c.clone());
    }
    let uid = match cached_user_id(c) {
        Some(uid) => uid,
        None => match principal_user(c, retries) {
            Ok(found) => {
                let uid = found.unwrap_or_else(|| c.user.clone());
                remember_user_id(c, &uid);
                uid
            }
            Err(e) => match failure(&e) {
                Some(
                    DavFailure::Unauthorized | DavFailure::Certificate | DavFailure::Unreachable,
                ) => return Err(e),
                Some(DavFailure::Status(code)) if (400..500).contains(&code) && code != 429 => {
                    remember_user_id(c, &c.user);
                    c.user.clone()
                }
                _ => {
                    tracing::debug!("Nextcloud user id lookup failed, using the login name: {e}");
                    c.user.clone()
                }
            },
        },
    };
    Ok(Creds {
        uid: Some(uid),
        ..c.clone()
    })
}

/// The user id the server names as the login's principal, `None` when the
/// answer holds none.
fn principal_user(c: &Creds, retries: usize) -> Result<Option<String>> {
    let url = format!("{}/remote.php/dav/", c.base_url);
    let auth = auth_header(c);
    let agent = agent();
    let body = with_retries("PROPFIND", retries, || {
        agent
            .request("PROPFIND", &url)
            .set("Depth", "0")
            .set("Authorization", &auth)
            .set("Content-Type", "application/xml")
            .send_string(PRINCIPAL_BODY)
            .map_err(Box::new)
    })?
    .into_string()
    .map_err(|e| anyhow!("Response not readable: {e}"))?;
    Ok(principal_href(&body).and_then(|href| user_of_principal(&href)))
}

/// The `href` inside `current-user-principal` of a PROPFIND answer.
fn principal_href(body: &str) -> Option<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(body);
    let (mut inside, mut in_href) = (false, false);
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()).as_str() {
                "current-user-principal" => inside = true,
                "href" if inside => {
                    in_href = true;
                    text.clear();
                }
                _ => {}
            },
            Ok(ev @ (Event::Text(_) | Event::GeneralRef(_))) if in_href => {
                xml::push_text(&mut text, &ev);
            }
            Ok(Event::End(e)) => match local_name(e.name().as_ref()).as_str() {
                "href" if in_href => {
                    let href = text.trim();
                    return (!href.is_empty()).then(|| href.to_string());
                }
                "current-user-principal" => inside = false,
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

/// The user id of a principal href (`…/remote.php/dav/principals/users/<uid>/`,
/// path or full URL), decoded.
fn user_of_principal(href: &str) -> Option<String> {
    let path = href_to_path(href);
    let (_, rest) = path.split_once("/principals/users/")?;
    let uid = rest.split('/').next()?;
    (!uid.is_empty()).then(|| uid.to_string())
}

/// The Nextcloud user id of the login of `c` (see [`Creds::uid`]): asks the
/// server once (and GNOME Online Accounts for a coupled source). Blocks.
pub fn user_id(c: &Creds) -> Result<String> {
    with_login(c, |c| Ok(files_user(c).to_string()))
}

/// Retries a request-producing closure against **transient** `ureq` failures
/// (5xx/429/transport) with the shared backoff policy, so the per-verb call
/// sites (PROPFIND, range GET) carry no duplicated retry bookkeeping. The WebDAV
/// verbs have no typed `ureq` helper, so [`net::get_with_retry`] can't be used
/// directly; this is its non-GET sibling. `label` names the operation for the
/// error message. An untrusted certificate is final, like a client error: it
/// does not change on a retry.
fn with_retry(
    label: &str,
    send: impl FnMut() -> std::result::Result<ureq::Response, Box<ureq::Error>>,
) -> Result<ureq::Response> {
    with_retries(label, net::RETRY_MAX, send)
}

/// [`with_retry`] with at most `retries` retries (`0`: one attempt, for an
/// interactive listing that offers its own Retry button).
fn with_retries(
    label: &str,
    retries: usize,
    // The `Err` is boxed so the large `ureq::Error` (≈272 B) stays small across
    // the closure boundary (clippy `result_large_err`); call sites add
    // `.map_err(Box::new)`.
    mut send: impl FnMut() -> std::result::Result<ureq::Response, Box<ureq::Error>>,
) -> Result<ureq::Response> {
    let mut backoff = net::RETRY_BASE_BACKOFF;
    let mut attempt = 0usize;
    loop {
        match send() {
            Ok(resp) => return Ok(resp),
            Err(e) => {
                attempt += 1;
                if !net::is_transient(&e) || attempt > retries || is_certificate_error(&*e) {
                    return Err(DavError::new(label, &e).into());
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(net::RETRY_MAX_BACKOFF);
            }
        }
    }
}

/// Issues a `PROPFIND` with transient-failure retry and returns the response
/// body.
fn propfind(c: &Creds, rel: &str, depth: &str) -> Result<String> {
    propfind_with(c, rel, depth, net::RETRY_MAX)
}

/// [`propfind`] with at most `retries` retries.
fn propfind_with(c: &Creds, rel: &str, depth: &str, retries: usize) -> Result<String> {
    let url = url_for(c, rel);
    let auth = auth_header(c);
    let agent = agent();
    with_retries("PROPFIND", retries, || {
        agent
            .request("PROPFIND", &url)
            .set("Depth", depth)
            .set("Authorization", &auth)
            .set("Content-Type", "application/xml")
            .send_string(PROPFIND_BODY)
            .map_err(Box::new)
    })?
    .into_string()
    .map_err(|e| anyhow!("Response not readable: {e}"))
}

/// Whether an `UnexpectedEof` while reading a range body may be ignored: it may,
/// when the server already delivered every advertised byte. Some servers (e.g.
/// Nextcloud on php-legacy) finish a range response and then close the TCP
/// connection without the TLS `close_notify` alert; rustls reports that as
/// `UnexpectedEof`. For a prefix read (tags sit at the file start) a missing
/// alert on an otherwise complete body is cosmetic, so the data is kept. A short
/// read is a real truncation and stays an error.
fn eof_is_benign(err: &std::io::Error, got: usize, advertised: Option<u64>, max: u64) -> bool {
    err.kind() == std::io::ErrorKind::UnexpectedEof
        && advertised.is_some_and(|n| got as u64 >= n.min(max))
}

/// Range-GETs the first `len` bytes of a remote file with transient-failure
/// retry. `Ok(buf)` on success (the buffer may be shorter than `len` for small
/// files); `Err` only on a **final** transport/HTTP failure — so a caller can
/// tell a genuine network problem apart from a file that merely has no
/// readable tags.
pub fn fetch_prefix(c: &Creds, rel: &str, len: u64) -> Result<Vec<u8>> {
    with_login(c, |c| fetch_prefix_as(c, rel, len))
}

fn fetch_prefix_as(c: &Creds, rel: &str, len: u64) -> Result<Vec<u8>> {
    let url = url_for(c, rel);
    let auth = auth_header(c);
    let agent = agent();
    let range = format!("bytes=0-{}", len.saturating_sub(1));
    let resp = with_retry("range GET", || {
        agent
            .get(&url)
            .set("Authorization", &auth)
            .set("Range", &range)
            .call()
            .map_err(Box::new)
    })?;
    // The length the server says this (range) body has, so a stream that ends
    // early can be told apart from a genuine truncation below.
    let advertised = resp
        .header("Content-Length")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let mut buf = Vec::new();
    if let Err(e) = resp.into_reader().take(len).read_to_end(&mut buf) {
        // Tolerate a missing TLS `close_notify` once every advertised byte has
        // arrived: the track stays indexable instead of being dropped over a
        // cosmetic shutdown quirk. A short read is still a real failure, so the
        // track is skipped and retried on the next pass rather than stored
        // tag-less.
        if !eof_is_benign(&e, buf.len(), advertised, len) {
            return Err(e.into());
        }
    }
    Ok(buf)
}

/// Opens a byte range of a remote file for streaming (used by the generic
/// downloader; Nextcloud playback itself streams straight from the DAV URL).
pub fn open_range(c: &Creds, rel: &str, start: u64, end: Option<u64>) -> Result<RangeBody> {
    with_login(c, |c| open_range_as(c, rel, start, end))
}

fn open_range_as(c: &Creds, rel: &str, start: u64, end: Option<u64>) -> Result<RangeBody> {
    let url = url_for(c, rel);
    let auth = auth_header(c);
    let agent = agent();
    let range = match end {
        Some(e) => format!("bytes={start}-{e}"),
        None => format!("bytes={start}-"),
    };
    let resp = with_retry("range GET", || {
        agent
            .get(&url)
            .set("Authorization", &auth)
            .set("Range", &range)
            .call()
            .map_err(Box::new)
    })?;
    let content_length = resp
        .header("Content-Length")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let total = if resp.status() == 206 {
        resp.header("Content-Range")
            .and_then(|cr| cr.rsplit('/').next())
            .and_then(|t| t.trim().parse::<u64>().ok())
    } else {
        content_length
    }
    .ok_or_else(|| anyhow!("unknown file size"))?;
    let (start, end) = if resp.status() == 206 {
        clamp_range(total, start, end).ok_or_else(|| anyhow!("range not satisfiable"))?
    } else {
        (0, total.saturating_sub(1))
    };
    let len = end - start + 1;
    Ok(RangeBody {
        total,
        start,
        end,
        body: Box::new(resp.into_reader().take(len)),
    })
}

// ---------------------------------------------------------------------------
// PROPFIND – list directory
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RawEntry {
    href: String,
    display_name: Option<String>,
    is_dir: bool,
}

/// Which text value is currently being read (between start and end tag).
#[derive(Clone, Copy)]
enum Field {
    Href,
    Display,
}

/// Parses a WebDAV `multistatus` response into raw entries.
fn parse_propfind(xml: &str) -> Vec<RawEntry> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    let mut cur: Option<RawEntry> = None;
    let mut field: Option<Field> = None;
    // A value arrives in pieces (`a &amp; b` is three events), so collect it
    // until the element closes. See `core::xml::push_text`.
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "response" => cur = Some(RawEntry::default()),
                    "href" => field = Some(Field::Href),
                    "displayname" => field = Some(Field::Display),
                    "collection" => {
                        if let Some(c) = cur.as_mut() {
                            c.is_dir = true;
                        }
                    }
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
                let name = local_name(e.name().as_ref());
                if let (Some(c), Some(f)) = (cur.as_mut(), field) {
                    let val = text.trim().to_string();
                    if !val.is_empty() {
                        match f {
                            Field::Href => c.href = val,
                            Field::Display => c.display_name = Some(val),
                        }
                    }
                }
                if name == "response"
                    && let Some(c) = cur.take()
                {
                    out.push(c);
                }
                field = None;
                text.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

/// Local element name without namespace prefix (`d:href` → `href`).
fn local_name(qname: &str) -> String {
    match qname.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => qname.to_string(),
    }
}

/// The children of `rel` in a `Depth: 1` PROPFIND reply, each with the name of
/// its path segment (decoded); the entry of `rel` itself is dropped.
fn children(c: &Creds, rel: &str, body: &str) -> Vec<(RawEntry, String)> {
    let prefix = req_path_decoded(c, rel);
    let prefix = prefix.trim_end_matches('/');
    let mut out = Vec::new();
    for raw in parse_propfind(body) {
        let hp = href_to_path(&raw.href);
        let hp = hp.trim_end_matches('/');
        if hp == prefix {
            continue; // self-entry
        }
        let Some(rem) = hp.strip_prefix(prefix) else {
            continue;
        };
        let child = rem.trim_start_matches('/');
        if child.is_empty() {
            continue;
        }
        // With Depth:1 only one level – take the first component to be safe.
        let child_name = child.split('/').next().unwrap_or(child).to_string();
        out.push((raw, child_name));
    }
    out
}

/// Lists a directory (Depth: 1) relative to the music root. Returns only
/// folders and audio files; the self-entry is filtered out.
pub fn list(c: &Creds, rel: &str) -> Result<Vec<DavEntry>> {
    with_login(c, |c| {
        let body = propfind(c, rel, "1")?;
        Ok(entries_from_propfind(c, rel, &body))
    })
}

fn entries_from_propfind(c: &Creds, rel: &str, body: &str) -> Vec<DavEntry> {
    let mut out = Vec::new();
    for (raw, child_name) in children(c, rel, body) {
        let name = raw
            .display_name
            .clone()
            .unwrap_or_else(|| child_name.clone());
        if !raw.is_dir && !scanner::is_audio(Path::new(&name)) {
            continue; // hide non-audio files
        }
        out.push(DavEntry {
            rel_path: format!("{rel}/{child_name}"),
            name,
            is_dir: raw.is_dir,
        });
    }
    out
}

/// A folder on the server, as the folder chooser lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavFolder {
    /// Path from the user's root (leading slash, no trailing one), e.g.
    /// `/Music/Rock`. This is what a source stores as its music path.
    pub path: String,
    /// The folder's name (its last path segment, decoded).
    pub name: String,
}

/// Lists the subfolders of `path` (from the user's root, the music root of `c`
/// is ignored; `""` = root) with one `PROPFIND Depth: 1` on the collection:
/// folders only, no dot-folders, sorted case-insensitively. Interactive, so a
/// failure is reported at once instead of after the backoff retries.
pub fn list_folders(c: &Creds, path: &str) -> Result<Vec<DavFolder>> {
    let root = Creds {
        music_path: String::new(),
        ..c.clone()
    };
    let path = normalize_path(path);
    with_login_retries(&root, 0, |c| {
        let body = propfind_with(c, &format!("{path}/"), "1", 0)?;
        Ok(folders_from_propfind(c, &path, &body))
    })
}

fn folders_from_propfind(c: &Creds, path: &str, body: &str) -> Vec<DavFolder> {
    let mut out: Vec<DavFolder> = children(c, path, body)
        .into_iter()
        .filter(|(raw, name)| raw.is_dir && !name.starts_with('.'))
        .map(|(_, name)| DavFolder {
            path: format!("{path}/{name}"),
            name,
        })
        .collect();
    out.sort_by_cached_key(|f| (f.name.to_lowercase(), f.name.clone()));
    out
}

/// Connection test: PROPFIND (Depth 0) on the music root. `Ok` = reachable
/// and authenticated.
pub fn test_connection(c: &Creds) -> Result<()> {
    with_login(c, |c| propfind(c, "", "0").map(drop))
}

// ---------------------------------------------------------------------------
// Synthetic paths & download
// ---------------------------------------------------------------------------

/// Synthetic path of a remote track: `nc:<source_id>:<rel>`. This way
/// remote tracks (of every kind — the `nc:` prefix is historic) live in the
/// same `track` table as local ones and behave 1:1.
pub fn nc_path(source_id: i64, rel: &str) -> String {
    format!("nc:{source_id}:{rel}")
}

/// Splits a synthetic path `nc:<id>:<rel>` into (source id, rel).
pub fn parse_nc_path(path: &str) -> Option<(i64, String)> {
    let rest = path.strip_prefix("nc:")?;
    let (id, rel) = rest.split_once(':')?;
    Some((id.parse().ok()?, rel.to_string()))
}

/// Downloads a file completely to `dest` (atomically via a `.part` file). The
/// transfer is capped at [`crate::core::net::MAX_DOWNLOAD_BYTES`] so a broken or
/// hostile server cannot fill the disk.
pub fn download(c: &Creds, rel: &str, dest: &Path) -> Result<()> {
    with_login(c, |c| download_as(c, rel, dest))
}

fn download_as(c: &Creds, rel: &str, dest: &Path) -> Result<()> {
    use crate::core::net;
    let url = url_for(c, rel);
    let resp = agent()
        .get(&url)
        .set("Authorization", &auth_header(c))
        .call()
        .map_err(|e| DavError::new("Download", &e))?;
    let expected = net::check_content_length(&resp, net::MAX_DOWNLOAD_BYTES)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = net::part_path(dest);
    let mut file = std::fs::File::create(&tmp)?;
    let copied = net::copy_capped(resp.into_reader(), &mut file, net::MAX_DOWNLOAD_BYTES);
    file.sync_all().ok();
    drop(file);
    // A dropped connection ends the copy without an error, so verify the size
    // before committing: a truncated file must not land in the cache, where it
    // would be served as the real thing until the cache is cleared.
    let complete = copied.and_then(|n| net::check_complete(n, expected));
    if let Err(e) = complete {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

/// Local cache path of a remote file:
/// `$XDG_DATA_HOME/emilia/cache/<source-id>/<rel-path>`.
pub fn cache_path(source_id: i64, rel: &str) -> PathBuf {
    let mut dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    dir.push("emilia");
    dir.push("cache");
    dir.push(source_id.to_string());
    // `rel` comes from the server's PROPFIND href: drop `.`/`..` segments so a
    // hostile href can never traverse out of this source's cache directory.
    for seg in rel
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
    {
        dir.push(seg);
    }
    dir
}

// ---------------------------------------------------------------------------
// Nextcloud login QR
// ---------------------------------------------------------------------------

/// Parses a Nextcloud login QR `nc://login/server:URL&user:USER&password:PW`
/// → `(server, user, password)`.
pub fn parse_nc_login(qr: &str) -> Option<(String, String, String)> {
    let rest = qr.trim().strip_prefix("nc://login/")?;
    let (mut server, mut user, mut password) = (None, None, None);
    for part in rest.split('&') {
        if let Some(v) = part.strip_prefix("server:") {
            server = Some(v.trim_end_matches('/').to_string());
        } else if let Some(v) = part.strip_prefix("user:") {
            user = Some(v.to_string());
        } else if let Some(v) = part.strip_prefix("password:") {
            password = Some(v.to_string());
        }
    }
    Some((server?, user?, password?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Creds {
        Creds {
            base_url: "https://cloud.example.com".into(),
            user: "alice".into(),
            pass: "se cret".into(),
            music_path: "/My Music".into(),
            uid: Some("alice".into()),
            goa: None,
        }
    }

    #[test]
    fn builds_dav_url_without_credentials() {
        let c = creds();
        let url = url_for(&c, "/Alben/X");
        assert_eq!(
            url,
            "https://cloud.example.com/remote.php/dav/files/alice/My%20Music/Alben/X"
        );
        // Credentials only ever travel in the Authorization header.
        assert!(!url.contains("se%20cret") && !url.contains('@'));
    }

    #[test]
    fn strips_self_and_keeps_children() {
        let c = creds();
        let xml = r#"<?xml version="1.0"?>
        <d:multistatus xmlns:d="DAV:">
          <d:response><d:href>/remote.php/dav/files/alice/My%20Music/</d:href>
            <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
          </d:response>
          <d:response><d:href>/remote.php/dav/files/alice/My%20Music/Alben/</d:href>
            <d:propstat><d:prop><d:displayname>Alben</d:displayname>
            <d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
          </d:response>
          <d:response><d:href>/remote.php/dav/files/alice/My%20Music/song.mp3</d:href>
            <d:propstat><d:prop><d:displayname>song.mp3</d:displayname>
            <d:getcontentlength>123</d:getcontentlength>
            <d:resourcetype/></d:prop></d:propstat>
          </d:response>
        </d:multistatus>"#;
        // parse + filtering as in `list`, but without network:
        let prefix = req_path_decoded(&c, "");
        let prefix = prefix.trim_end_matches('/');
        let names: Vec<(String, bool)> = parse_propfind(xml)
            .into_iter()
            .filter_map(|raw| {
                let hp = href_to_path(&raw.href);
                let hp = hp.trim_end_matches('/').to_string();
                if hp == prefix {
                    return None;
                }
                let rem = hp.strip_prefix(prefix)?.trim_start_matches('/').to_string();
                if rem.is_empty() {
                    return None;
                }
                Some((rem, raw.is_dir))
            })
            .collect();
        assert_eq!(
            names,
            vec![("Alben".to_string(), true), ("song.mp3".to_string(), false)]
        );
    }

    #[test]
    fn entities_survive_in_hrefs_and_display_names() {
        // A name containing "&" reaches us as `&amp;`, which quick-xml reports
        // as its own event between two text events – the value must not be cut
        // off at the entity.
        let xml = r#"<?xml version="1.0"?>
        <d:multistatus xmlns:d="DAV:">
          <d:response><d:href>/dav/Rock%20&amp;%20Roll/Best%20of%20A%20&amp;%20B.mp3</d:href>
            <d:propstat><d:prop><d:displayname>Best of A &amp; B.mp3</d:displayname>
            <d:resourcetype/></d:prop></d:propstat>
          </d:response>
        </d:multistatus>"#;
        let raw = parse_propfind(xml);
        assert_eq!(raw.len(), 1);
        assert_eq!(
            raw[0].href,
            "/dav/Rock%20&%20Roll/Best%20of%20A%20&%20B.mp3"
        );
        assert_eq!(raw[0].display_name.as_deref(), Some("Best of A & B.mp3"));
        assert!(!raw[0].is_dir);
    }

    #[test]
    fn unexpected_eof_is_benign_only_on_a_complete_body() {
        use std::io::{Error, ErrorKind};
        let eof = || Error::from(ErrorKind::UnexpectedEof);

        // Full advertised body arrived → missing close_notify is cosmetic, keep it.
        assert!(eof_is_benign(&eof(), 524_288, Some(524_288), 600_000));
        // Read past the advertised length (cap higher) still counts as complete.
        assert!(eof_is_benign(&eof(), 524_290, Some(524_288), 600_000));
        // Server advertised more than our read cap: reaching the cap is enough.
        assert!(eof_is_benign(&eof(), 600_000, Some(900_000), 600_000));

        // A short read is a real truncation, not cosmetic.
        assert!(!eof_is_benign(&eof(), 100, Some(524_288), 600_000));
        // No Content-Length → can't prove completeness, stay conservative.
        assert!(!eof_is_benign(&eof(), 524_288, None, 600_000));
        // A different I/O error is never silently swallowed.
        let reset = Error::from(ErrorKind::ConnectionReset);
        assert!(!eof_is_benign(&reset, 524_288, Some(524_288), 600_000));
    }

    // --- Folder listing, GOA logins and failures over a local server -------

    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::core::goa::{GoaError, GoaLink, GoaLogin};

    fn collection(href: &str) -> String {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
             <d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>"
        )
    }

    fn file(href: &str) -> String {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
             <d:resourcetype/></d:prop></d:propstat></d:response>"
        )
    }

    fn multistatus(responses: &[String]) -> String {
        format!(
            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{}</d:multistatus>"#,
            responses.concat()
        )
    }

    /// The root of alice's files as a server answers a `Depth: 1` PROPFIND.
    fn root_listing(prefix: &str) -> String {
        let at = |rest: &str| format!("{prefix}/remote.php/dav/files/alice/{rest}");
        multistatus(&[
            collection(&at("")),
            collection(&at("rock%20%26%20roll/")),
            collection(&at("Music/")),
            collection(&at(".hidden/")),
            file(&at("song.mp3")),
            collection(&format!("http://192.0.2.1{}", at("%C3%9Cbersicht/"))),
            collection(&at("audiobooks")),
        ])
    }

    #[test]
    fn folders_are_sorted_collections_without_dot_folders() {
        // `list_folders` lists from the user's root, not the music root.
        let c = Creds {
            music_path: String::new(),
            ..creds()
        };
        let folders = folders_from_propfind(&c, "", &root_listing(""));
        let got: Vec<(&str, &str)> = folders
            .iter()
            .map(|f| (f.path.as_str(), f.name.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/audiobooks", "audiobooks"),
                ("/Music", "Music"),
                ("/rock & roll", "rock & roll"),
                ("/Übersicht", "Übersicht"),
            ]
        );
    }

    /// One request as the fake server saw it.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        depth: Option<String>,
        auth: Option<String>,
    }

    fn read_request(sock: &mut TcpStream) -> Seen {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match sock.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => break,
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let method = first.next().unwrap_or("").to_string();
        let path = first.next().unwrap_or("").to_string();
        let (mut depth, mut auth, mut len) = (None, None, 0usize);
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let v = v.trim().to_string();
                match k.to_ascii_lowercase().as_str() {
                    "depth" => depth = Some(v),
                    "authorization" => auth = Some(v),
                    "content-length" => len = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
        let mut body = vec![0u8; len];
        let _ = sock.read_exact(&mut body);
        Seen {
            method,
            path,
            depth,
            auth,
        }
    }

    /// Answers one connection per scripted `(status, headers, body)`, in
    /// order, and records the requests.
    fn http_server(
        script: Vec<(u16, Vec<(&'static str, String)>, String)>,
    ) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (status, headers, body) in script {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let req = read_request(&mut sock);
                log.lock().unwrap().push(req);
                let mut out = format!(
                    "HTTP/1.1 {status} Scripted\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&body);
                let _ = sock.write_all(out.as_bytes());
            }
        });
        (base, seen)
    }

    fn basic(user: &str, pass: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    fn goa_login(password: &str) -> GoaLogin {
        GoaLogin {
            user: "alice".into(),
            password: password.into(),
            base_url: "https://cloud.example.com".into(),
        }
    }

    /// Remembers that `login` on `base` is the Nextcloud user `uid`, as if
    /// looked up before (so a scripted server needs no principal answer).
    fn known_user(base: &str, login: &str, uid: &str) {
        let c = Creds {
            base_url: base.into(),
            user: login.into(),
            uid: None,
            ..creds()
        };
        remember_user_id(&c, uid);
    }

    /// Coupled creds on `base` whose fake GOA hands out `answers` in turn
    /// (logins of `alice`, whose user id is known).
    fn coupled(
        base: &str,
        answers: Vec<std::result::Result<GoaLogin, GoaError>>,
    ) -> (Creds, Arc<AtomicUsize>) {
        known_user(base, "alice", "alice");
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let link = GoaLink::with_fetcher(
            "account_1",
            Arc::new(move |_| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                answers[n.min(answers.len() - 1)].clone()
            }),
        );
        (Creds::coupled(base.into(), link, "/Music".into()), calls)
    }

    #[test]
    fn list_folders_propfinds_the_collection_with_depth_one() {
        // A subpath install; the music root of the creds plays no part.
        let listing = multistatus(&[
            collection("/nextcloud/remote.php/dav/files/alice/Music/"),
            collection("/nextcloud/remote.php/dav/files/alice/Music/Rock/"),
            collection("/nextcloud/remote.php/dav/files/alice/Music/jazz/"),
        ]);
        let (base, seen) = http_server(vec![(207, vec![], listing)]);
        let c = Creds {
            base_url: format!("{base}/nextcloud"),
            ..creds()
        };
        let folders = list_folders(&c, "Music/").unwrap();
        assert_eq!(
            folders,
            vec![
                DavFolder {
                    path: "/Music/jazz".into(),
                    name: "jazz".into()
                },
                DavFolder {
                    path: "/Music/Rock".into(),
                    name: "Rock".into()
                },
            ]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "PROPFIND");
        assert_eq!(seen[0].path, "/nextcloud/remote.php/dav/files/alice/Music/");
        assert_eq!(seen[0].depth.as_deref(), Some("1"));
        assert_eq!(
            seen[0].auth.as_deref(),
            Some(basic("alice", "se cret").as_str())
        );
    }

    #[test]
    fn a_coupled_source_signs_in_with_the_goa_login_once() {
        let (base, seen) = http_server(vec![
            (207, vec![], root_listing("")),
            (207, vec![], root_listing("")),
        ]);
        let (c, calls) = coupled(&base, vec![Ok(goa_login("app-pass"))]);
        assert!(c.user.is_empty() && c.pass.is_empty(), "nothing stored");
        assert_eq!(list_folders(&c, "").unwrap().len(), 4);
        assert_eq!(list_folders(&c.clone(), "").unwrap().len(), 4);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one GOA lookup per connection"
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .all(|s| s.auth.as_deref() == Some(basic("alice", "app-pass").as_str()))
        );
        assert_eq!(seen[0].path, "/remote.php/dav/files/alice/");
    }

    #[test]
    fn a_rejected_goa_login_is_renewed_once() {
        let (base, seen) = http_server(vec![
            (401, vec![], String::new()),
            (207, vec![], root_listing("")),
        ]);
        let (c, calls) = coupled(&base, vec![Ok(goa_login("old")), Ok(goa_login("new"))]);
        assert_eq!(list_folders(&c, "").unwrap().len(), 4);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let auths: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.auth.clone())
            .collect();
        assert_eq!(
            auths,
            vec![Some(basic("alice", "old")), Some(basic("alice", "new"))]
        );
    }

    #[test]
    fn a_login_rejected_again_is_not_retried_further() {
        // GOA still hands out the rejected password: no second request.
        let (base, seen) = http_server(vec![(401, vec![], String::new())]);
        let (c, calls) = coupled(&base, vec![Ok(goa_login("revoked"))]);
        let err = list_folders(&c, "").unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Unauthorized));
        assert_eq!(
            (calls.load(Ordering::SeqCst), seen.lock().unwrap().len()),
            (2, 1)
        );

        // A renewed password that is rejected as well: two requests, then done.
        let (base, seen) = http_server(vec![
            (401, vec![], String::new()),
            (401, vec![], String::new()),
        ]);
        let (c, calls) = coupled(&base, vec![Ok(goa_login("a")), Ok(goa_login("b"))]);
        let err = list_folders(&c, "").unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Unauthorized));
        assert_eq!(
            (calls.load(Ordering::SeqCst), seen.lock().unwrap().len()),
            (2, 2)
        );
        // The link has spent its re-fetch: the next call fails without GOA.
        assert!(list_folders(&c, "").is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_removed_account_sends_no_request() {
        let (base, seen) = http_server(Vec::new());
        let (c, calls) = coupled(&base, vec![Err(GoaError::AccountRemoved)]);
        for _ in 0..3 {
            let err = list(&c, "").unwrap_err();
            assert_eq!(
                err.downcast_ref::<GoaError>(),
                Some(&GoaError::AccountRemoved)
            );
            assert_eq!(failure(&err), None);
        }
        assert!(test_connection(&c).is_err());
        assert!(fetch_prefix(&c, "/a.mp3", 16).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry storm");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_stored_login_is_not_retried_on_401() {
        let (base, seen) = http_server(vec![
            (401, vec![], String::new()),
            (404, vec![], String::new()),
        ]);
        let c = Creds {
            base_url: base,
            ..creds()
        };
        let err = list_folders(&c, "").unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Unauthorized));
        assert!(err.to_string().starts_with("PROPFIND failed: "), "{err}");
        let err = list_folders(&c, "/gone").unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Status(404)));
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn reads_and_downloads_of_a_coupled_source_use_the_goa_login() {
        let audio = "0123456789".to_string();
        let (base, seen) = http_server(vec![
            (
                207,
                vec![],
                multistatus(&[collection("/remote.php/dav/files/alice/Music/")]),
            ),
            (
                206,
                vec![("Content-Range", "bytes 0-3/10".into())],
                audio[..4].to_string(),
            ),
            (
                206,
                vec![("Content-Range", "bytes 2-5/10".into())],
                audio[2..6].to_string(),
            ),
            (200, vec![], audio.clone()),
        ]);
        let (c, calls) = coupled(&base, vec![Ok(goa_login("app-pass"))]);
        test_connection(&c).unwrap();
        assert_eq!(fetch_prefix(&c, "/a.mp3", 4).unwrap(), b"0123");
        let mut range = open_range(&c, "/a.mp3", 2, Some(5)).unwrap();
        assert_eq!((range.total, range.start, range.end), (10, 2, 5));
        let mut body = String::new();
        range.body.read_to_string(&mut body).unwrap();
        assert_eq!(body, "2345");
        let dir = std::env::temp_dir().join(format!("emilia-webdav-goa-{}", std::process::id()));
        let dest = dir.join("a.mp3");
        download(&c, "/a.mp3", &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), audio);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(
            seen.iter()
                .all(|s| s.auth.as_deref() == Some(basic("alice", "app-pass").as_str()))
        );
        assert_eq!(seen[1].path, "/remote.php/dav/files/alice/Music/a.mp3");
    }

    #[test]
    fn a_coupled_source_lists_its_music_and_names_a_failed_download() {
        let (base, seen) = http_server(vec![
            (
                207,
                vec![],
                multistatus(&[
                    collection("/remote.php/dav/files/alice/Music/"),
                    collection("/remote.php/dav/files/alice/Music/Album/"),
                    file("/remote.php/dav/files/alice/Music/song.mp3"),
                    file("/remote.php/dav/files/alice/Music/notes.txt"),
                ]),
            ),
            (404, vec![], String::new()),
        ]);
        let (c, calls) = coupled(&base, vec![Ok(goa_login("app-pass"))]);
        let entries = list(&c, "").unwrap();
        let got: Vec<(&str, &str, bool)> = entries
            .iter()
            .map(|e| (e.rel_path.as_str(), e.name.as_str(), e.is_dir))
            .collect();
        assert_eq!(
            got,
            vec![("/Album", "Album", true), ("/song.mp3", "song.mp3", false)]
        );
        let dest = std::env::temp_dir().join(format!(
            "emilia-webdav-goa-missing-{}.mp3",
            std::process::id()
        ));
        let err = download(&c, "/gone.mp3", &dest).unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Status(404)));
        assert!(err.to_string().starts_with("Download failed: "), "{err}");
        assert!(!dest.exists());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/remote.php/dav/files/alice/Music");
        assert_eq!(seen[0].depth.as_deref(), Some("1"));
        assert_eq!(seen[1].path, "/remote.php/dav/files/alice/Music/gone.mp3");
        assert!(
            seen.iter()
                .all(|s| s.auth.as_deref() == Some(basic("alice", "app-pass").as_str()))
        );
    }

    /// A DAV root's answer naming `href` as the login's principal.
    fn principal(href: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response>
            <d:href>/remote.php/dav/</d:href><d:propstat><d:prop>
            <d:current-user-principal><d:href>{href}</d:href></d:current-user-principal>
            </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
            </d:multistatus>"#
        )
    }

    /// Manual creds of the e-mail login `alice@example.com` on `base`.
    fn email_login(base: &str) -> Creds {
        Creds {
            base_url: base.into(),
            user: "alice@example.com".into(),
            pass: "app-pass".into(),
            music_path: "/Music".into(),
            uid: None,
            goa: None,
        }
    }

    #[test]
    fn principals_name_the_user_id() {
        let href = |body: &str| principal_href(body);
        assert_eq!(
            href(&principal("/remote.php/dav/principals/users/alice/")).as_deref(),
            Some("/remote.php/dav/principals/users/alice/")
        );
        // The response's own href is not the principal.
        assert_eq!(href(&multistatus(&[collection("/remote.php/dav/")])), None);
        assert_eq!(href(&principal("")), None);
        // RFC 5397: a login without principal is "unauthenticated".
        assert_eq!(
            href(
                "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/remote.php/dav/</d:href>\
                 <d:propstat><d:prop><d:current-user-principal><d:unauthenticated/>\
                 </d:current-user-principal></d:prop></d:propstat></d:response></d:multistatus>"
            ),
            None
        );
        assert_eq!(href("<d:multistatus"), None);
        assert_eq!(
            user_of_principal("/remote.php/dav/principals/users/alice/").as_deref(),
            Some("alice")
        );
        assert_eq!(
            user_of_principal(
                "https://cloud.example.com/nextcloud/remote.php/dav/principals/users/Alice%20Smith"
            )
            .as_deref(),
            Some("Alice Smith")
        );
        assert_eq!(user_of_principal("/remote.php/dav/principals/users/"), None);
        assert_eq!(
            user_of_principal("/remote.php/dav/principals/groups/x/"),
            None
        );
    }

    #[test]
    fn an_email_login_reads_the_files_of_its_user_id() {
        let audio = "0123456789".to_string();
        let (base, seen) = http_server(vec![
            (
                207,
                vec![],
                principal("/remote.php/dav/principals/users/alice/"),
            ),
            (
                207,
                vec![],
                multistatus(&[
                    collection("/remote.php/dav/files/alice/Music/"),
                    file("/remote.php/dav/files/alice/Music/song.mp3"),
                ]),
            ),
            (
                206,
                vec![("Content-Range", "bytes 2-5/10".into())],
                audio[2..6].to_string(),
            ),
            (200, vec![], audio.clone()),
        ]);
        let c = email_login(&base);
        let entries = list(&c, "").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].rel_path, "/song.mp3");
        let mut range = open_range(&c, "/song.mp3", 2, Some(5)).unwrap();
        let mut body = String::new();
        range.body.read_to_string(&mut body).unwrap();
        assert_eq!(body, "2345");
        let dest =
            std::env::temp_dir().join(format!("emilia-webdav-uid-{}.mp3", std::process::id()));
        download(&c, "/song.mp3", &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), audio);
        let _ = std::fs::remove_file(&dest);
        // Resolved once: asking again needs no request.
        assert_eq!(user_id(&c).unwrap(), "alice");

        let seen = seen.lock().unwrap();
        let requests: Vec<(&str, &str, Option<&str>)> = seen
            .iter()
            .map(|s| (s.method.as_str(), s.path.as_str(), s.depth.as_deref()))
            .collect();
        assert_eq!(
            requests,
            vec![
                ("PROPFIND", "/remote.php/dav/", Some("0")),
                ("PROPFIND", "/remote.php/dav/files/alice/Music", Some("1")),
                ("GET", "/remote.php/dav/files/alice/Music/song.mp3", None),
                ("GET", "/remote.php/dav/files/alice/Music/song.mp3", None),
            ]
        );
        // The login name signs in; only the path carries the user id.
        assert!(
            seen.iter()
                .all(|s| s.auth.as_deref() == Some(basic("alice@example.com", "app-pass").as_str()))
        );
    }

    #[test]
    fn a_coupled_email_login_lists_the_folders_of_its_user_id() {
        let (base, seen) = http_server(vec![
            (
                207,
                vec![],
                principal("/remote.php/dav/principals/users/alice/"),
            ),
            (
                207,
                vec![],
                multistatus(&[
                    collection("/remote.php/dav/files/alice/"),
                    collection("/remote.php/dav/files/alice/Music/"),
                ]),
            ),
        ]);
        let login = GoaLogin {
            user: "alice@example.com".into(),
            password: "app-pass".into(),
            base_url: base.clone(),
        };
        let link = GoaLink::with_fetcher("account_1", Arc::new(move |_| Ok(login.clone())));
        let c = Creds::coupled(base, link, String::new());
        let folders = list_folders(&c, "").unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].path, "/Music");
        assert_eq!(user_id(&c).unwrap(), "alice");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].path, "/remote.php/dav/files/alice/");
    }

    #[test]
    fn without_a_principal_the_login_name_names_the_files() {
        let listing = || {
            (
                207,
                vec![],
                multistatus(&[collection("/remote.php/dav/files/alice@example.com/")]),
            )
        };
        // No principal in the answer, then a refused lookup: both are definite,
        // so the login name is kept and not asked for again.
        for answer in [
            (207, multistatus(&[collection("/remote.php/dav/")])),
            (404, String::new()),
        ] {
            let (base, seen) =
                http_server(vec![(answer.0, vec![], answer.1), listing(), listing()]);
            let c = email_login(&base);
            list_folders(&c, "").unwrap();
            list_folders(&c, "").unwrap();
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[1].path, "/remote.php/dav/files/alice@example.com/");
            assert_eq!(seen[2].path, seen[1].path);
        }
    }

    #[test]
    fn a_failed_user_id_lookup_is_asked_again_or_named() {
        let listing = (
            207,
            vec![],
            multistatus(&[collection("/remote.php/dav/files/alice@example.com/")]),
        );
        // A server error: the login name stands in this time, and the next
        // connection asks again.
        let (base, seen) = http_server(vec![
            (500, vec![], String::new()),
            listing.clone(),
            (
                207,
                vec![],
                principal("/remote.php/dav/principals/users/alice/"),
            ),
            (
                207,
                vec![],
                multistatus(&[collection("/remote.php/dav/files/alice/")]),
            ),
        ]);
        let c = email_login(&base);
        list_folders(&c, "").unwrap();
        list_folders(&c, "").unwrap();
        let paths: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.path.clone())
            .collect();
        assert_eq!(
            paths,
            vec![
                "/remote.php/dav/",
                "/remote.php/dav/files/alice@example.com/",
                "/remote.php/dav/",
                "/remote.php/dav/files/alice/",
            ]
        );
        // A rejected login fails right at the lookup.
        let (base, seen) = http_server(vec![(401, vec![], String::new())]);
        let err = list_folders(&email_login(&base), "").unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Unauthorized));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn transport_failures_are_classified() {
        // Nothing listens on port 1: refused at once (no retry loop here).
        let err = agent().get("http://127.0.0.1:1/").call().unwrap_err();
        assert_eq!(
            DavError::new("PROPFIND", &err).kind,
            DavFailure::Unreachable
        );
        let err = agent().get("no url at all").call().unwrap_err();
        assert_eq!(DavError::new("PROPFIND", &err).kind, DavFailure::Other);
        let resp = ureq::Response::new(401, "Unauthorized", "").unwrap();
        let err = ureq::Error::Status(401, resp);
        let dav = DavError::new("Download", &err);
        assert_eq!(dav.kind, DavFailure::Unauthorized);
        assert!(dav.to_string().starts_with("Download failed: "), "{dav}");
        assert_eq!(failure(&anyhow!("plain")), None);
    }

    #[test]
    fn certificate_errors_are_found_in_the_source_chain() {
        use rustls::{CertificateError, Error as TlsError};
        let wrapped = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            TlsError::InvalidCertificate(CertificateError::UnknownIssuer),
        );
        assert!(is_certificate_error(&wrapped));
        let other_tls = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            TlsError::HandshakeNotComplete,
        );
        assert!(!is_certificate_error(&other_tls));
        let bare = std::io::Error::other("connection reset");
        assert!(!is_certificate_error(&bare));
        let text = std::io::Error::other("invalid peer certificate: Expired");
        assert!(is_certificate_error(&text));
    }

    #[test]
    fn an_untrusted_certificate_fails_at_once() {
        // A TLS server with a self-signed certificate: strict verification
        // refuses it, and the refusal is final (no backoff retries).
        let identity = crate::core::sync::crypto::generate_identity().unwrap();
        let config = crate::core::sync::crypto::server_config(&identity).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("https://{}", listener.local_addr().unwrap());
        let handshakes = Arc::new(AtomicUsize::new(0));
        let count = handshakes.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let conn = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, sock);
                let _ = tls.read(&mut [0u8; 1]);
            }
        });
        // The user id is not known yet: its lookup meets the certificate first.
        let c = Creds {
            base_url: base,
            uid: None,
            ..creds()
        };
        let started = std::time::Instant::now();
        let err = test_connection(&c).unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Certificate), "{err:#}");
        let err = list_folders(&c, "").unwrap_err();
        assert_eq!(failure(&err), Some(DavFailure::Certificate), "{err:#}");
        assert!(started.elapsed() < net::RETRY_BASE_BACKOFF, "no retries");
        assert_eq!(handshakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn goa_sources_resolve_without_any_lookup() {
        let src = Source {
            id: 4,
            kind: "webdav".into(),
            name: "cloud".into(),
            position: 0,
            path: None,
            base_url: Some("cloud.example.com/".into()),
            username: Some("goa:account_1".into()),
            password: Some("goa:account_1".into()),
            music_path: Some("Music/".into()),
        };
        let c = Creds::from_source(&src).unwrap();
        assert_eq!(c.base_url, "https://cloud.example.com");
        assert_eq!(c.music_path, "/Music");
        assert_eq!(c.goa.as_ref().map(GoaLink::account_id), Some("account_1"));
        assert!(c.user.is_empty() && c.pass.is_empty());
        assert!(format!("{c:?}").contains("account_1"));
        // Without a server URL the source is incomplete.
        let broken = Source {
            base_url: None,
            ..src
        };
        assert!(Creds::from_source(&broken).is_none());
    }

    #[test]
    fn server_keys_ignore_scheme_slash_and_case() {
        assert_eq!(
            server_key("Cloud.Example.com/"),
            "https://cloud.example.com"
        );
        assert_eq!(
            server_key("https://cloud.example.com"),
            server_key("cloud.example.com")
        );
        assert_ne!(
            server_key("https://cloud.example.com"),
            server_key("https://cloud.example.com/nextcloud")
        );
    }

    #[test]
    fn parses_nc_login() {
        let qr = "nc://login/server:https://cloud.example.com&user:alice&password:abc-123";
        assert_eq!(
            parse_nc_login(qr),
            Some((
                "https://cloud.example.com".into(),
                "alice".into(),
                "abc-123".into()
            ))
        );
    }
}
