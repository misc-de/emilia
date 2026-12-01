//! Lean, tokio-free JSON-RPC 2.0 / MCP backend.
//!
//! A near-copy of the device-sync server ([`crate::core::sync::server`]): a
//! blocking accept loop in its own thread on a non-blocking [`TcpListener`],
//! polling the stop flag. Each connection serves one request and closes. The
//! whole MCP surface is a single `POST` endpoint carrying a JSON-RPC request;
//! the shared [`tools::handle_rpc`] does the work.
//!
//! Binds to `127.0.0.1` by default (local hosts only); "public" mode binds to
//! `0.0.0.0` and wraps every connection in rustls TLS (the same maintained 0.23
//! stack as sync). A bearer token is always required, and no more than
//! [`MAX_CONNECTIONS`] are served at once so an unauthenticated peer cannot
//! spend the app's memory on thread stacks.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};

use super::protocol::{PARSE_ERROR, RpcResponse};
use super::{McpContext, tools};
use crate::core::http::{self, ConnPermit, HttpReq};
use crate::core::sync::crypto;

/// Accept loop: maximum blocking time, after which the stop flag is re-checked.
const ACCEPT_POLL: Duration = Duration::from_millis(500);
/// Per-connection read/write timeout, so a slow/stuck peer cannot pin the thread.
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard cap for request bodies (JSON-RPC requests are small).
const MAX_BODY: usize = 8 * 1024 * 1024;
/// Maximum connections served at once.
///
/// Each connection gets its own thread, and the bearer check runs *inside* it —
/// so without a bound, an unauthenticated peer could open connections faster
/// than the [`IO_TIMEOUT`] retires them and exhaust memory with thread stacks
/// (on the phone hardware this targets, well before that on the desktop).
/// Generous for the intended use — one assistant talking to the app — and tight
/// enough that the accept loop stays the only unbounded resource.
const MAX_CONNECTIONS: usize = 16;

/// A running JSON-RPC server bound to a port, optionally TLS-wrapped.
pub struct JsonRpcServer {
    listener: TcpListener,
    /// Shared, per-connection state. Cloned (cheap `Arc`) into each connection
    /// thread so a slow request never pins the accept loop.
    handler: Arc<ConnHandler>,
    stop: Arc<AtomicBool>,
    port: u16,
    /// Connections currently in flight, bounded by [`MAX_CONNECTIONS`].
    live: Arc<AtomicUsize>,
}

/// Everything needed to serve one connection, independent of the accept loop.
struct ConnHandler {
    /// `Some` in public (LAN) mode — every connection is TLS-wrapped.
    tls: Option<Arc<rustls::ServerConfig>>,
    token: String,
    ctx: Arc<McpContext>,
}

