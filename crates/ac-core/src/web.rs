//! Localhost Web Companion (`v2.0.0` F3).
//!
//! Serves an embedded single-page dashboard (`GET /`), health & capability
//! metadata (`GET /api/health`), daemon state overview (`GET /api/overview`),
//! session-scoped git diff inspection (`GET /api/diff`), token-protected
//! Control API RPC (`POST /api/rpc`), and live WebSocket event streaming + RPC
//! (`GET /ws`) on a loopback TCP address (default `127.0.0.1:4243`).

use std::{
    io::Cursor,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::broadcast,
};
use tokio_tungstenite::{
    tungstenite::{handshake::derive_accept_key, http::StatusCode, protocol::Role, Message},
    WebSocketStream,
};
use tracing::{debug, error, info};

use crate::{
    account_manager::AccountManagerHandle,
    ipc::dispatch_request_with_config,
    notifications::NotificationConfig,
    policy_engine::PolicyEngineHandle,
    presets::PresetStore,
    project_registry::ProjectRegistryHandle,
    sandbox::SandboxCapabilities,
    session::manager::SessionManagerHandle,
    types::{AgentEvent, ApiRequest, ApiResponse, Id, SubscriptionFilter, TokenScope},
    ws::TokenRegistry,
};

const WEB_UI_HTML: &str = include_str!("web_ui.html");
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_DIFF_BYTES: usize = 512 * 1024;

/// Async stream chaining buffered over-read bytes before delegating to `TcpStream`.
///
/// Ensures pipelined WebSocket frames received in the same TCP read as the
/// HTTP/1.1 `Upgrade` request are never dropped when constructing `WebSocketStream`.
pub struct PrefixedStream {
    prefix: Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl PrefixedStream {
    pub fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix: Cursor::new(prefix),
            inner,
        }
    }
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let pos = self.prefix.position() as usize;
        let len = self.prefix.get_ref().len();
        if pos < len {
            let available = len - pos;
            let to_copy = available.min(buf.remaining());
            if to_copy > 0 {
                buf.put_slice(&self.prefix.get_ref()[pos..pos + to_copy]);
                self.prefix.set_position((pos + to_copy) as u64);
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Shared daemon state used by HTTP & WebSocket handlers.
#[derive(Clone)]
struct WebState {
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandleAlias>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
    token_registry: TokenRegistry,
    ws_bind_addr: String,
    web_bind_addr: String,
    server_port: u16,
    started_at: Instant,
}

type InteractionHubHandleAlias = crate::interaction_hub::InteractionHubHandle;

/// Localhost HTTP/1.1 + WebSocket Web Companion server.
pub struct WebCompanionServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandleAlias>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
    token_registry: TokenRegistry,
    ws_bind_addr: String,
}

impl WebCompanionServer {
    /// Bind to a TCP address (e.g. `127.0.0.1:4243` or `127.0.0.1:0`).
    pub async fn bind(
        addr: &str,
        session_mgr: SessionManagerHandle,
        event_tx: broadcast::Sender<AgentEvent>,
        token_registry: TokenRegistry,
    ) -> Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        info!("Web Companion listening on http://{}", local_addr);
        Ok(Self {
            listener,
            local_addr,
            session_mgr,
            account_mgr: None,
            project_registry: None,
            interaction_hub: None,
            policy_engine: None,
            notification_config: None,
            event_tx,
            token_registry,
            ws_bind_addr: "127.0.0.1:4242".to_string(),
        })
    }

    pub fn with_account_manager(mut self, h: AccountManagerHandle) -> Self {
        self.account_mgr = Some(h);
        self
    }

    pub fn with_project_registry(mut self, h: ProjectRegistryHandle) -> Self {
        self.project_registry = Some(h);
        self
    }

    pub fn with_interaction_hub(mut self, h: InteractionHubHandleAlias) -> Self {
        self.interaction_hub = Some(h);
        self
    }

    pub fn with_policy_engine(mut self, h: PolicyEngineHandle) -> Self {
        self.policy_engine = Some(h);
        self
    }

    pub fn with_notifications(mut self, cfg: NotificationConfig) -> Self {
        self.notification_config = Some(cfg);
        self
    }

    pub fn with_ws_bind_addr(mut self, addr: impl Into<String>) -> Self {
        self.ws_bind_addr = addr.into();
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }

    pub async fn run(self) {
        let state = Arc::new(WebState {
            session_mgr: self.session_mgr,
            account_mgr: self.account_mgr,
            project_registry: self.project_registry,
            interaction_hub: self.interaction_hub,
            policy_engine: self.policy_engine,
            notification_config: self.notification_config,
            event_tx: self.event_tx,
            token_registry: self.token_registry,
            ws_bind_addr: self.ws_bind_addr,
            web_bind_addr: self.local_addr.to_string(),
            server_port: self.local_addr.port(),
            started_at: Instant::now(),
        });

        loop {
            match self.listener.accept().await {
                Ok((stream, peer_addr)) => {
                    let st = Arc::clone(&state);
                    tokio::spawn(async move {
                        if let Err(e) = handle_connection(stream, st).await {
                            debug!("Web connection closed ({peer_addr}): {e}");
                        }
                    });
                }
                Err(e) => {
                    if crate::is_transient_accept_error(&e) {
                        tracing::warn!("Web Companion transient accept error: {e}; retrying");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    error!("Web Companion fatal accept error: {e}");
                    break;
                }
            }
        }
    }
}

struct ParsedHttpHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    leftover: Vec<u8>,
}

