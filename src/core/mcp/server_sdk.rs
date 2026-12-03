//! "Tokio SDK" MCP backend: the official `rmcp` server over Streamable HTTP.
//!
//! Runs an `axum` app on a dedicated tokio runtime thread; the MCP protocol
//! framing/sessions are handled by rmcp's [`StreamableHttpService`]. Our
//! [`EmiliaServer`] implements [`ServerHandler`] by delegating `list_tools` /
//! `call_tool` to the **same** shared [`tools`] layer the lean JSON-RPC backend
//! uses — so both backends expose an identical tool surface.
//!
//! Binds to `127.0.0.1` by default; "public" mode binds `0.0.0.0` and wraps the
//! listener in rustls TLS (the persistent identity from [`super::tls`]). A
//! bearer token is always required, enforced by an axum middleware.

use std::net::TcpListener as StdTcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{Value, json};

use super::{McpContext, tools};
use crate::core::sync::crypto;

/// One MCP session's server. Cheap to clone (just an `Arc`); the session manager
/// builds a fresh one per connection via the factory in [`start`].
#[derive(Clone)]
struct EmiliaServer {
    ctx: Arc<McpContext>,
}

impl ServerHandler for EmiliaServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        // Same identity as the lean backend. Not `Implementation::from_build_env`:
        // that expands `env!` inside rmcp and so reports "rmcp" and rmcp's version.
        info.server_info = Implementation::new("emilia", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        // The shared registry already emits MCP-shaped tool descriptors
        // (camelCase `inputSchema`), so they deserialize straight into `Tool`.
        // `tool_list_enabled` drops the YouTube tools when that feature is off.
        let tools: Vec<Tool> =
            serde_json::from_value(tools::tool_list_enabled()).unwrap_or_default();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = request
            .arguments
            .map(Value::Object)
            .unwrap_or_else(|| json!({}));
        // `dispatch` does blocking SQLite I/O; run it on the blocking pool so it
        // never stalls this runtime's single worker thread (which also drives the
        // SSE response streams and keep-alives for every other live session).
        let ctx = self.ctx.clone();
        let name = request.name.to_string();
        let dispatched =
            tokio::task::spawn_blocking(move || tools::dispatch(&ctx, &name, &args)).await;
        let result = match dispatched {
            Ok(Ok(value)) => {
                let text = serde_json::to_string_pretty(&value).unwrap_or_default();
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
            Ok(Err(e)) => CallToolResult::error(vec![ContentBlock::text(format!("error: {e}"))]),
            // The blocking task panicked or was cancelled — surface it as a tool error.
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
                "error: dispatch task failed: {e}"
            ))]),
        };
        Ok(result.into())
    }
}