impl JsonRpcServer {
    /// Binds the server (with port fallback). `tls` (the persistent identity,
    /// see [`super::tls`]) selects public mode: bound to all interfaces and
    /// TLS-wrapped; `None` serves plain HTTP on loopback only. Not yet serving —
    /// see [`Self::run`].
    pub fn start(
        ctx: Arc<McpContext>,
        token: String,
        tls: Option<Arc<rustls::ServerConfig>>,
        stop: Arc<AtomicBool>,
        wait_for_port: Duration,
    ) -> Result<Self> {
        let bind_ip = if tls.is_some() {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let (listener, port) = super::bind_server(bind_ip, wait_for_port)?;
        listener
            .set_nonblocking(true)
            .map_err(|e| anyhow!("listener setup failed: {e}"))?;

        Ok(Self {
            listener,
            handler: Arc::new(ConnHandler { tls, token, ctx }),
            stop,
            port,
            live: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Test server on localhost with an OS-assigned free port (plain HTTP).
    #[cfg(test)]
    fn start_for_test(ctx: Arc<McpContext>, token: String, stop: Arc<AtomicBool>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| anyhow!("test listener bind failed: {e}"))?;
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            handler: Arc::new(ConnHandler {
                tls: None,
                token,
                ctx,
            }),
            stop,
            port,
            live: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Blocking accept loop. Returns when the stop flag is set or the listener
    /// errors. Each connection is served on its own short-lived thread so a slow
    /// request (e.g. a `yt-dlp` network search that takes seconds) never stalls
    /// the accept loop or blocks other in-flight requests behind it — up to
    /// [`MAX_CONNECTIONS`] at a time; beyond that new connections are refused
    /// rather than queued, so the thread count stays bounded.
    pub fn run(self) {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            match self.listener.accept() {
                Ok((sock, _addr)) => {
                    // Claim the slot *before* spawning: authentication happens
                    // inside the connection, so the budget has to be enforced
                    // while the peer is still unauthenticated.
                    let Some(permit) = ConnPermit::acquire(&self.live, MAX_CONNECTIONS) else {
                        Self::refuse(sock, self.handler.tls.is_some());
                        continue;
                    };
                    let handler = Arc::clone(&self.handler);
                    std::thread::spawn(move || {
                        // Held for the connection's lifetime; frees the slot on
                        // return *and* on panic.
                        let _permit = permit;
                        handler.serve_connection(sock);
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_POLL);
                }
                Err(_) => break,
            }
        }
    }

    /// Turns away a connection over the budget, cheaply and without a thread.
    /// In plain mode a `503` tells a legitimate client to retry; under TLS that
    /// would need a full handshake, which is exactly the work being shed — there
    /// the socket is simply closed.
    fn refuse(mut sock: TcpStream, tls: bool) {
        tracing::debug!("MCP connection refused: {MAX_CONNECTIONS} already in flight");
        if !tls {
            let _ = sock.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = sock.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        // Dropping `sock` closes it.
    }
}

impl ConnHandler {
    /// Optionally TLS-wraps one accepted socket and serves a single request.
    fn serve_connection(&self, mut sock: TcpStream) {
        let _ = sock.set_nonblocking(false);
        let _ = sock.set_read_timeout(Some(IO_TIMEOUT));
        let _ = sock.set_write_timeout(Some(IO_TIMEOUT));

        if let Some(tls) = &self.tls {
            let mut conn = match rustls::ServerConnection::new(tls.clone()) {
                Ok(c) => c,
                Err(_) => return,
            };
            let mut stream = rustls::Stream::new(&mut conn, &mut sock);
            self.handle(&mut stream);
            conn.send_close_notify();
            let _ = conn.complete_io(&mut sock);
        } else {
            self.handle(&mut sock);
        }
    }

    /// Reads one request, authenticates, runs the JSON-RPC method, replies.
    fn handle<S: Read + Write>(&self, stream: &mut S) {
        let mut req = match http::read_head(stream) {
            Ok(r) => r,
            Err(_) => return,
        };

        // An unauthenticated health probe is handled before the bearer check;
        // everything else requires the token — including `OPTIONS`. No
        // `Access-Control-*` headers are sent, so browsers cannot read cross-origin
        // responses from this server; answering preflights would only advertise a
        // CORS story that does not exist.
        if req.method == "GET" && req.path == "/health" {
            http::write_json(stream, 200, &serde_json::json!({ "ok": true }));
            return;
        }
        // Authenticate on the head alone, *before* reading the body: otherwise
        // an unauthenticated peer could make us buffer up to MAX_BODY (or hold a
        // connection slot for the full I/O timeout by announcing a body it never
        // sends).
        if !self.bearer_ok(&req) {
            http::write_status(stream, 401);
            return;
        }
        if http::read_body_fully(stream, &mut req, MAX_BODY).is_err() {
            return;
        }

        let reply = match serde_json::from_slice(&req.body) {
            Ok(rpc) => tools::handle_rpc(&self.ctx, rpc),
            Err(_) => Some(RpcResponse::error(
                None,
                PARSE_ERROR,
                "invalid JSON-RPC request",
            )),
        };
        match reply {
            // A request → its response. A notification → 202 with no body.
            Some(resp) => http::write_json(stream, 200, &resp),
            None => http::write_status(stream, 202),
        }
    }

    fn bearer_ok(&self, req: &HttpReq) -> bool {
        let expected = format!("Bearer {}", self.token);
        req.header("Authorization")
            .is_some_and(|v| crypto::constant_eq(v.trim(), &expected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mcp::{McpContext, command::McpCommand, state};
    use std::sync::Mutex;

    fn test_ctx() -> (Arc<McpContext>, Arc<Mutex<Vec<McpCommand>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let ctx = Arc::new(McpContext {
            now: state::new_handle(),
            control: Arc::new(move |c| sink.lock().unwrap().push(c)),
            jobs: Arc::new(crate::core::mcp::jobs::Jobs::default()),
            sync: crate::core::mcp::new_sync_handle(),
        });
        (ctx, log)
    }

    /// End-to-end over a real TCP socket: initialize, tools/list, and a
    /// tools/call that maps to a playback command. Also checks bearer auth.
    #[test]
    fn jsonrpc_roundtrip_over_tcp() {
        let (ctx, log) = test_ctx();
        let stop = Arc::new(AtomicBool::new(false));
        let server =
            JsonRpcServer::start_for_test(ctx, "secret-token".into(), stop.clone()).expect("start");
        let port = server.port();
        let handle = std::thread::spawn(move || server.run());

        let base = format!("http://127.0.0.1:{port}/mcp");
        let auth = "Bearer secret-token";

        // Missing token → 401.
        let unauth = ureq::post(&base)
            .send_json(serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
        assert!(
            matches!(unauth, Err(ureq::Error::Status(401, _))),
            "missing bearer must be rejected"
        );

        // initialize.
        let init: serde_json::Value = ureq::post(&base)
            .set("Authorization", auth)
            .send_json(serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .expect("initialize ok")
            .into_json()
            .unwrap();
        assert!(init["result"]["serverInfo"]["name"] == "emilia");

        // tools/list returns a non-empty array.
        let list: serde_json::Value = ureq::post(&base)
            .set("Authorization", auth)
            .send_json(serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .expect("list ok")
            .into_json()
            .unwrap();
        assert!(list["result"]["tools"].as_array().unwrap().len() >= 10);

        // tools/call playback_control → recorded as McpCommand::Next.
        let call: serde_json::Value = ureq::post(&base)
            .set("Authorization", auth)
            .send_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "playback_control", "arguments": { "action": "next" } }
            }))
            .expect("call ok")
            .into_json()
            .unwrap();
        assert_eq!(call["result"]["isError"], serde_json::json!(false));
        assert_eq!(log.lock().unwrap().as_slice(), &[McpCommand::Next]);

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    /// An unauthenticated request is rejected on its head alone: the server
    /// answers 401 at once instead of first waiting for a (here never sent)
    /// body.
    #[test]
    fn unauthenticated_request_is_rejected_without_reading_the_body() {
        let (ctx, log) = test_ctx();
        let stop = Arc::new(AtomicBool::new(false));
        let server =
            JsonRpcServer::start_for_test(ctx, "secret-token".into(), stop.clone()).expect("start");
        let port = server.port();
        let handle = std::thread::spawn(move || server.run());

        let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // Announces a large body but sends none of it.
        sock.write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1000000\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        let n = sock
            .read(&mut buf)
            .expect("401 arrives before the I/O timeout, without the body");
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.starts_with("HTTP/1.1 401"), "got {head:?}");
        assert!(log.lock().unwrap().is_empty());

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }
}