async fn read_http_head(
    stream: &mut TcpStream,
) -> std::result::Result<ParsedHttpHead, (StatusCode, &'static str)> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "Request headers too large",
            ));
        }
        let n = match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Connection closed before HTTP headers",
                ))
            }
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return Err((StatusCode::BAD_REQUEST, "Socket read error")),
            Err(_) => {
                return Err((
                    StatusCode::REQUEST_TIMEOUT,
                    "Timed out reading HTTP headers",
                ))
            }
        };
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_bytes = &buf[..header_end];
    let leftover = buf[header_end + 4..].to_vec();
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid UTF-8 in HTTP headers"))?;

    let mut lines = head_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or((StatusCode::BAD_REQUEST, "Empty HTTP request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or((StatusCode::BAD_REQUEST, "Missing HTTP method"))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or((StatusCode::BAD_REQUEST, "Missing HTTP target"))?
        .to_string();
    let version = parts
        .next()
        .ok_or((StatusCode::BAD_REQUEST, "Missing HTTP version"))?;
    if !version.starts_with("HTTP/1.") {
        return Err((
            StatusCode::HTTP_VERSION_NOT_SUPPORTED,
            "Unsupported HTTP version",
        ));
    }

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, val) = line
            .split_once(':')
            .ok_or((StatusCode::BAD_REQUEST, "Malformed HTTP header"))?;
        headers.push((name.trim().to_ascii_lowercase(), val.trim().to_string()));
    }

    Ok(ParsedHttpHead {
        method,
        target,
        headers,
        leftover,
    })
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    let needle = name.to_ascii_lowercase();
    headers
        .iter()
        .filter(|(k, _)| k == &needle)
        .map(|(_, v)| v.as_str())
        .collect()
}

fn first_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    header_values(headers, name).into_iter().next()
}

/// Validate that a `Host` header refers strictly to loopback (`127.0.0.1`, `localhost`, `[::1]`)
/// on the expected server port (or without port when `server_port == 80`).
pub fn is_loopback_host(host: &str, server_port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() || h.contains(char::is_whitespace) || h.contains('/') || h.contains('@') {
        return false;
    }

    if h.starts_with('[') {
        if h == "[::1]" {
            return server_port == 80;
        }
        if let Some(port_str) = h.strip_prefix("[::1]:") {
            return port_str.parse::<u16>() == Ok(server_port);
        }
        return false;
    }

    match h.split_once(':') {
        None => (h == "127.0.0.1" || h == "localhost") && server_port == 80,
        Some((name, port_str)) => {
            (name == "127.0.0.1" || name == "localhost")
                && port_str.parse::<u16>() == Ok(server_port)
        }
    }
}

