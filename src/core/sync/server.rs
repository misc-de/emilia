//! HTTPS server (rustls 0.23, blocking) for device sync.
//!
//! Runs blocking in its own thread on a plain `TcpListener`; every accepted
//! connection is wrapped in a rustls TLS session (the same maintained 0.23 stack
//! as the client). The accept loop is non-blocking and regularly checks the stop
//! flag as well as the pairing/session timeouts. Every authenticated request
//! extends the session (no separate ping needed).
//!
//! HTTP/1.1 parsing and response writing come from [`crate::core::http`],
//! shared with the MCP JSON-RPC server: request line + headers via `httparse`,
//! bodies read by `Content-Length` and hard-capped ([`MAX_BODY`]). One request
//! is served per connection (`Connection: close`) — the client (`ureq`) re-dials
//! for the next request, which keeps the server free of keep-alive/pipelining
//! edge cases. The set of requests is fixed and tiny (see
//! [`crate::core::sync::client`]).
//!
//! File access is tied to the selective-share review: a peer can only pull the
//! files of an offer the local user parked *and* the peer accepted
//! ([`ShareChannel::serving`]), and only push the files the local user accepted
//! in their decision on the peer's offer. Pairing is single-use, and failed
//! pairing attempts only count (and can only stop the server) before pairing.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::core::db::Library;
use crate::core::http::{HttpReq, read_head, write_json, write_status};
use crate::core::sync::protocol::{self, Capabilities, PairRequest, PairResponse};
use crate::core::sync::share::{ShareDecision, ShareManifest};
use crate::core::sync::{ACCEPT_POLL, PORT, PORT_ATTEMPTS, QR_TTL, SESSION_TIMEOUT};
use crate::core::sync::{SyncEvent, crypto};

/// Shared UI→server channel for the selective-share handshake. The server-side
/// UI parks an outgoing offer (server-as-sender) or its decision on an incoming
/// offer (client-as-sender) here; the running server thread serves them to the
/// polling client.
#[derive(Default)]
pub struct ShareChannel {
    /// Server-side user's outgoing offer (server-as-sender) — `GET /share/offer`.
    pub outgoing: Option<ShareManifest>,
    /// Server-side user's decision on an incoming offer — `GET /share/decision`.
    /// Its accepted `files` are also the only paths the peer may upload.
    pub decision: Option<ShareDecision>,
    /// Files of our outgoing offer the peer accepted, i.e. the only paths it may
    /// download via `/files/get`. Filled by the server when the peer's decision
    /// arrives (the offer itself is dropped at that point), cleared when the
    /// share completes.
    pub serving: HashSet<String>,
}

impl ShareChannel {
    /// Whether the peer may download `rel` (part of an offer we parked and it
    /// accepted).
    fn may_serve(&self, rel: &str) -> bool {
        self.serving.contains(rel)
    }

    /// Whether the peer may upload `rel`: the local user accepted the peer's
    /// offer and ticked this file in the review. Overwriting an existing file is
    /// only possible this way, i.e. after the review showed it as "Would
    /// overwrite a different file" and the user still ticked it.
    fn may_receive(&self, rel: &str) -> bool {
        self.decision
            .as_ref()
            .is_some_and(|d| d.accept && d.files.iter().any(|f| f == rel))
    }
}

/// Local capabilities advertised to a peer (read from the settings DB).
pub(crate) fn local_caps() -> Capabilities {
    let youtube_enabled = Library::open()
        .ok()
        .and_then(|lib| lib.get_setting("youtube_enabled").ok().flatten())
        .as_deref()
        == Some("1");
    Capabilities {
        schema: protocol::SCHEMA_VERSION,
        youtube_enabled,
    }
}