/// Binds the server (with port fallback) and runs it on a dedicated tokio
/// runtime thread. Returns the bound port. The thread exits when `stop` is set.
/// `tls` selects public mode (all interfaces, TLS); `None` = loopback, plain.
pub fn start(
    ctx: Arc<McpContext>,
    token: String,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: Arc<AtomicBool>,
    wait_for_port: Duration,
) -> Result<u16> {
    let bind_ip = if tls.is_some() {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    let (listener, port) = super::bind_server(bind_ip, wait_for_port)?;
    // tokio's listener adoption requires a non-blocking socket.
    listener.set_nonblocking(true)?;

    std::thread::spawn(move || {
        if let Err(e) = serve(ctx, token, listener, tls, stop) {
            tracing::error!("MCP SDK server stopped: {e}");
        }
    });
    Ok(port)
}

/// Builds the runtime + axum app and serves until the stop flag fires.
fn serve(
    ctx: Arc<McpContext>,
    token: String,
    listener: StdTcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let factory = move || Ok::<_, std::io::Error>(EmiliaServer { ctx: ctx.clone() });
        let service = StreamableHttpService::new(
            factory,
            Arc::new(LocalSessionManager::default()),
            http_config(tls.is_some()),
        );
        let app = Router::new()
            .nest_service("/mcp", service)
            .layer(middleware::from_fn_with_state(Arc::new(token), auth));

        // Drive a graceful shutdown from the stop flag.
        let handle = axum_server::Handle::new();
        {
            let handle = handle.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                handle.graceful_shutdown(Some(Duration::from_secs(1)));
            });
        }

        let make = app.into_make_service();
        match tls {
            Some(cfg) => {
                let rustls_cfg = axum_server::tls_rustls::RustlsConfig::from_config(cfg);
                axum_server::tls_rustls::from_tcp_rustls(listener, rustls_cfg)?
                    .handle(handle)
                    .serve(make)
                    .await?;
            }
            None => {
                axum_server::from_tcp(listener)?
                    .handle(handle)
                    .serve(make)
                    .await?;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
}

/// Streamable-HTTP config. rmcp only accepts loopback `Host` headers by default
/// (DNS-rebinding protection for local servers) — right for local mode, but in
/// public mode a LAN client sends `Host: <lan-ip>:8770` and would get 403. There
/// the check is dropped: every request is authenticated by the bearer token over
/// TLS, which a rebinding browser page cannot present.
fn http_config(public: bool) -> StreamableHttpServerConfig {
    let config = StreamableHttpServerConfig::default();
    if public {
        config.disable_allowed_hosts()
    } else {
        config
    }
}

/// Bearer-token middleware: every request must carry `Authorization: Bearer …`.
async fn auth(
    State(token): State<Arc<String>>,
    req: Request,
    next: Next,
) -> std::result::Result<Response, StatusCode> {
    let expected = format!("Bearer {token}");
    let ok = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| crypto::constant_eq(v.trim(), &expected));
    if ok {
        Ok(next.run(req).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local mode keeps rmcp's loopback-only Host check (DNS rebinding);
    /// public mode must accept the LAN address clients actually dial.
    #[test]
    fn host_check_is_loopback_only_in_local_mode() {
        let local = http_config(false);
        assert!(local.allowed_hosts.iter().any(|h| h == "127.0.0.1"));
        // Empty list = any Host accepted (rmcp's documented meaning).
        assert!(http_config(true).allowed_hosts.is_empty());
    }

    /// The shared registry must deserialize straight into rmcp's `Tool` (the one
    /// custom integration point — the camelCase `inputSchema` mapping). The
    /// dispatch path itself is covered by the shared `tools` tests.
    #[test]
    fn tool_list_deserializes_into_rmcp_tools() {
        let tools: Vec<Tool> =
            serde_json::from_value(tools::tool_list()).expect("rmcp Tool deserialization");
        assert!(tools.len() >= 10);
        assert!(tools.iter().any(|t| t.name == "search_library"));
        assert!(tools.iter().all(|t| !t.input_schema.is_empty()));
    }

    /// End-to-end over a real TCP socket through rmcp's Streamable HTTP
    /// transport: bearer auth, the initialize handshake (session id), tools/list
    /// and a tools/call that maps to a playback command. Guards the glue against
    /// rmcp API/protocol changes on upgrades. Binds its own ephemeral port, so it
    /// never shares the app's MCP port.
    #[test]
    fn sdk_roundtrip_over_tcp() {
        use crate::core::mcp::{command::McpCommand, state};
        use std::sync::Mutex;

        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let ctx = Arc::new(McpContext {
            now: state::new_handle(),
            control: Arc::new(move |c| sink.lock().unwrap().push(c)),
            jobs: Arc::new(crate::core::mcp::jobs::Jobs::default()),
            sync: crate::core::mcp::new_sync_handle(),
        });
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let stop = stop.clone();
            std::thread::spawn(move || serve(ctx, "secret-token".into(), listener, None, stop))
        };

        let base = format!("http://127.0.0.1:{port}/mcp");
        let auth = "Bearer secret-token";
        let agent = crate::core::tls::http_agent()
            .timeout(Duration::from_secs(10))
            .build();
        // Streamable HTTP answers a request either as plain JSON or as an SSE
        // stream; pick the JSON-RPC message out of whichever arrives.
        let post = |session: Option<&str>, body: Value| {
            let mut req = agent
                .post(&base)
                .set("Authorization", auth)
                .set("Accept", "application/json, text/event-stream");
            if let Some(id) = session {
                req = req.set("Mcp-Session-Id", id);
            }
            req.send_json(body).map_err(Box::new)
        };
        let message = |resp: ureq::Response| -> Value {
            let text = resp.into_string().unwrap();
            text.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .chain(std::iter::once(text.as_str()))
                .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
                .find(|v| v.get("id").is_some())
                .unwrap_or_else(|| panic!("no JSON-RPC response in {text:?}"))
        };

        // Missing token → 401 (the server may need a moment to come up).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match agent
                .post(&base)
                .send_json(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            {
                Err(ureq::Error::Status(401, _)) => break,
                Err(ureq::Error::Transport(_)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => panic!("missing bearer must be rejected, got {other:?}"),
            }
        }

        let init = post(
            None,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "emilia-test", "version": "1" }
            }}),
        )
        .expect("initialize ok");
        let session = init
            .header("Mcp-Session-Id")
            .expect("session id")
            .to_string();
        let init = message(init);
        assert_eq!(init["result"]["serverInfo"]["name"], json!("emilia"));
        assert_eq!(
            init["result"]["serverInfo"]["version"],
            json!(env!("CARGO_PKG_VERSION"))
        );
        assert!(init["result"]["capabilities"]["tools"].is_object());

        post(
            Some(&session),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .expect("initialized ok");

        let list = message(
            post(
                Some(&session),
                json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            )
            .expect("list ok"),
        );
        assert!(list["result"]["tools"].as_array().unwrap().len() >= 10);

        let call = message(
            post(
                Some(&session),
                json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                    "name": "playback_control", "arguments": { "action": "next" }
                }}),
            )
            .expect("call ok"),
        );
        assert_eq!(call["result"]["isError"], json!(false));
        assert_eq!(log.lock().unwrap().as_slice(), &[McpCommand::Next]);

        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().expect("server exits cleanly");
    }
}