/// Validate that an `Origin` header matches loopback `http://` on `server_port`.
pub fn is_allowed_origin(origin: &str, server_port: u16) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    if o == format!("http://127.0.0.1:{server_port}")
        || o == format!("http://localhost:{server_port}")
        || o == format!("http://[::1]:{server_port}")
    {
        return true;
    }
    if server_port == 80
        && (o == "http://127.0.0.1" || o == "http://localhost" || o == "http://[::1]")
    {
        return true;
    }
    false
}

fn check_host_csrf(
    headers: &[(String, String)],
    state: &WebState,
) -> std::result::Result<(), (StatusCode, &'static str, &'static str)> {
    if !state.token_registry.is_empty() {
        return Ok(());
    }
    let hosts = header_values(headers, "host");
    if hosts.len() != 1 {
        return Err((
            StatusCode::BAD_REQUEST,
            "ValidationError",
            "Missing or duplicate Host header",
        ));
    }
    if !is_loopback_host(hosts[0], state.server_port) {
        return Err((
            StatusCode::FORBIDDEN,
            "Forbidden",
            "Non-loopback Host header rejected",
        ));
    }
    Ok(())
}

fn check_origin_csrf(
    headers: &[(String, String)],
    state: &WebState,
) -> std::result::Result<(), (StatusCode, &'static str, &'static str)> {
    if !state.token_registry.is_empty() {
        return Ok(());
    }
    for origin in header_values(headers, "origin") {
        if !is_allowed_origin(origin, state.server_port) {
            return Err((
                StatusCode::FORBIDDEN,
                "Forbidden",
                "Cross-origin request rejected",
            ));
        }
    }
    Ok(())
}

fn extract_bearer_or_query_token(
    headers: &[(String, String)],
    query: Option<&str>,
) -> Option<String> {
    if let Some(auth_hdr) = first_header(headers, "authorization") {
        if let Some(tok) = auth_hdr
            .strip_prefix("Bearer ")
            .or_else(|| auth_hdr.strip_prefix("bearer "))
        {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    if let Some(q) = query {
        for (k, v) in form_urlencoded::parse(q.as_bytes()) {
            if k == "token" {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }

    None
}

fn authenticate_http(
    headers: &[(String, String)],
    query: Option<&str>,
    registry: &TokenRegistry,
) -> std::result::Result<TokenScope, (StatusCode, &'static str, &'static str)> {
    if registry.is_empty() {
        return Ok(TokenScope::Admin);
    }

    let Some(token) = extract_bearer_or_query_token(headers, query) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "Authentication required",
        ));
    };

    registry.validate(&token).ok_or((
        StatusCode::UNAUTHORIZED,
        "Unauthorized",
        "Invalid authorization token",
    ))
}

async fn read_body(
    stream: &mut TcpStream,
    headers: &[(String, String)],
    leftover: Vec<u8>,
) -> std::result::Result<Vec<u8>, (StatusCode, &'static str, &'static str)> {
    if !header_values(headers, "transfer-encoding").is_empty() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "ValidationError",
            "Transfer-Encoding (chunked) is not supported; Content-Length required",
        ));
    }
    let cl_vals = header_values(headers, "content-length");
    if cl_vals.is_empty() {
        return Ok(Vec::new());
    }
    if cl_vals.len() > 1 {
        return Err((
            StatusCode::BAD_REQUEST,
            "ValidationError",
            "Duplicate Content-Length headers",
        ));
    }
    let content_len = cl_vals[0].parse::<usize>().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "ValidationError",
            "Invalid Content-Length header",
        )
    })?;
    if content_len > MAX_BODY_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "PayloadTooLarge",
            "Request body exceeds limit",
        ));
    }

    let mut body = leftover;
    if body.len() > content_len {
        body.truncate(content_len);
        return Ok(body);
    }

    let mut tmp = [0u8; 4096];
    while body.len() < content_len {
        let remaining = content_len - body.len();
        let to_read = remaining.min(tmp.len());
        let n =
            match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp[..to_read]))
                .await
            {
                Ok(Ok(0)) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "ValidationError",
                        "Unexpected EOF while reading request body",
                    ))
                }
                Ok(Ok(n)) => n,
                Ok(Err(_)) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "ValidationError",
                        "Socket read error while reading body",
                    ))
                }
                Err(_) => {
                    return Err((
                        StatusCode::REQUEST_TIMEOUT,
                        "Timeout",
                        "Timed out reading request body",
                    ))
                }
            };
        body.extend_from_slice(&tmp[..n]);
    }
    Ok(body)
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: StatusCode,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = status.canonical_reason().unwrap_or("OK");
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status.as_u16(),
        reason,
        content_type,
        body.len(),
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_json_error(
    stream: &mut TcpStream,
    status: StatusCode,
    code: &str,
    message: &str,
) -> Result<()> {
    let payload = serde_json::to_vec(&json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        }
    }))?;
    write_http_response(stream, status, "application/json; charset=utf-8", &payload).await
}