/// Hard cap for authenticated JSON bodies (a share offer carries inline cover
/// art, so this is generous); it exists purely to stop a peer from streaming
/// gigabytes and exhausting memory.
const MAX_BODY: usize = 64 * 1024 * 1024;
/// Cap for the one unauthenticated body, the `/pair` request (a token, a device
/// name and the capabilities — tiny).
const MAX_PAIR_BODY: usize = 64 * 1024;
/// Per-connection read/write timeout once a request head has arrived, so a
/// slow/stuck peer cannot pin the (single) server thread forever.
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Overall budget for the TLS handshake plus the request head. Connections are
/// served one at a time, so a silent or trickling connection must give up the
/// server quickly instead of blocking the paired peer for [`IO_TIMEOUT`].
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for a single streamed `/files/put` upload (sanity cap, not memory:
/// the body is streamed straight to disk).
const MAX_PUT: usize = 16 * 1024 * 1024 * 1024;

/// Running sync server with a fresh TLS identity and session token.
pub struct SyncServer {
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    identity: crypto::ServerIdentity,
    pairing_token: String,
    session_token: String,
    device_name: String,
    /// Capabilities advertised to the peer in the pair response.
    caps: Capabilities,
    host: String,
    port: u16,
    expires_at: u64,
    stop: Arc<AtomicBool>,
    /// UI→server share handshake state (offer / decision the UI parks).
    share: Arc<Mutex<ShareChannel>>,
    /// See [`HEAD_TIMEOUT`] (shorter in tests).
    head_timeout: Duration,
}

enum Action {
    Continue,
    Stop,
}

impl SyncServer {
    /// Creates the TLS identity/token and binds the server (with port fallback).
    /// The server is not yet waiting – see [`Self::run`].
    pub fn start(device_name: String, stop: Arc<AtomicBool>) -> Result<Self> {
        let identity = crypto::generate_identity()?;
        let tls = crypto::server_config(&identity)?;

        let mut bound: Option<(TcpListener, u16)> = None;
        let mut port = PORT;
        for _ in 0..PORT_ATTEMPTS {
            match TcpListener::bind(("0.0.0.0", port)) {
                Ok(listener) => {
                    bound = Some((listener, port));
                    break;
                }
                Err(_) => port = port.wrapping_add(1),
            }
        }
        let (listener, port) = bound.ok_or_else(|| anyhow!("no free port for the server"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| anyhow!("listener setup failed: {e}"))?;

        Ok(Self {
            listener,
            tls,
            pairing_token: crypto::generate_token(32),
            session_token: crypto::generate_token(32),
            device_name,
            caps: local_caps(),
            host: super::local_ip(),
            port,
            expires_at: super::now_unix() + QR_TTL.as_secs(),
            stop,
            identity,
            share: Arc::new(Mutex::new(ShareChannel::default())),
            head_timeout: HEAD_TIMEOUT,
        })
    }

    /// Test server on localhost with an OS-assigned free port. This keeps the
    /// end-to-end TLS/pinning path real without depending on the app's preferred
    /// LAN port range being free on the test machine.
    #[cfg(test)]
    fn start_for_test(device_name: String, stop: Arc<AtomicBool>) -> Result<Self> {
        let identity = crypto::generate_identity()?;
        let tls = crypto::server_config(&identity)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| anyhow!("test listener bind failed: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| anyhow!("test listener address failed: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| anyhow!("listener setup failed: {e}"))?;

        Ok(Self {
            listener,
            tls,
            pairing_token: crypto::generate_token(32),
            session_token: crypto::generate_token(32),
            device_name,
            caps: Capabilities {
                schema: protocol::SCHEMA_VERSION,
                youtube_enabled: true,
            },
            host: "127.0.0.1".to_string(),
            port,
            expires_at: super::now_unix() + QR_TTL.as_secs(),
            stop,
            identity,
            share: Arc::new(Mutex::new(ShareChannel::default())),
            head_timeout: HEAD_TIMEOUT,
        })
    }

    /// QR/pairing URL for display.
    pub fn pair_url(&self) -> String {
        protocol::build_pair_url(
            &self.host,
            self.port,
            &self.identity.fingerprint,
            &self.pairing_token,
            self.expires_at,
        )
    }

    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Handle to the UI→server share channel, so the server-side user can park an
    /// outgoing offer or a decision that the polling client picks up.
    pub fn share_channel(&self) -> Arc<Mutex<ShareChannel>> {
        self.share.clone()
    }

    /// Blocking accept loop. Reports events via `emit`. Returns
    /// when the stop flag is set, a timeout fires or the
    /// peer drops the connection.
    pub fn run<F: FnMut(SyncEvent)>(self, mut emit: F) {
        let deadline = Instant::now() + QR_TTL; // until pairing
        let mut paired = false;
        let mut session_deadline: Option<Instant> = None;
        let mut failed: u32 = 0;
        let mut peer_name = String::new();
        let mut peer_caps = Capabilities::default();

        loop {
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            if !paired && Instant::now() > deadline {
                break; // nobody paired
            }
            if let Some(dl) = session_deadline
                && Instant::now() > dl
            {
                emit(SyncEvent::PeerDisconnected);
                break;
            }

            match self.listener.accept() {
                Ok((sock, _addr)) => {
                    let action = self.serve_connection(
                        sock,
                        &mut paired,
                        &mut failed,
                        &mut peer_name,
                        &mut peer_caps,
                        &mut emit,
                    );
                    match action {
                        Action::Stop => break,
                        Action::Continue => {
                            if paired {
                                session_deadline = Some(Instant::now() + SESSION_TIMEOUT);
                            }
                        }
                    }
                }
                // No pending connection within the poll interval → re-check flags.
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_POLL);
                }
                Err(_) => break,
            }
        }
    }

    /// TLS-wraps one accepted socket, reads a single request and dispatches it.
    /// Connection-level errors (handshake failure, e.g. a client whose pinning
    /// rejected our cert; or a malformed request) simply drop the connection.
    fn serve_connection<F: FnMut(SyncEvent)>(
        &self,
        mut sock: TcpStream,
        paired: &mut bool,
        failed: &mut u32,
        peer_name: &mut String,
        peer_caps: &mut Capabilities,
        emit: &mut F,
    ) -> Action {
        // The listener is non-blocking; the accepted socket must block for the
        // handshake and request I/O. Bound it with timeouts against slow peers.
        let _ = sock.set_nonblocking(false);
        let _ = sock.set_write_timeout(Some(IO_TIMEOUT));

        let mut conn = match rustls::ServerConnection::new(self.tls.clone()) {
            Ok(c) => c,
            Err(_) => return Action::Continue,
        };
        // Handshake + head run against an overall deadline (see HEAD_TIMEOUT).
        let mut io = DeadlineStream {
            sock: &mut sock,
            until: Some(Instant::now() + self.head_timeout),
        };
        let mut tls = rustls::Stream::new(&mut conn, &mut io);

        // Read only the head first: a `/files/put` body may be gigabytes and must
        // be streamed to disk, never buffered (unlike the small JSON bodies).
        let mut req = match read_head(&mut tls) {
            Ok(req) => req,
            Err(_) => return Action::Continue,
        };
        // A complete head arrived: the body gets the regular per-read timeout.
        tls.sock.until = None;
        let _ = tls.sock.sock.set_read_timeout(Some(IO_TIMEOUT));

        let is_pair = req.method == "POST" && req.path == "/pair";
        let action = if !is_pair && !self.bearer_ok(&req) {
            // Everything but pairing needs the session token — checked before
            // any body is read, so an unauthenticated peer cannot make us
            // buffer (or stream to disk) anything.
            write_status(&mut tls, 401);
            Action::Continue
        } else if req.method == "POST" && req.path == "/files/put" {
            self.handle_put(&req, &mut tls)
        } else {
            let cap = if is_pair { MAX_PAIR_BODY } else { MAX_BODY };
            if crate::core::http::read_body_fully(&mut tls, &mut req, cap).is_err() {
                return Action::Continue;
            }
            self.dispatch(&req, &mut tls, paired, failed, peer_name, peer_caps, emit)
        };
        // Best-effort clean TLS shutdown.
        conn.send_close_notify();
        let _ = conn.complete_io(&mut sock);
        action
    }

    fn dispatch<F: FnMut(SyncEvent)>(
        &self,
        req: &HttpReq,
        out: &mut impl Write,
        paired: &mut bool,
        failed: &mut u32,
        peer_name: &mut String,
        peer_caps: &mut Capabilities,
        emit: &mut F,
    ) -> Action {
        match (req.method.as_str(), req.path.as_str()) {
            // The pairing token is single-use: once a peer paired, further
            // `/pair` requests are refused without touching the session. They
            // are not counted either — after pairing, unauthenticated requests
            // must not be able to stop the paired peer's session.
            ("POST", "/pair") if *paired => {
                write_json(
                    out,
                    403,
                    &PairResponse {
                        ok: false,
                        error: "already paired".into(),
                        ..Default::default()
                    },
                );
                Action::Continue
            }
            ("POST", "/pair") => match serde_json::from_slice::<PairRequest>(&req.body) {
                Ok(pr) if crypto::constant_eq(&pr.token, &self.pairing_token) => {
                    *paired = true;
                    *peer_name = pr.device_name.clone();
                    *peer_caps = pr.caps.clone();
                    emit(SyncEvent::PeerPaired {
                        peer_name: pr.device_name,
                        peer_caps: pr.caps,
                    });
                    write_json(
                        out,
                        200,
                        &PairResponse {
                            ok: true,
                            session_token: self.session_token.clone(),
                            device_name: self.device_name.clone(),
                            caps: self.caps.clone(),
                            error: String::new(),
                        },
                    );
                    Action::Continue
                }
                _ => {
                    *failed += 1;
                    write_json(
                        out,
                        403,
                        &PairResponse {
                            ok: false,
                            error: "invalid token".into(),
                            ..Default::default()
                        },
                    );
                    if *failed >= super::MAX_FAILED_PAIR {
                        emit(SyncEvent::Error("too many pairing attempts".into()));
                        Action::Stop
                    } else {
                        Action::Continue
                    }
                }
            },

            // From here on: bearer authentication required. `serve_connection`
            // already refused unauthenticated requests before reading a body;
            // this re-check keeps `dispatch` safe on its own.
            _ if !self.bearer_ok(req) => {
                write_status(out, 401);
                Action::Continue
            }

            ("GET", "/ping") => {
                write_json(out, 200, &serde_json::json!({ "ok": true }));
                Action::Continue
            }

            // The former whole-library endpoints (`/sync/export`, `/sync/import`,
            // `/files/list`) are gone: they bypassed the selective-share review
            // and no client called them any more.
            ("GET", "/files/get") => {
                self.serve_file(out, &req.query);
                Action::Continue
            }

            // --- Selective share handshake ---
            // Client polls for an offer the server-side user parked (server=sender).
            ("GET", "/share/offer") => {
                match self.share.lock().ok().and_then(|c| c.outgoing.clone()) {
                    Some(m) => write_json(out, 200, &m),
                    None => write_status(out, 204),
                }
                Action::Continue
            }
            // Client offers a share to the server-side user (client=sender).
            ("POST", "/share/offer") => {
                match serde_json::from_slice::<ShareManifest>(&req.body) {
                    Ok(m) => {
                        emit(SyncEvent::ShareOffered { manifest: m });
                        write_json(out, 200, &serde_json::json!({ "ok": true }));
                    }
                    Err(e) => write_json(out, 400, &serde_json::json!({ "error": e.to_string() })),
                }
                Action::Continue
            }
            // Client polls for the server-side user's decision on its offer.
            ("GET", "/share/decision") => {
                match self.share.lock().ok().and_then(|c| c.decision.clone()) {
                    Some(d) => write_json(out, 200, &d),
                    None => write_status(out, 204),
                }
                Action::Continue
            }
            // Client sends its decision on the server's offer (server=sender).
            ("POST", "/share/decision") => {
                match serde_json::from_slice::<ShareDecision>(&req.body) {
                    Ok(d) => {
                        // The offer has been delivered and decided on: drop it so a
                        // re-polling client can't pick up the same offer twice.
                        // What the peer accepted from it becomes the set of files
                        // it may now download — nothing else.
                        if let Ok(mut c) = self.share.lock() {
                            let offered = c.outgoing.take();
                            c.serving = match (d.accept, offered) {
                                (true, Some(m)) => m
                                    .files
                                    .into_iter()
                                    .map(|f| f.rel_path)
                                    .filter(|rel| d.files.contains(rel))
                                    .collect(),
                                _ => HashSet::new(),
                            };
                        }
                        emit(if d.accept {
                            SyncEvent::OfferAccepted { decision: d }
                        } else {
                            SyncEvent::OfferDeclined
                        });
                        write_json(out, 200, &serde_json::json!({ "ok": true }));
                    }
                    Err(e) => write_json(out, 400, &serde_json::json!({ "error": e.to_string() })),
                }
                Action::Continue
            }

            // Client signals a finished share (after uploading or pulling all
            // files) so the (passive) server side can show its success screen.
            ("POST", "/share/complete") => {
                let files = serde_json::from_slice::<serde_json::Value>(&req.body)
                    .ok()
                    .and_then(|v| v.get("files").and_then(|f| f.as_u64()))
                    .unwrap_or(0) as usize;
                // The share is over: its files are no longer downloadable.
                if let Ok(mut c) = self.share.lock() {
                    c.serving.clear();
                }
                emit(SyncEvent::TransferDone { files });
                write_json(out, 200, &serde_json::json!({ "ok": true }));
                Action::Continue
            }

            ("POST", "/disconnect") => {
                write_json(out, 200, &serde_json::json!({ "ok": true }));
                emit(SyncEvent::PeerDisconnected);
                Action::Stop
            }

            _ => {
                write_status(out, 404);
                Action::Continue
            }
        }
    }

    fn bearer_ok(&self, req: &HttpReq) -> bool {
        let expected = format!("Bearer {}", self.session_token);
        req.header("Authorization")
            .is_some_and(|v| crypto::constant_eq(v.trim(), &expected))
    }

    /// Serves an audio file from the music folder (with path-traversal
    /// protection) — only one the peer accepted from an offer we parked.
    fn serve_file(&self, out: &mut impl Write, query: &str) {
        let rel = query
            .split('&')
            .find_map(|p| p.strip_prefix("path="))
            .map(protocol::percent_decode)
            .unwrap_or_default();
        if !self.share.lock().is_ok_and(|c| c.may_serve(&rel)) {
            write_status(out, 403);
            return;
        }

        let music_dir = Library::open()
            .ok()
            .and_then(|lib| lib.get_setting("music_dir").ok().flatten())
            .unwrap_or_default();

        match crate::core::sync::resolve_existing(&music_dir, &rel) {
            Some(abs) => write_file(out, &abs),
            None => write_status(out, 403),
        }
    }

    /// Streams a `/files/put` upload body straight to a file in the music folder
    /// (bearer-checked by the caller, path-traversal protected, atomic via
    /// `.part` → rename). Only files the local user accepted in their decision
    /// on the peer's offer are taken. The body is never buffered in memory.
    fn handle_put<S: Read + Write>(&self, req: &HttpReq, stream: &mut S) -> Action {
        let rel = req
            .query
            .split('&')
            .find_map(|p| p.strip_prefix("path="))
            .map(protocol::percent_decode)
            .unwrap_or_default();
        if !self.share.lock().is_ok_and(|c| c.may_receive(&rel)) {
            write_status(stream, 403);
            return Action::Continue;
        }
        let lib = Library::open().ok();
        let music_dir = lib
            .as_ref()
            .and_then(|l| l.get_setting("music_dir").ok().flatten())
            .unwrap_or_default();
        let Some(dest) = crate::core::sync::resolve_new(&music_dir, &rel) else {
            write_status(stream, 403);
            return Action::Continue;
        };
        // Over the cap the body cannot be drained, so the stream would stay
        // desynchronised for the next request on this connection: reject and
        // close instead of half-reading it.
        if req.content_length > MAX_PUT {
            write_status(stream, 413);
            return Action::Stop;
        }
        match stream_to_file(stream, &req.body, req.content_length, &dest) {
            Ok(n) => {
                // Read in and sort the freshly received file into the library from
                // its own tags (same as the client-as-receiver path), so it is
                // indexed exactly like a normal scan. Memos are not music — they
                // land in the memo store and are registered by the metadata apply.
                if let Some(lib) = &lib
                    && !rel.starts_with(crate::core::sync::MEMO_PREFIX)
                {
                    crate::core::scanner::ingest_file(lib, &dest);
                }
                write_json(
                    stream,
                    200,
                    &serde_json::json!({ "ok": true, "written": n }),
                )
            }
            Err(_) => write_json(stream, 400, &serde_json::json!({ "error": "write failed" })),
        }
        Action::Continue
    }
}

