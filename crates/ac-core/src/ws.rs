//! Loopback token-protected WebSocket server (Phase 7 / ADR-009).
//!
//! Provides the Control API v1 over WebSocket for external tools (e.g. AgentDesk, AgentMesh).
//! Enforces token authentication and scopes (`read` vs `write`/`admin`).

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, RwLock},
};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::broadcast,
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        Message,
    },
};
use tracing::{debug, error, info};

use crate::{
    account_manager::AccountManagerHandle,
    interaction_hub::InteractionHubHandle,
    ipc::dispatch_request_with_config,
    notifications::NotificationConfig,
    policy_engine::PolicyEngineHandle,
    project_registry::ProjectRegistryHandle,
    session::manager::SessionManagerHandle,
    types::{AgentEvent, ApiRequest, ApiResponse, SubscriptionFilter, TokenScope},
};

/// Thread-safe registry of valid authentication tokens and their assigned scopes.
#[derive(Clone, Default)]
pub struct TokenRegistry {
    tokens: Arc<RwLock<HashMap<String, TokenScope>>>,
}

impl TokenRegistry {
    /// Create an empty token registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder helper to register a token with a scope.
    pub fn with_token(self, token: impl Into<String>, scope: TokenScope) -> Self {
        self.insert(token, scope);
        self
    }

    /// Insert or replace a token mapping (trims whitespace; ignores empty tokens).
    pub fn insert(&self, token: impl Into<String>, scope: TokenScope) {
        let tok = token.into();
        let trimmed = tok.trim();
        if trimmed.is_empty() {
            return;
        }
        crate::write_or_recover(&self.tokens, "TokenRegistry").insert(trimmed.to_string(), scope);
    }

    /// Populate tokens from `ws_auth_token_path` file contents, rejecting unknown scopes
    /// and empty tokens instead of escalating typos to `Admin`.
    pub fn load_token_file_str(&self, content: &str) {
        for (idx, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((tok, scope_str)) = line.split_once(':') {
                let tok = tok.trim();
                if tok.is_empty() {
                    tracing::warn!(
                        "Ignoring empty token on line {} of ws_auth_token_path",
                        idx + 1
                    );
                    continue;
                }
                let scope = match scope_str.trim().to_ascii_lowercase().as_str() {
                    "read" => TokenScope::Read,
                    "write" => TokenScope::Write,
                    "admin" => TokenScope::Admin,
                    unknown => {
                        tracing::warn!(
                            "Ignoring token on line {} of ws_auth_token_path with unknown scope '{}'",
                            idx + 1,
                            unknown
                        );
                        continue;
                    }
                };
                self.insert(tok, scope);
            } else {
                self.insert(line, TokenScope::Admin);
            }
        }
    }

    /// Validate a token, returning its scope if valid (rejects empty/whitespace tokens).
    pub fn validate(&self, token: &str) -> Option<TokenScope> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        crate::read_or_recover(&self.tokens, "TokenRegistry")
            .get(trimmed)
            .copied()
    }

    /// Number of registered tokens.
    pub fn len(&self) -> usize {
        crate::read_or_recover(&self.tokens, "TokenRegistry").len()
    }

    /// Returns true if no tokens are configured.
    pub fn is_empty(&self) -> bool {
        crate::read_or_recover(&self.tokens, "TokenRegistry").is_empty()
    }
}

/// WebSocket server for Control API v1 external integrations.
pub struct WsServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
    token_registry: TokenRegistry,
}

impl WsServer {
    /// Bind to a TCP address (e.g. `127.0.0.1:4242` or `127.0.0.1:0`).
    pub async fn bind(
        addr: &str,
        session_mgr: SessionManagerHandle,
        event_tx: broadcast::Sender<AgentEvent>,
        token_registry: TokenRegistry,
    ) -> Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        info!("WebSocket server listening on ws://{}", local_addr);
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