async fn write_json_ok(
    stream: &mut TcpStream,
    status: StatusCode,
    value: &serde_json::Value,
) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    write_http_response(stream, status, "application/json; charset=utf-8", &payload).await
}

async fn handle_connection(mut stream: TcpStream, state: Arc<WebState>) -> Result<()> {
    let head = match read_http_head(&mut stream).await {
        Ok(h) => h,
        Err((status, msg)) => {
            let _ = write_json_error(&mut stream, status, "BadRequest", msg).await;
            return Ok(());
        }
    };

    if let Err((status, code, msg)) = check_host_csrf(&head.headers, &state) {
        let _ = write_json_error(&mut stream, status, code, msg).await;
        return Ok(());
    }

    let (path, query) = match head.target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (head.target.as_str(), None),
    };

    match (head.method.as_str(), path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http_response(
                &mut stream,
                StatusCode::OK,
                "text/html; charset=utf-8",
                WEB_UI_HTML.as_bytes(),
            )
            .await?;
        }
        ("GET", "/api/health") => {
            let body = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "uptime_seconds": state.started_at.elapsed().as_secs(),
                "auth_required": !state.token_registry.is_empty(),
                "sandbox_capabilities": SandboxCapabilities::detect(),
                "ws_bind_addr": state.ws_bind_addr,
                "web_bind_addr": state.web_bind_addr,
            });
            write_json_ok(&mut stream, StatusCode::OK, &body).await?;
        }
        ("GET", "/api/overview") => {
            if let Err((status, code, msg)) =
                authenticate_http(&head.headers, query, &state.token_registry)
            {
                write_json_error(&mut stream, status, code, msg).await?;
                return Ok(());
            }
            let body = build_overview(&state).await;
            write_json_ok(&mut stream, StatusCode::OK, &body).await?;
        }
        ("GET", "/api/diff") => {
            if let Err((status, code, msg)) =
                authenticate_http(&head.headers, query, &state.token_registry)
            {
                write_json_error(&mut stream, status, code, msg).await?;
                return Ok(());
            }
            handle_diff_route(&mut stream, query, &state).await?;
        }
        ("POST", "/api/rpc") => {
            if let Err((status, code, msg)) = check_origin_csrf(&head.headers, &state) {
                write_json_error(&mut stream, status, code, msg).await?;
                return Ok(());
            }
            let ct_ok = first_header(&head.headers, "content-type")
                .map(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                })
                .unwrap_or(false);
            if !ct_ok {
                write_json_error(
                    &mut stream,
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "UnsupportedMediaType",
                    "Content-Type must be application/json",
                )
                .await?;
                return Ok(());
            }

            let scope = match authenticate_http(&head.headers, query, &state.token_registry) {
                Ok(s) => s,
                Err((status, code, msg)) => {
                    write_json_error(&mut stream, status, code, msg).await?;
                    return Ok(());
                }
            };

            let body_bytes = match read_body(&mut stream, &head.headers, head.leftover).await {
                Ok(b) => b,
                Err((status, code, msg)) => {
                    write_json_error(&mut stream, status, code, msg).await?;
                    return Ok(());
                }
            };

            let req: ApiRequest = match serde_json::from_slice(&body_bytes) {
                Ok(r) => r,
                Err(e) => {
                    let resp =
                        ApiResponse::err("?", "ValidationError", format!("Invalid JSON: {e}"));
                    write_json_ok(
                        &mut stream,
                        StatusCode::BAD_REQUEST,
                        &serde_json::to_value(resp)?,
                    )
                    .await?;
                    return Ok(());
                }
            };

            let resp = dispatch_request_with_config(
                &req,
                &state.session_mgr,
                &state.account_mgr,
                &state.project_registry,
                &state.interaction_hub,
                &state.policy_engine,
                Some(scope),
                &state.notification_config,
            )
            .await;

            let http_status = if !resp.ok
                && resp.error.as_ref().map(|e| e.code.as_str()) == Some("PermissionDenied")
            {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            };
            write_json_ok(&mut stream, http_status, &serde_json::to_value(resp)?).await?;
        }
        ("GET", "/ws") => {
            if let Err((status, code, msg)) = check_origin_csrf(&head.headers, &state) {
                write_json_error(&mut stream, status, code, msg).await?;
                return Ok(());
            }
            handle_ws_upgrade(stream, head, state).await?;
        }
        _ => {
            write_json_error(
                &mut stream,
                StatusCode::NOT_FOUND,
                "NotFound",
                "Route not found",
            )
            .await?;
        }
    }

    Ok(())
}