/// Socket wrapper that enforces an overall read deadline (`until`) by shrinking
/// the socket's read timeout before every read — a per-read timeout alone would
/// let a peer trickle one byte every few seconds and hold the server forever.
/// `until = None` passes reads straight through.
struct DeadlineStream<'a> {
    sock: &'a mut TcpStream,
    until: Option<Instant>,
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(until) = self.until {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            self.sock.set_read_timeout(Some(left))?;
        }
        self.sock.read(buf)
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.sock.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.sock.flush()
    }
}

/// Streams exactly `expect` bytes (the already-buffered `leftover` first, then
/// more from `reader`) into `dest`, atomically via a `.part` file.
///
/// A peer that disconnects mid-upload ends the read loop with fewer bytes than
/// announced. That is a **failed** transfer, not a short one: the partial file is
/// discarded rather than renamed, so a dropped Wi-Fi connection can never leave a
/// truncated track behind for the library to index.
fn stream_to_file(
    reader: &mut impl Read,
    leftover: &[u8],
    expect: usize,
    dest: &Path,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = crate::core::net::part_path(dest);
    let written = stream_body(reader, leftover, expect, &tmp);
    match written {
        Ok(n) if n == expect && n > 0 => {
            std::fs::rename(&tmp, dest)?;
            Ok(n as u64)
        }
        Ok(n) => {
            let _ = std::fs::remove_file(&tmp);
            if n == 0 {
                Err(anyhow!("empty upload"))
            } else {
                Err(anyhow!("incomplete upload: got {n} of {expect} bytes"))
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Writes the upload body to `tmp`, returning how many bytes actually arrived.
/// Split out so [`stream_to_file`] can clean up on every failure path.
fn stream_body(
    reader: &mut impl Read,
    leftover: &[u8],
    expect: usize,
    tmp: &Path,
) -> Result<usize> {
    let mut file = std::fs::File::create(tmp)?;
    let mut written = 0usize;
    let take = leftover.len().min(expect);
    file.write_all(&leftover[..take])?;
    written += take;
    let mut buf = [0u8; 64 * 1024];
    while written < expect {
        let want = (expect - written).min(buf.len());
        let n = reader.read(&mut buf[..want])?;
        if n == 0 {
            break; // peer went away early – caller treats this as a failure
        }
        file.write_all(&buf[..n])?;
        written += n;
    }
    file.sync_all().ok();
    Ok(written)
}

/// Streams a file as the response body (Content-Length = file size).
fn write_file(out: &mut impl Write, path: &Path) {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return write_status(out, 404),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\r\n",
    );
    if out.write_all(head.as_bytes()).is_ok() {
        let _ = std::io::copy(&mut file, out);
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::sync::client::SyncClient;

    /// End-to-end: real TLS handshake + fingerprint pinning + token pairing.
    #[test]
    fn pairing_handshake_with_pinning() {
        let stop = Arc::new(AtomicBool::new(false));
        let server = SyncServer::start_for_test("TestServer".to_string(), stop.clone())
            .expect("server starts");
        let url = server.pair_url();
        let handle = std::thread::spawn(move || server.run(|_| {}));

        let info = protocol::parse_pair_url(&url, super::super::now_unix()).expect("URL");

        // Correct fingerprint + token → pairing succeeds.
        let client_caps = Capabilities {
            schema: protocol::SCHEMA_VERSION,
            youtube_enabled: false,
        };
        let mut client = SyncClient::new(&info, "dev-1".into(), "TestClient".into(), client_caps);
        client.pair(&info.token).expect("pairing succeeds");
        assert_eq!(client.peer_name, "TestServer");
        // The server advertised its capabilities back (test server has YT on).
        assert!(
            client.peer_caps.youtube_enabled,
            "peer caps must round-trip"
        );

        // Wrong fingerprint → TLS pinning rejects (fails before the token).
        let mut bad = info.clone();
        bad.fingerprint = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into();
        let mut bad_client = SyncClient::new(
            &bad,
            "dev-2".into(),
            "Boese".into(),
            Capabilities::default(),
        );
        assert!(bad_client.pair(&bad.token).is_err(), "MITM must fail");

        stop.store(true, Ordering::Relaxed);
        client.disconnect();
        let _ = handle.join();
    }

    /// Offer/decision handshake over real TLS (file bytes themselves need a
    /// configured music_dir and are covered by manual end-to-end testing).
    #[test]
    fn share_offer_decision_roundtrip() {
        let stop = Arc::new(AtomicBool::new(false));
        let server = SyncServer::start_for_test("Srv".to_string(), stop.clone()).expect("server");
        let url = server.pair_url();
        let share = server.share_channel();
        let handle = std::thread::spawn(move || server.run(|_| {}));

        let info = protocol::parse_pair_url(&url, super::super::now_unix()).expect("URL");
        let mut client = SyncClient::new(&info, "d".into(), "Cli".into(), Capabilities::default());
        client.pair(&info.token).expect("pair");

        // Nothing on offer yet.
        assert!(client.fetch_offer().expect("fetch").is_none());

        // Server-side user parks an outgoing offer → client picks it up.
        share.lock().unwrap().outgoing = Some(ShareManifest {
            device_name: "Srv".into(),
            total_size: 42,
            ..Default::default()
        });
        let got = client.fetch_offer().expect("fetch").expect("offer");
        assert_eq!(got.total_size, 42);

        // Client returns a decision (server emits OfferAccepted; 200 expected).
        client
            .send_decision(&ShareDecision {
                accept: true,
                files: vec!["a.mp3".into()],
                ..Default::default()
            })
            .expect("decision");

        // Client-as-sender can post an offer; keep-alive ping works.
        client.send_offer(&ShareManifest::default()).expect("offer");
        client.ping().expect("ping");

        stop.store(true, Ordering::Relaxed);
        client.disconnect();
        let _ = handle.join();
    }

    /// Starts a test server on its own thread; returns the pair URL, the share
    /// channel, the stop flag and the thread handle.
    fn spawn_server(
        head_timeout: Option<Duration>,
    ) -> (
        String,
        Arc<Mutex<ShareChannel>>,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let mut server = SyncServer::start_for_test("Srv".to_string(), stop.clone()).expect("srv");
        if let Some(t) = head_timeout {
            server.head_timeout = t;
        }
        let url = server.pair_url();
        let share = server.share_channel();
        let handle = std::thread::spawn(move || server.run(|_| {}));
        (url, share, stop, handle)
    }

    fn client_for(url: &str, name: &str) -> (SyncClient, PairingInfo) {
        let info = protocol::parse_pair_url(url, super::super::now_unix()).expect("URL");
        let c = SyncClient::new(&info, name.into(), name.into(), Capabilities::default());
        (c, info)
    }

    /// Waits up to `secs` for the server thread to end.
    fn ended_within(handle: &std::thread::JoinHandle<()>, secs: u64) -> bool {
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if handle.is_finished() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        handle.is_finished()
    }

    use crate::core::sync::protocol::PairingInfo;

    /// The pairing token works exactly once, and bogus `/pair` requests after
    /// pairing neither count as failures nor stop the paired session.
    #[test]
    fn pairing_token_is_single_use_and_late_failures_are_harmless() {
        let (url, _share, stop, handle) = spawn_server(None);
        let (mut a, info) = client_for(&url, "A");
        a.pair(&info.token).expect("first pairing succeeds");

        // Same (valid) token again → refused.
        let (mut b, _) = client_for(&url, "B");
        assert!(b.pair(&info.token).is_err(), "token must be single-use");

        // More than MAX_FAILED_PAIR bogus attempts after pairing …
        for _ in 0..(crate::core::sync::MAX_FAILED_PAIR + 2) {
            let (mut x, _) = client_for(&url, "X");
            assert!(x.pair("wrong").is_err());
        }
        // … leave the paired session alive.
        a.ping()
            .expect("paired session survives bogus pairing attempts");
        assert!(!handle.is_finished());

        stop.store(true, Ordering::Relaxed);
        a.disconnect();
        let _ = handle.join();
    }

    /// Before pairing, repeated failures still end the server (brute force).
    #[test]
    fn failed_pairing_attempts_stop_an_unpaired_server() {
        let (url, _share, stop, handle) = spawn_server(None);
        for _ in 0..crate::core::sync::MAX_FAILED_PAIR {
            let (mut x, _) = client_for(&url, "X");
            assert!(x.pair("wrong").is_err());
        }
        assert!(ended_within(&handle, 5), "server must stop after the limit");
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    /// A connection that never speaks only holds the (serial) server for the
    /// short head timeout; a real client pairs right after.
    #[test]
    fn silent_connection_does_not_block_pairing() {
        let (url, _share, stop, handle) = spawn_server(Some(Duration::from_millis(300)));
        let info = protocol::parse_pair_url(&url, super::super::now_unix()).expect("URL");
        let _silent = TcpStream::connect((info.host.as_str(), info.port)).expect("connect");
        // Let the server pick up the silent connection first.
        std::thread::sleep(Duration::from_millis(100));

        let started = Instant::now();
        let (mut a, _) = client_for(&url, "A");
        a.pair(&info.token)
            .expect("pairing succeeds after the silent peer");
        assert!(
            started.elapsed() < IO_TIMEOUT / 2,
            "a silent connection must not hold the server for the full I/O timeout"
        );

        stop.store(true, Ordering::Relaxed);
        a.disconnect();
        let _ = handle.join();
    }

    /// Files can only move as part of an accepted share: without one, both
    /// download and upload are refused (before any file system access); after
    /// the peer accepts part of a parked offer, exactly those files become
    /// downloadable.
    #[test]
    fn file_transfer_requires_an_accepted_share() {
        let (url, share, stop, handle) = spawn_server(None);
        let (mut a, info) = client_for(&url, "A");
        a.pair(&info.token).expect("pair");

        let tmp = std::env::temp_dir().join(format!("emilia-srv-gate-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let src = tmp.join("up.mp3");
        std::fs::write(&src, b"bytes").unwrap();

        assert!(a.download_file("a.mp3", &tmp.join("a.mp3")).is_err());
        assert!(a.upload_file("a.mp3", &src).is_err());
        assert!(!tmp.join("a.mp3").exists());

        // Park an offer of two files; the peer accepts only one of them.
        let file = |rel: &str| crate::core::sync::share::ManifestFile {
            rel_path: rel.into(),
            size: 1,
            quick_hash: String::new(),
            title: String::new(),
            artist: None,
            album: None,
            duration_ms: None,
        };
        share.lock().unwrap().outgoing = Some(ShareManifest {
            files: vec![file("a.mp3"), file("b.mp3")],
            ..Default::default()
        });
        a.send_decision(&ShareDecision {
            accept: true,
            files: vec!["a.mp3".into(), "not-offered.mp3".into()],
            ..Default::default()
        })
        .expect("decision");
        {
            let c = share.lock().unwrap();
            assert!(c.may_serve("a.mp3"));
            assert!(!c.may_serve("b.mp3"), "not accepted");
            assert!(!c.may_serve("not-offered.mp3"), "never offered");
            // Uploads need the local user's own decision, not the peer's.
            assert!(!c.may_receive("a.mp3"));
        }
        // Completing the share revokes access again.
        a.notify_complete(1).expect("complete");
        assert!(!share.lock().unwrap().may_serve("a.mp3"));

        stop.store(true, Ordering::Relaxed);
        a.disconnect();
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn may_receive_follows_the_local_decision() {
        let mut c = ShareChannel::default();
        assert!(!c.may_receive("x.mp3"));
        c.decision = Some(ShareDecision {
            accept: false,
            files: vec!["x.mp3".into()],
            ..Default::default()
        });
        assert!(!c.may_receive("x.mp3"), "a rejected offer accepts nothing");
        c.decision = Some(ShareDecision {
            accept: true,
            files: vec!["x.mp3".into()],
            ..Default::default()
        });
        assert!(c.may_receive("x.mp3"));
        assert!(!c.may_receive("y.mp3"));
    }

    #[test]
    fn parses_request_line_headers_and_body() {
        let raw = b"POST /sync/import?x=1 HTTP/1.1\r\n\
                    Host: localhost\r\n\
                    Authorization: Bearer abc\r\n\
                    Content-Length: 5\r\n\r\nhello";
        let mut cursor = std::io::Cursor::new(raw.to_vec());
        let req = crate::core::http::read_request(&mut cursor, MAX_BODY).expect("parses");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/sync/import");
        assert_eq!(req.query, "x=1");
        assert_eq!(req.header("Authorization"), Some("Bearer abc"));
        assert_eq!(req.body, b"hello");
    }

    #[test]
    fn body_is_capped_to_content_length() {
        // Extra bytes beyond Content-Length must not be read into the body.
        let raw = b"GET /ping HTTP/1.1\r\nContent-Length: 3\r\n\r\nABCDEFG";
        let mut cursor = std::io::Cursor::new(raw.to_vec());
        let req = crate::core::http::read_request(&mut cursor, MAX_BODY).expect("parses");
        assert_eq!(req.body, b"ABC");
    }
}