    pub fn with_interaction_hub(mut self, h: InteractionHubHandle) -> Self {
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

    /// Returns the local bound socket address.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }

    /// Run the WebSocket connection accept loop.
    pub async fn run(self) {
        let server_port = self.local_addr.port();
        let require_loopback_host = self.local_addr.ip().is_loopback();
        loop {
            match self.listener.accept().await {
                Ok((stream, peer_addr)) => {
                    debug!("WebSocket: incoming connection from {}", peer_addr);
                    let mgr = self.session_mgr.clone();
                    let evt_tx = self.event_tx.clone();
                    let acct_mgr = self.account_mgr.clone();
                    let proj_reg = self.project_registry.clone();
                    let hub = self.interaction_hub.clone();
                    let policy = self.policy_engine.clone();
                    let notif = self.notification_config.clone();
                    let registry = self.token_registry.clone();

                    tokio::spawn(async move {
                        if let Err(e) = handle_ws_connection(
                            stream,
                            server_port,
                            require_loopback_host,
                            mgr,
                            acct_mgr,
                            proj_reg,
                            hub,
                            policy,
                            notif,
                            evt_tx,
                            registry,
                        )
                        .await
                        {
                            debug!("WebSocket connection closed ({peer_addr}): {e}");
                        }
                    });
                }
                Err(e) => {
                    if crate::is_transient_accept_error(&e) {
                        tracing::warn!("WebSocket transient accept error: {e}; retrying");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                    error!("WebSocket fatal accept error: {e}");
                    break;
                }
            }
        }
    }
}

/// Await the next event from an optional broadcast subscription, clearing the
/// subscription on channel closure so callers never spin on `RecvError::Closed`.
pub(crate) async fn next_subscribed_event(
    sub_rx: &mut Option<broadcast::Receiver<AgentEvent>>,
    current_filter: &mut Option<SubscriptionFilter>,
) -> AgentEvent {
    loop {
        let Some(rx) = sub_rx.as_mut() else {
            return std::future::pending().await;
        };
        match rx.recv().await {
            Ok(event) => return event,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("WebSocket subscriber lagged by {n} events");
            }
            Err(broadcast::error::RecvError::Closed) => {
                *sub_rx = None;
                *current_filter = None;
                return std::future::pending().await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_connection(
    stream: TcpStream,
    server_port: u16,
    require_loopback_host: bool,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
    token_registry: TokenRegistry,
) -> Result<()> {
    let auth_scope_cell = Arc::new(std::sync::Mutex::new(None));
    let cell_clone = auth_scope_cell.clone();
    let reg_clone = token_registry.clone();

    // Accept WebSocket handshake with timeout + Host/Origin CSRF checks and token extraction
    #[allow(clippy::result_large_err)]
    let handshake = accept_hdr_async(stream, move |req: &Request, resp: Response| {
        // 0a. Validate Host header against loopback when bound to loopback
        let hosts: Vec<&str> = req
            .headers()
            .get_all("host")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if hosts.len() != 1 {
            let mut err = ErrorResponse::new(Some("Missing or duplicate Host header".into()));
            *err.status_mut() = StatusCode::FORBIDDEN;
            return Err(err);
        }
        if require_loopback_host && !crate::web::is_loopback_host(hosts[0], server_port) {
            let mut err = ErrorResponse::new(Some("Non-loopback Host header rejected".into()));
            *err.status_mut() = StatusCode::FORBIDDEN;
            return Err(err);
        }

        // 0b. Reject cross-origin browser WebSocket handshakes (CSWSH defense)
        for origin_val in req.headers().get_all("origin") {
            let origin_ok = origin_val.to_str().ok().is_some_and(|origin| {
                !reg_clone.is_empty() && crate::web::is_allowed_origin(origin, server_port)
            });
            if !origin_ok {
                let mut err =
                    ErrorResponse::new(Some("Cross-origin WebSocket request rejected".into()));
                *err.status_mut() = StatusCode::FORBIDDEN;
                return Err(err);
            }
        }

        // 1. Check Authorization: Bearer <token>
        if let Some(auth_hdr) = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
        {
            if let Some(token) = auth_hdr
                .strip_prefix("Bearer ")
                .or_else(|| auth_hdr.strip_prefix("bearer "))
            {
                match reg_clone.validate(token.trim()) {
                    Some(scope) => {
                        *crate::lock_or_recover(&cell_clone, "ws auth_scope") = Some(scope);
                        return Ok(resp);
                    }
                    None => {
                        let mut err =
                            ErrorResponse::new(Some("Invalid authorization token".into()));
                        *err.status_mut() = StatusCode::UNAUTHORIZED;
                        return Err(err);
                    }
                }
            }
        }

        // 2. Check URL-decoded query string: ?token=<token>
        if let Some(query) = req.uri().query() {
            for (k, v) in form_urlencoded::parse(query.as_bytes()) {
                if k == "token" {
                    match reg_clone.validate(v.trim()) {
                        Some(scope) => {
                            *crate::lock_or_recover(&cell_clone, "ws auth_scope") = Some(scope);
                            return Ok(resp);
                        }
                        None => {
                            let mut err =
                                ErrorResponse::new(Some("Invalid authorization token".into()));
                            *err.status_mut() = StatusCode::UNAUTHORIZED;
                            return Err(err);
                        }
                    }
                }
            }
        }

        // Allow handshake to complete; client can authenticate via in-band "auth" command.
        Ok(resp)
    });
    let ws_stream = match tokio::time::timeout(std::time::Duration::from_secs(10), handshake).await
    {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => {
            debug!("WebSocket handshake rejected or failed: {e}");
            return Ok(());
        }
        Err(_) => {
            debug!("WebSocket handshake timed out");
            return Ok(());
        }
    };

    let (mut ws_sink, mut ws_rx) = ws_stream.split();

    let mut current_scope = {
        let guard = crate::lock_or_recover(&auth_scope_cell, "ws auth_scope");
        *guard
    };

    let mut sub_rx: Option<broadcast::Receiver<AgentEvent>> = None;
    let mut current_filter: Option<SubscriptionFilter> = None;
    let mut replay_watermark: Option<u64> = None;

    'ws_loop: loop {
        tokio::select! {
            // Forward subscribed events to WebSocket client
            event = next_subscribed_event(&mut sub_rx, &mut current_filter) => {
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

            // Receive messages from WebSocket client
            msg_opt = ws_rx.next() => {
                let msg = match msg_opt {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        debug!("WebSocket read error: {e}");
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

                        // In-band authentication handling
                        if req.cmd == "auth" || req.cmd == "authenticate" {
                            let token = req.params["token"].as_str().unwrap_or("").trim();
                            match token_registry.validate(token) {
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
                            continue;
                        }

                        // Verify that client is authenticated before proceeding
                        if current_scope.is_none() {
                            let resp = ApiResponse::err(&req.id, "Unauthorized", "Authentication required");
                            let line = serde_json::to_string(&resp)?;
                            let _ = ws_sink.send(Message::Text(line)).await;
                            continue;
                        }

                        // Subscription command handling
                        if req.cmd == "events.subscribe" {
                            let filter: SubscriptionFilter = if let Some(f) = req.params.get("filter") {
                                serde_json::from_value(f.clone()).unwrap_or_default()
                            } else {
                                serde_json::from_value(req.params.clone()).unwrap_or_default()
                            };

                            let (rx, replay, watermark) = crate::ipc::subscribe_with_catchup(
                                &session_mgr,
                                &event_tx,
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

                        // Standard request dispatch
                        let resp = dispatch_request_with_config(
                            &req,
                            &session_mgr,
                            &account_mgr,
                            &project_registry,
                            &interaction_hub,
                            &policy_engine,
                            current_scope,
                            &notification_config,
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
    fn token_registry_recovers_after_poison() {
        let registry = TokenRegistry::new().with_token("t1", TokenScope::Read);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = registry.tokens.write().unwrap();
            panic!("simulated write-lock panic");
        }));
        assert_eq!(registry.validate("t1"), Some(TokenScope::Read));
        assert_eq!(registry.len(), 1);
        assert!(!registry.is_empty());
        registry.insert("t2", TokenScope::Admin);
        assert_eq!(registry.validate("t2"), Some(TokenScope::Admin));
    }

    #[tokio::test]
    async fn next_subscribed_event_clears_closed_receiver_without_spinning() {
        let (tx, rx) = broadcast::channel::<AgentEvent>(4);
        drop(tx);
        let mut sub_rx = Some(rx);
        let mut filter = Some(SubscriptionFilter::default());

        let timed = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            next_subscribed_event(&mut sub_rx, &mut filter),
        )
        .await;
        assert!(
            timed.is_err(),
            "closed channel should pend, not return/spin"
        );
        assert!(sub_rx.is_none());
        assert!(filter.is_none());
    }

    #[tokio::test]
    async fn rejects_cross_origin_and_non_loopback_host_with_403() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (tx, _) = broadcast::channel::<AgentEvent>(4);
        let (mgr_tx, _mgr_rx) = tokio::sync::mpsc::channel(4);
        let mgr = SessionManagerHandle::new(mgr_tx);

        let srv = WsServer::bind("127.0.0.1:0", mgr, tx, TokenRegistry::new())
            .await
            .unwrap();
        let addr = srv.local_addr().unwrap();
        tokio::spawn(async move { srv.run().await });

        // 1. Cross-origin handshake -> HTTP 403
        let mut sock = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: https://evil.example\r\n\r\n"
        );
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 1024];
        let n = sock.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.starts_with("HTTP/1.1 403"),
            "expected 403, got: {resp}"
        );

        // 2. Non-loopback Host header -> HTTP 403
        let mut sock2 = TcpStream::connect(addr).await.unwrap();
        let req2 = format!(
            "GET / HTTP/1.1\r\nHost: evil.example:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            addr.port()
        );
        sock2.write_all(req2.as_bytes()).await.unwrap();
        let n2 = sock2.read(&mut buf).await.unwrap();
        let resp2 = String::from_utf8_lossy(&buf[..n2]);
        assert!(
            resp2.starts_with("HTTP/1.1 403"),
            "expected 403, got: {resp2}"
        );
    }

    #[tokio::test]
    async fn empty_token_registry_does_not_grant_admin_scope() {
        let (tx, _) = broadcast::channel::<AgentEvent>(4);
        let (mgr_tx, _mgr_rx) = tokio::sync::mpsc::channel(4);
        let mgr = SessionManagerHandle::new(mgr_tx);

        let srv = WsServer::bind("127.0.0.1:0", mgr, tx, TokenRegistry::new())
            .await
            .unwrap();
        let addr = srv.local_addr().unwrap();
        tokio::spawn(async move { srv.run().await });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let req = json!({
            "v": 1,
            "id": "r1",
            "cmd": "session.run",
            "params": { "task_description": "id", "agent_type": "bash" }
        });
        ws.send(Message::Text(req.to_string())).await.unwrap();
        let msg = ws.next().await.unwrap().unwrap();
        let resp: ApiResponse = serde_json::from_str(&msg.to_string()).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "Unauthorized");
    }

    #[test]
    fn token_registry_trims_tokens_and_rejects_unknown_scopes() {
        let registry = TokenRegistry::new();
        registry.insert("  env-secret\n", TokenScope::Admin);
        registry.insert("   ", TokenScope::Admin);
        assert_eq!(registry.validate("env-secret"), Some(TokenScope::Admin));
        assert_eq!(registry.validate(" env-secret "), Some(TokenScope::Admin));
        assert_eq!(registry.validate(""), None);

        registry.load_token_file_str(
            "# comment\n\
             read-tok:read\n\
             write-tok:write\n\
             admin-tok:admin\n\
             typo-tok:readonly\n\
             :read\n\
             bare-admin-tok\n",
        );
        assert_eq!(registry.validate("read-tok"), Some(TokenScope::Read));
        assert_eq!(registry.validate("write-tok"), Some(TokenScope::Write));
        assert_eq!(registry.validate("admin-tok"), Some(TokenScope::Admin));
        assert_eq!(registry.validate("bare-admin-tok"), Some(TokenScope::Admin));
        // Unknown scope & empty token must be rejected, never escalated to Admin
        assert_eq!(registry.validate("typo-tok"), None);
        assert_eq!(registry.len(), 5);
    }

    #[tokio::test]
    async fn ws_url_decodes_query_token_and_clears_scope_on_failed_reauth() {
        let (tx, _) = broadcast::channel::<AgentEvent>(4);
        let (mgr_tx, _mgr_rx) = tokio::sync::mpsc::channel(4);
        let mgr = SessionManagerHandle::new(mgr_tx);

        let reg = TokenRegistry::new();
        reg.insert("tok+with/special=chars", TokenScope::Read);

        let srv = WsServer::bind("127.0.0.1:0", mgr, tx, reg).await.unwrap();
        let addr = srv.local_addr().unwrap();
        tokio::spawn(async move { srv.run().await });

        // 1. URL-encoded ?token= must decode %2B / %2F / %3D and authenticate.
        let url = format!("ws://{addr}/?token=tok%2Bwith%2Fspecial%3Dchars");
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();

        let status_req = json!({ "v": 1, "id": "s1", "cmd": "daemon.status", "params": {} });
        ws.send(Message::Text(status_req.to_string()))
            .await
            .unwrap();
        let ok_msg = ws.next().await.unwrap().unwrap();
        let ok_resp: ApiResponse = serde_json::from_str(&ok_msg.to_string()).unwrap();
        assert!(ok_resp.ok, "{ok_resp:?}");

        // 2. Failed in-band re-auth must clear prior scope.
        let bad_auth = json!({
            "v": 1,
            "id": "a2",
            "cmd": "auth",
            "params": { "token": "wrong-token" }
        });
        ws.send(Message::Text(bad_auth.to_string())).await.unwrap();
        let auth_msg = ws.next().await.unwrap().unwrap();
        let auth_resp: ApiResponse = serde_json::from_str(&auth_msg.to_string()).unwrap();
        assert!(!auth_resp.ok);
        assert_eq!(auth_resp.error.unwrap().code, "Unauthorized");

        let status_req2 = json!({ "v": 1, "id": "s2", "cmd": "daemon.status", "params": {} });
        ws.send(Message::Text(status_req2.to_string()))
            .await
            .unwrap();
        let denied_msg = ws.next().await.unwrap().unwrap();
        let denied_resp: ApiResponse = serde_json::from_str(&denied_msg.to_string()).unwrap();
        assert!(!denied_resp.ok);
        assert_eq!(denied_resp.error.unwrap().code, "Unauthorized");
    }
}