async fn build_overview(state: &WebState) -> serde_json::Value {
    let sessions = state.session_mgr.list().await.unwrap_or_default();
    let recent_events = state
        .session_mgr
        .query_events(None, Some(100))
        .await
        .unwrap_or_default();
    let accounts = state
        .account_mgr
        .as_ref()
        .map(|h| {
            h.lock()
                .list(None, &[])
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let (projects, workspaces) = state
        .project_registry
        .as_ref()
        .map(|h| {
            let reg = h.lock();
            let projects: Vec<_> = reg.list().into_iter().cloned().collect();
            let mut workspaces = Vec::new();
            for p in &projects {
                workspaces.extend(reg.workspaces_for(&p.id).into_iter().cloned());
            }
            (projects, workspaces)
        })
        .unwrap_or_default();
    let pending_interactions = state
        .interaction_hub
        .as_ref()
        .map(|h| {
            h.lock()
                .list_pending(None)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let presets = tokio::task::spawn_blocking(PresetStore::load_default)
        .await
        .ok()
        .and_then(|res| res.ok())
        .map(|s| s.list().to_vec())
        .unwrap_or_default();

    json!({
        "sessions": sessions,
        "accounts": accounts,
        "projects": projects,
        "workspaces": workspaces,
        "presets": presets,
        "pending_interactions": pending_interactions,
        "recent_events": recent_events,
    })
}

async fn handle_diff_route(
    stream: &mut TcpStream,
    query: Option<&str>,
    state: &WebState,
) -> Result<()> {
    let session_id = query.and_then(|q| {
        form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "session_id")
            .map(|(_, v)| v.trim().to_string())
            .filter(|s| !s.is_empty())
    });

    let Some(sid) = session_id else {
        write_json_error(
            stream,
            StatusCode::BAD_REQUEST,
            "ValidationError",
            "Missing required query parameter: session_id",
        )
        .await?;
        return Ok(());
    };

    let Some(session) = state.session_mgr.get(Id::from(sid.as_str())).await? else {
        write_json_error(
            stream,
            StatusCode::NOT_FOUND,
            "NotFound",
            "Session not found",
        )
        .await?;
        return Ok(());
    };

    let resolved_ws: Option<String> = {
        let mut from_reg = None;
        if let Some(ref reg_h) = state.project_registry {
            let reg = reg_h.lock();
            if let Some(ref wid) = session.workspace_id {
                from_reg = reg.get_workspace(wid).map(|w| w.path.clone());
            }
            if from_reg.is_none() {
                if let Some(ref pid) = session.project_id {
                    from_reg = reg.get(pid).map(|p| p.repo_path.clone());
                }
            }
        }
        from_reg
            .or_else(|| session.launch.as_ref().and_then(|l| l.working_dir.clone()))
            .filter(|s| !s.trim().is_empty())
    };

    let Some(ws_str) = resolved_ws else {
        write_json_error(
            stream,
            StatusCode::NOT_FOUND,
            "NotFound",
            "Session has no associated workspace directory",
        )
        .await?;
        return Ok(());
    };

    let home = crate::platform::paths::home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    let ws_path = crate::agy_launch::resolve_dir_input(&ws_str, &cwd, &home);
    let is_dir = tokio::fs::metadata(&ws_path)
        .await
        .is_ok_and(|m| m.is_dir());
    if !is_dir {
        write_json_error(
            stream,
            StatusCode::NOT_FOUND,
            "NotFound",
            "Resolved workspace directory does not exist",
        )
        .await?;
        return Ok(());
    }

    let canonical_ws = tokio::fs::canonicalize(&ws_path)
        .await
        .unwrap_or_else(|_| ws_path.clone());

    let branch = run_git(&canonical_ws, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let status_out = run_git(&canonical_ws, &["status", "--short"]).await;
    let is_git_repo = status_out.is_ok();
    let status = status_out.unwrap_or_default();

    let raw_diff = if is_git_repo {
        run_git(&canonical_ws, &["diff"]).await.unwrap_or_default()
    } else {
        String::new()
    };

    let (diff, truncated) = truncate_utf8_bytes(&raw_diff, MAX_DIFF_BYTES);

    write_json_ok(
        stream,
        StatusCode::OK,
        &json!({
            "session_id": sid,
            "workspace_path": canonical_ws.display().to_string(),
            "branch": branch,
            "status": status,
            "diff": diff,
            "truncated": truncated,
            "is_git_repo": is_git_repo,
        }),
    )
    .await
}

async fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let fut = tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output();
    let output = tokio::time::timeout(Duration::from_secs(5), fut).await??;
    if !output.status.success() {
        anyhow::bail!(
            "git {} exited with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_string();
    out.push_str("\n... [diff truncated at 512 KB]\n");
    (out, true)
}

async fn handle_ws_upgrade(
    mut stream: TcpStream,
    head: ParsedHttpHead,
    state: Arc<WebState>,
) -> Result<()> {
    let query = head.target.split_once('?').map(|(_, q)| q);
    let upgrade_ws = first_header(&head.headers, "upgrade")
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    let Some(ws_key) = first_header(&head.headers, "sec-websocket-key") else {
        write_json_error(
            &mut stream,
            StatusCode::BAD_REQUEST,
            "ValidationError",
            "Missing Sec-WebSocket-Key header",
        )
        .await?;
        return Ok(());
    };
    if !upgrade_ws {
        write_json_error(
            &mut stream,
            StatusCode::BAD_REQUEST,
            "ValidationError",
            "Missing Upgrade: websocket header",
        )
        .await?;
        return Ok(());
    }

    let mut current_scope: Option<TokenScope> = if state.token_registry.is_empty() {
        Some(TokenScope::Admin)
    } else if let Some(tok) = extract_bearer_or_query_token(&head.headers, query) {
        match state.token_registry.validate(&tok) {
            Some(scope) => Some(scope),
            None => {
                write_json_error(
                    &mut stream,
                    StatusCode::UNAUTHORIZED,
                    "Unauthorized",
                    "Invalid authorization token",
                )
                .await?;
                return Ok(());
            }
        }
    } else {
        None
    };

    let accept_key = derive_accept_key(ws_key.as_bytes());
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept_key}\r\n\r\n"
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;

    let prefixed = PrefixedStream::new(head.leftover, stream);
    let ws_stream = WebSocketStream::from_raw_socket(prefixed, Role::Server, None).await;
    let (mut ws_sink, mut ws_rx) = ws_stream.split();

    let mut sub_rx: Option<broadcast::Receiver<AgentEvent>> = None;
    let mut current_filter: Option<SubscriptionFilter> = None;
    let mut replay_watermark: Option<u64> = None;

    'ws_loop: loop {
        tokio::select! {
            event = crate::ws::next_subscribed_event(&mut sub_rx, &mut current_filter) => {
                if replay_watermark.is_some_and(|w| event.seq <= w) {
                    continue;
                }
                if let Some(filter) = &current_filter {
                    if filter.matches(&event) {
                        let text = serde_json::to_string(&json!({"v": 1, "event": event}))?;
                        if ws_sink.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                }
            }

            msg_opt = ws_rx.next() => {
                let msg = match msg_opt {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        debug!("Web Companion WS read error: {e}");
                        break;
                    }
                    None => break,
                };

                match msg {
                    Message::Text(text) => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let req: ApiRequest = match serde_json::from_str(&text) {
                            Ok(r) => r,
                            Err(e) => {
                                let resp = ApiResponse::err("?", "ValidationError", format!("Invalid JSON: {e}"));
                                let line = serde_json::to_string(&resp)?;
                                let _ = ws_sink.send(Message::Text(line)).await;
                                continue;
                            }
                        };

                        if req.v != 1 {
                            let resp = ApiResponse::err(
                                &req.id,
                                "VersionMismatch",
                                format!("Unsupported schema version: {}", req.v),
                            );
                            let line = serde_json::to_string(&resp)?;
                            let _ = ws_sink.send(Message::Text(line)).await;
                            continue;
                        }

                        if req.cmd == "auth" || req.cmd == "authenticate" {
                            if state.token_registry.is_empty() {
                                current_scope = Some(TokenScope::Admin);
                                let resp = ApiResponse::ok(&req.id, json!({ "scope": TokenScope::Admin }));
                                let line = serde_json::to_string(&resp)?;
                                let _ = ws_sink.send(Message::Text(line)).await;
                            } else {
                                let token = req.params["token"].as_str().unwrap_or("").trim();
                                match state.token_registry.validate(token) {
                                    Some(scope) => {
                                        current_scope = Some(scope);
                                        let resp = ApiResponse::ok(&req.id, json!({ "scope": scope }));
                                        let line = serde_json::to_string(&resp)?;
                                        let _ = ws_sink.send(Message::Text(line)).await;
                                    }
                                    None => {
                                        current_scope = None;
                                        let resp = ApiResponse::err(&req.id, "Unauthorized", "Invalid authentication token");
                                        let line = serde_json::to_string(&resp)?;
                                        let _ = ws_sink.send(Message::Text(line)).await;
                                    }
                                }
                            }
                            continue;
                        }

                        if current_scope.is_none() {
                            let resp = ApiResponse::err(&req.id, "Unauthorized", "Authentication required");
                            let line = serde_json::to_string(&resp)?;
                            let _ = ws_sink.send(Message::Text(line)).await;
                            continue;
                        }

                        if req.cmd == "events.subscribe" {
                            let filter: SubscriptionFilter = if let Some(f) = req.params.get("filter") {
                                serde_json::from_value(f.clone()).unwrap_or_default()
                            } else {
                                serde_json::from_value(req.params.clone()).unwrap_or_default()
                            };

                            let (rx, replay, watermark) = crate::ipc::subscribe_with_catchup(
                                &state.session_mgr,
                                &state.event_tx,
                                &filter,
                            )
                            .await;

                            let ok_resp = ApiResponse::ok(&req.id, json!({}));
                            let resp_line = serde_json::to_string(&ok_resp)?;
                            if ws_sink.send(Message::Text(resp_line)).await.is_err() {
                                break 'ws_loop;
                            }

                            for event in replay {
                                let text = serde_json::to_string(&json!({"v": 1, "event": event}))?;
                                if ws_sink.send(Message::Text(text)).await.is_err() {
                                    break 'ws_loop;
                                }
                            }

                            sub_rx = Some(rx);
                            current_filter = Some(filter);
                            replay_watermark = watermark;
                            continue;
                        }

                        if req.cmd == "events.unsubscribe" {
                            sub_rx = None;
                            current_filter = None;
                            replay_watermark = None;
                            let ok_resp = ApiResponse::ok(&req.id, json!({}));
                            let resp_line = serde_json::to_string(&ok_resp)?;
                            let _ = ws_sink.send(Message::Text(resp_line)).await;
                            continue;
                        }

                        let resp = dispatch_request_with_config(
                            &req,
                            &state.session_mgr,
                            &state.account_mgr,
                            &state.project_registry,
                            &state.interaction_hub,
                            &state.policy_engine,
                            current_scope,
                            &state.notification_config,
                        )
                        .await;

                        let line = serde_json::to_string(&resp)?;
                        if ws_sink.send(Message::Text(line)).await.is_err() {
                            break;
                        }
                    }
                    Message::Ping(data) => {
                        if ws_sink.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_host_validation() {
        assert!(is_loopback_host("127.0.0.1:4243", 4243));
        assert!(is_loopback_host("localhost:4243", 4243));
        assert!(is_loopback_host("[::1]:4243", 4243));
        assert!(is_loopback_host("LOCALHOST:4243", 4243));
        assert!(is_loopback_host("127.0.0.1", 80));
        assert!(is_loopback_host("localhost", 80));
        assert!(is_loopback_host("[::1]", 80));

        assert!(!is_loopback_host("127.0.0.1", 4243));
        assert!(!is_loopback_host("127.0.0.1:9999", 4243));
        assert!(!is_loopback_host("evil.com:4243", 4243));
        assert!(!is_loopback_host("0.0.0.0:4243", 4243));
        assert!(!is_loopback_host("localhost.evil.com:4243", 4243));
        assert!(!is_loopback_host("", 4243));
    }

    #[test]
    fn origin_validation() {
        assert!(is_allowed_origin("http://127.0.0.1:4243", 4243));
        assert!(is_allowed_origin("http://localhost:4243", 4243));
        assert!(is_allowed_origin("http://[::1]:4243", 4243));
        assert!(is_allowed_origin("http://localhost", 80));

        assert!(!is_allowed_origin("http://evil.com", 4243));
        assert!(!is_allowed_origin("http://evil.com:4243", 4243));
        assert!(!is_allowed_origin("http://127.0.0.1:9999", 4243));
        assert!(!is_allowed_origin("https://localhost:4243", 4243));
        assert!(!is_allowed_origin("null", 4243));
    }

    #[test]
    fn truncate_utf8_respects_boundaries() {
        let s = "a".repeat(10) + "🦀" + &"b".repeat(10);
        let (t, flag) = truncate_utf8_bytes(&s, 12);
        assert!(flag);
        assert!(t.starts_with(&"a".repeat(10)));
        assert!(t.contains("truncated at 512 KB"));
    }

    #[tokio::test]
    async fn read_body_rejects_chunked_transfer_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let _sock = TcpStream::connect(addr).await.unwrap();
        });
        let (mut server_stream, _) = listener.accept().await.unwrap();
        let headers = vec![("transfer-encoding".into(), "chunked".into())];
        let err = read_body(&mut server_stream, &headers, Vec::new())
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_IMPLEMENTED);
        client.await.unwrap();
    }
}
