//! Control API IPC server — Unix domain socket, JSON request/response.
//!
//! Phase 7 additions: shared `dispatch_request`, `is_mutating_cmd`,
//! `SubscriptionFilter` filtering, and `since_seq` catch-up replay.

use anyhow::{Context, Result};
use serde_json::json;
use std::path::Path;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::broadcast,
};
use tracing::{debug, error, info, warn};

use crate::{
    account_manager::AccountManagerHandle,
    interaction_hub::InteractionHubHandle,
    policy_engine::PolicyEngineHandle,
    project_registry::ProjectRegistryHandle,
    session::manager::SessionManagerHandle,
    types::{
        Account, AgentEvent, ApiRequest, ApiResponse, Id, InteractionState, Policy,
        PolicyCondition, PolicyDecision, PolicyScope, Project, SubscriptionFilter, TokenScope,
        WorkspacePolicy,
    },
};

pub struct IpcServer {
    listener: UnixListener,
    socket_path: std::path::PathBuf,
    socket_identity: (u64, u64),
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    event_tx: broadcast::Sender<AgentEvent>,
}

impl IpcServer {
    pub fn bind(
        socket_path: &Path,
        session_mgr: SessionManagerHandle,
        event_tx: broadcast::Sender<AgentEvent>,
    ) -> Result<Self> {
        if socket_path.exists() {
            // Never unlink a live daemon's socket. Doing so lets a second
            // daemon steal the pathname while the first still owns the bound
            // listener, leaving clients unable to reach either instance.
            if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
                anyhow::bail!(
                    "AgentControll daemon is already listening on {}",
                    socket_path.display()
                );
            }
            std::fs::remove_file(socket_path)
                .with_context(|| format!("removing stale IPC socket {}", socket_path.display()))?;
        }
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(socket_path)?;
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(socket_path)?;
        let socket_identity = (metadata.dev(), metadata.ino());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
        }
        info!("IPC server listening on {}", socket_path.display());
        Ok(Self {
            listener,
            socket_path: socket_path.to_path_buf(),
            socket_identity,
            session_mgr,
            account_mgr: None,
            project_registry: None,
            interaction_hub: None,
            policy_engine: None,
            event_tx,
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

    pub async fn run(self) {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    debug!("IPC: new client connected");
                    let mgr = self.session_mgr.clone();
                    let evt_tx = self.event_tx.clone();
                    let acct_mgr = self.account_mgr.clone();
                    let proj_reg = self.project_registry.clone();
                    let hub = self.interaction_hub.clone();
                    let policy = self.policy_engine.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            handle_connection(stream, mgr, acct_mgr, proj_reg, hub, policy, evt_tx)
                                .await
                        {
                            warn!("IPC connection error: {e}");
                        }
                    });
                }
                Err(e) => {
                    error!("IPC accept error: {e}");
                    break;
                }
            }
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        // Remove only the socket path this listener created. A different
        // daemon may have replaced it after this listener shut down.
        if std::fs::metadata(&self.socket_path)
            .map(|metadata| (metadata.dev(), metadata.ino()) == self.socket_identity)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

/// Returns true if `cmd` mutates daemon state and requires write authorization.
pub fn is_mutating_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "session.create"
            | "session.start"
            | "session.create_and_start"
            | "session.run"
            | "session.pause"
            | "session.resume"
            | "session.stop"
            | "session.remove"
            | "session.delete"
            | "session.steer"
            | "session.input"
            | "session.resize"
            | "session.select_account"
            | "session.switch_account"
            | "session.handoff"
            | "account.register"
            | "account.disable"
            | "account.enable"
            | "account.remove"
            | "account.switch"
            | "project.register"
            | "project.remove"
            | "interaction.reply"
            | "interaction.resolve"
            | "interaction.dismiss"
            | "policy.upsert"
            | "policy.create"
            | "policy.update"
            | "policy.remove"
            | "policy.delete"
            | "conversation.share"
            | "conversation.copy"
            | "conversation.import"
    )
}

/// Optional `launch` options of `session.create`. Unknown fields or values are
/// rejected rather than silently mapped to some other permission mode.
fn parse_launch(
    params: &serde_json::Value,
) -> Result<Option<crate::agy_launch::AgyLaunchOptions>, String> {
    let mut launch: Option<crate::agy_launch::AgyLaunchOptions> = match params.get("launch") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("invalid launch options: {e}"))?,
    };
    let r = params
        .get("rows")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16);
    let c = params
        .get("cols")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16);
    if r.is_some() || c.is_some() {
        let mut l = launch.unwrap_or_default();
        if l.initial_rows.is_none() {
            l.initial_rows = r;
        }
        if l.initial_cols.is_none() {
            l.initial_cols = c;
        }
        launch = Some(l);
    }

    let conv = params
        .get("conversation_id")
        .filter(|v| !v.is_null())
        .or_else(|| params.get("conversation").filter(|v| !v.is_null()))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if let Some(cid) = conv {
        let mut l = launch.unwrap_or_default();
        if l.conversation_id.is_none() {
            l.conversation_id = Some(cid.to_string());
        }
        launch = Some(l);
    }

    let cwd = params
        .get("working_dir")
        .filter(|v| !v.is_null())
        .or_else(|| params.get("working_directory").filter(|v| !v.is_null()))
        .or_else(|| params.get("cwd").filter(|v| !v.is_null()))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if let Some(dir) = cwd {
        let mut l = launch.unwrap_or_default();
        if l.working_dir.is_none() {
            l.working_dir = Some(dir.to_string());
        }
        launch = Some(l);
    }

    let source_acct = params
        .get("source_account_id")
        .filter(|v| !v.is_null())
        .or_else(|| params.get("source_account").filter(|v| !v.is_null()))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if let Some(sa) = source_acct {
        let mut l = launch.unwrap_or_default();
        if l.source_account_id.is_none() {
            l.source_account_id = Some(Id::from(sa));
        }
        launch = Some(l);
    }

    if let Some(ref l) = launch {
        l.validate()?;
    }

    Ok(launch)
}

/// Unified command dispatcher shared between Unix socket IPC and WebSocket servers.
pub async fn dispatch_request(
    req: &ApiRequest,
    session_mgr: &SessionManagerHandle,
    account_mgr: &Option<AccountManagerHandle>,
    project_registry: &Option<ProjectRegistryHandle>,
    interaction_hub: &Option<InteractionHubHandle>,
    policy_engine: &Option<PolicyEngineHandle>,
    token_scope: Option<TokenScope>,
) -> ApiResponse {
    if req.v != 1 {
        return ApiResponse::err(
            &req.id,
            "VersionMismatch",
            format!("Unsupported schema version: {}", req.v),
        );
    }

    if let Some(scope) = token_scope {
        if !scope.can_write() && is_mutating_cmd(&req.cmd) {
            return ApiResponse::err(
                &req.id,
                "PermissionDenied",
                format!(
                    "Token scope 'read' does not allow mutating command '{}'",
                    req.cmd
                ),
            );
        }
    }

    let family = req.cmd.split('.').next().unwrap_or("");
    match family {
        "session" => handle_session_cmd_with_accounts(req, session_mgr, account_mgr).await,
        "conversation" => handle_conversation_cmd(req, account_mgr),
        "account" => handle_account_cmd(req, account_mgr, session_mgr).await,
        "project" => handle_project_cmd(req, project_registry).await,
        "interaction" => handle_interaction_cmd(req, session_mgr, interaction_hub).await,
        "policy" => handle_policy_cmd(req, policy_engine, interaction_hub).await,
        "audit" => handle_audit_cmd(req, policy_engine, interaction_hub).await,
        "events" => {
            if req.cmd == "events.query" {
                let sid = req.params["session_id"].as_str().map(Id::from);
                let limit = req.params["limit"].as_u64();
                match session_mgr.query_events(sid, limit).await {
                    Ok(events) => ApiResponse::ok(&req.id, json!({ "events": events })),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                }
            } else if req.cmd == "events.subscribe" {
                ApiResponse::ok(&req.id, json!({}))
            } else {
                ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {}", req.cmd))
            }
        }
        "daemon" => ApiResponse::ok(
            &req.id,
            json!({ "version": env!("CARGO_PKG_VERSION"), "status": "running" }),
        ),
        _ => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {}", req.cmd)),
    }
}

async fn handle_connection(
    stream: UnixStream,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    event_tx: broadcast::Sender<AgentEvent>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let reader = BufReader::new(read_half);
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }

        let req: ApiRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = ApiResponse::err("?", "ValidationError", format!("Invalid JSON: {e}"));
                send_line(&mut write_half, &resp).await?;
                continue;
            }
        };

        if req.v != 1 {
            let resp = ApiResponse::err(
                &req.id,
                "VersionMismatch",
                format!("Unsupported schema version: {}", req.v),
            );
            send_line(&mut write_half, &resp).await?;
            continue;
        }

        if req.cmd == "events.subscribe" {
            let filter: SubscriptionFilter = if let Some(f) = req.params.get("filter") {
                serde_json::from_value(f.clone()).unwrap_or_default()
            } else {
                serde_json::from_value(req.params.clone()).unwrap_or_default()
            };

            // Acknowledge subscription
            send_line(&mut write_half, &ApiResponse::ok(&req.id, json!({}))).await?;

            // Historical catch-up replay if since_seq is provided
            if let Some(since) = filter.since_seq {
                if let Ok(historical) = session_mgr
                    .query_events_since(since, filter.session_id.clone(), None)
                    .await
                {
                    for event in historical {
                        if filter.matches(&event) {
                            let line = serde_json::to_string(&json!({"v": 1, "event": event}))?;
                            if write_half
                                .write_all(format!("{line}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                return Ok(());
                            }
                        }
                    }
                }
            }

            // Live event streaming loop
            let mut rx = event_tx.subscribe();
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if filter.matches(&event) {
                            let line = serde_json::to_string(&json!({"v": 1, "event": event}))?;
                            if write_half
                                .write_all(format!("{line}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("IPC subscriber lagged by {n} events");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            return Ok(());
        }

        let resp = dispatch_request(
            &req,
            &session_mgr,
            &account_mgr,
            &project_registry,
            &interaction_hub,
            &policy_engine,
            None,
        )
        .await;

        send_line(&mut write_half, &resp).await?;
    }
    Ok(())
}

// ── Session commands ──────────────────────────────────────────────────────────

pub async fn handle_session_cmd(req: &ApiRequest, mgr: &SessionManagerHandle) -> ApiResponse {
    handle_session_cmd_with_accounts(req, mgr, &None).await
}

async fn handle_session_cmd_with_accounts(
    req: &ApiRequest,
    mgr: &SessionManagerHandle,
    account_mgr: &Option<AccountManagerHandle>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "session.create" => {
            let task = req.params["task_description"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let agent_type = req.params["agent_type"]
                .as_str()
                .unwrap_or("agy")
                .to_owned();
            let project_id = req.params["project_id"].as_str().map(Id::from);
            let account_id = req.params["account_id"].as_str().map(Id::from);
            let launch = match parse_launch(&req.params) {
                Ok(l) => l,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e),
            };
            match mgr
                .create_with_launch(task, agent_type, project_id, account_id, launch)
                .await
            {
                Ok(id) => ApiResponse::ok(&req.id, json!({"session_id": id})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.start" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.start(sid).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.create_and_start" | "session.run" => {
            let task = req.params["task_description"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let agent_type = req.params["agent_type"]
                .as_str()
                .unwrap_or("agy")
                .to_owned();
            let project_id = req.params["project_id"].as_str().map(Id::from);
            let account_id = req.params["account_id"].as_str().map(Id::from);
            let launch = match parse_launch(&req.params) {
                Ok(l) => l,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e),
            };
            let id = match mgr
                .create_with_launch(task, agent_type, project_id, account_id, launch)
                .await
            {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            };
            match mgr.start(id.clone()).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({"session_id": id})),
                Err(e) => {
                    if let Err(rm_err) = mgr.remove(id.clone()).await {
                        tracing::warn!(
                            "session.run: failed to clean up session {} after start failure: {}",
                            id,
                            rm_err
                        );
                    }
                    ApiResponse::err(&req.id, "InvalidState", e.to_string())
                }
            }
        }
        "session.pause" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.pause(sid).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.resume" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.resume(sid).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.stop" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let reason = req.params["reason"].as_str().map(|s| s.to_owned());
            match mgr.stop(sid, reason).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.remove" | "session.delete" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.remove(sid).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.list" => match mgr.list().await {
            Ok(sessions) => ApiResponse::ok(&req.id, json!({"sessions": sessions})),
            Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
        },
        "session.discover" => {
            match crate::agy_discovery::discover_all_conversations(None, None) {
                Ok(mut conversations) => {
                    enrich_conversation_labels(&mut conversations, account_mgr);
                    ApiResponse::ok(&req.id, json!({ "conversations": conversations }))
                }
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "session.get" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.get(sid).await {
                Ok(Some(s)) => match serde_json::to_value(&s) {
                    Ok(v) => ApiResponse::ok(&req.id, v),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                },
                Ok(None) => ApiResponse::err(&req.id, "NotFound", "Session not found"),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "session.steer" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let message = req.params["message"].as_str().unwrap_or("").to_owned();
            match mgr.steer(sid, message).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.input" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let data = req.params["data"].as_str().unwrap_or("").to_owned();
            match mgr.input(sid, data).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.resize" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let rows = req.params["rows"].as_u64().unwrap_or(24) as u16;
            let cols = req.params["cols"].as_u64().unwrap_or(80) as u16;
            match mgr.resize(sid, rows, cols).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "session.select_account" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let aid = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.select_account(sid, aid).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.switch_account" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let target_aid = match get_id(&req.params, "target_account_id")
                .or_else(|_| get_id(&req.params, "account_id"))
            {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.switch_account(sid, target_aid).await {
                Ok(active_id) => ApiResponse::ok(
                    &req.id,
                    json!({
                        "active_session_id": active_id,
                        "session_id": active_id,
                    }),
                ),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.snapshot" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.snapshot(sid).await {
                Ok(snapshot) => ApiResponse::ok(
                    &req.id,
                    json!({
                        "snapshot": snapshot,
                    }),
                ),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.handoff" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let target_aid = req.params["target_account_id"]
                .as_str()
                .map(Id::from)
                .or_else(|| req.params["account_id"].as_str().map(Id::from));
            match mgr.handoff(sid, target_aid).await {
                Ok(successor_id) => ApiResponse::ok(
                    &req.id,
                    json!({
                        "successor_session_id": successor_id,
                        "session_id": successor_id,
                    }),
                ),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

// ── Account commands ──────────────────────────────────────────────────────────

pub async fn handle_account_cmd(
    req: &ApiRequest,
    mgr_opt: &Option<AccountManagerHandle>,
    session_mgr: &SessionManagerHandle,
) -> ApiResponse {
    let mgr_handle = match mgr_opt {
        Some(h) => h,
        None => return ApiResponse::err(&req.id, "InternalError", "Account manager not available"),
    };

    if req.cmd == "account.switch" {
        let sid = match get_id(&req.params, "session_id") {
            Ok(id) => id,
            Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
        };
        let target_aid = match get_id(&req.params, "target_account_id")
            .or_else(|_| get_id(&req.params, "account_id"))
        {
            Ok(id) => id,
            Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
        };
        return match session_mgr.switch_account(sid, target_aid).await {
            Ok(active_id) => ApiResponse::ok(
                &req.id,
                json!({"active_session_id": active_id, "session_id": active_id}),
            ),
            Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
        };
    }

    match req.cmd.as_str() {
        "account.register" => {
            let label = req.params["label"].as_str().unwrap_or("").to_owned();
            let provider = req.params["provider"].as_str().unwrap_or("").to_owned();
            let agent_types: Vec<String> = req.params["agent_types"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let credential_ref = req.params["credential_ref"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let concurrency_cap = req.params["concurrency_cap"].as_u64().unwrap_or(2) as u8;
            let tags: Vec<String> = req.params["tags"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if provider == crate::agy_auth::PROVIDER {
                if let Err(e) = crate::agy_auth::validate_credential(&credential_ref, &label) {
                    return ApiResponse::err(&req.id, "InvalidCredential", e.to_string());
                }
            }
            let account = Account::new(
                label,
                provider,
                agent_types,
                credential_ref,
                concurrency_cap,
                tags,
            );
            match mgr_handle.0.lock().unwrap().register(account) {
                Ok(id) => ApiResponse::ok(&req.id, json!({"account_id": id})),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "account.list" => {
            let list: Vec<_> = {
                let mgr = mgr_handle.0.lock().unwrap();
                mgr.list(None, &[]).into_iter().cloned().collect()
            };
            ApiResponse::ok(&req.id, json!({"accounts": list}))
        }
        "account.availability" | "account.query_availability" => {
            let agent_type = req.params["agent_type"].as_str();
            let tags: Vec<String> = req.params["tags"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let list = {
                let mgr = mgr_handle.0.lock().unwrap();
                mgr.query_availability(agent_type, &tags)
            };
            ApiResponse::ok(&req.id, json!({"accounts": list}))
        }
        "account.get" => {
            let aid = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = {
                let mgr = mgr_handle.0.lock().unwrap();
                mgr.get(&aid).and_then(|a| serde_json::to_value(a).ok())
            };
            match result {
                Some(v) => ApiResponse::ok(&req.id, v),
                None => ApiResponse::err(&req.id, "NotFound", "Account not found"),
            }
        }
        "account.disable" => {
            let aid = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = mgr_handle.0.lock().unwrap().disable(&aid);
            match result {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "account.enable" => {
            let aid = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = mgr_handle.0.lock().unwrap().enable(&aid);
            match result {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "account.remove" => {
            let aid = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            remove_account(req, mgr_handle, session_mgr, aid).await
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

/// Remove an account safely:
///  1. refuse while any non-terminal session uses it,
///  2. (Antigravity) move credential + profile out of the active locations,
///  3. delete the database record (rolling back step 2 on failure),
///  4. permanently delete the staged data, reporting any cleanup failure.
async fn remove_account(
    req: &ApiRequest,
    mgr_handle: &AccountManagerHandle,
    session_mgr: &SessionManagerHandle,
    aid: Id,
) -> ApiResponse {
    let Some(account) = mgr_handle.0.lock().unwrap().get(&aid).cloned() else {
        return ApiResponse::err(
            &req.id,
            "NotFound",
            format!("Account \"{}\" does not exist.", aid),
        );
    };
    let live = session_mgr
        .list()
        .await
        .map(|v| {
            v.iter()
                .filter(|s| s.account_id.as_ref() == Some(&aid) && !s.state.is_terminal())
                .count()
        })
        .unwrap_or(0);
    let active = live.max(account.active_session_count as usize);
    if active > 0 {
        return ApiResponse::err(
            &req.id,
            "AccountInUse",
            format!(
                "Cannot remove \"{}\".\n\nActive sessions:\n{}\n\nStop the session first before removing this account.",
                account.label, active
            ),
        );
    }

    let is_agy = account.provider == crate::agy_auth::PROVIDER;
    let mut staging = if is_agy {
        match crate::agy_auth::stage_account_removal(&aid, &account.credential_ref) {
            Ok(s) => Some(s),
            Err(e) => {
                return ApiResponse::err(
                    &req.id,
                    "CleanupFailed",
                    format!("Account \"{}\" was not removed: {e}", account.label),
                )
            }
        }
    } else {
        None
    };

    let result = mgr_handle.0.lock().unwrap().remove(&aid);
    if let Err(e) = result {
        if let Some(s) = staging.as_mut() {
            s.rollback();
        }
        return ApiResponse::err(&req.id, "InvalidState", e.to_string());
    }
    let cleanup_errors = staging.map(|s| s.commit()).unwrap_or_default();
    ApiResponse::ok(
        &req.id,
        json!({ "removed": true, "account_id": aid, "label": account.label, "cleanup_errors": cleanup_errors }),
    )
}

// ── Project commands ──────────────────────────────────────────────────────────

pub async fn handle_project_cmd(
    req: &ApiRequest,
    reg_opt: &Option<ProjectRegistryHandle>,
) -> ApiResponse {
    let reg_handle = match reg_opt {
        Some(h) => h,
        None => {
            return ApiResponse::err(&req.id, "InternalError", "Project registry not available")
        }
    };

    match req.cmd.as_str() {
        "project.register" => {
            let name = req.params["name"].as_str().unwrap_or("").to_owned();
            let repo_path = req.params["repo_path"].as_str().unwrap_or("").to_owned();
            let default_agent_type = req.params["default_agent_type"].as_str().map(String::from);
            let default_account_tags: Vec<String> = req.params["default_account_tags"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let workspace_policy = match req.params["workspace_policy"].as_str() {
                Some("worktree_per_session") => WorkspacePolicy::WorktreePerSession,
                _ => WorkspacePolicy::Shared,
            };
            let project = Project::new(
                name,
                repo_path,
                default_agent_type,
                default_account_tags,
                workspace_policy,
            );
            match reg_handle.0.lock().unwrap().register(project) {
                Ok(id) => ApiResponse::ok(&req.id, json!({"project_id": id})),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "project.list" => {
            let list: Vec<_> = {
                let reg = reg_handle.0.lock().unwrap();
                reg.list().into_iter().cloned().collect()
            };
            ApiResponse::ok(&req.id, json!({"projects": list}))
        }
        "project.get" => {
            let pid = match get_id(&req.params, "project_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = {
                let reg = reg_handle.0.lock().unwrap();
                reg.get(&pid).and_then(|p| serde_json::to_value(p).ok())
            };
            match result {
                Some(v) => ApiResponse::ok(&req.id, v),
                None => ApiResponse::err(&req.id, "NotFound", "Project not found"),
            }
        }
        "project.remove" => {
            let pid = match get_id(&req.params, "project_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = reg_handle.0.lock().unwrap().remove(&pid);
            match result {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, "InvalidState", e.to_string()),
            }
        }
        "project.workspaces" => {
            let pid = match get_id(&req.params, "project_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let list: Vec<_> = {
                let reg = reg_handle.0.lock().unwrap();
                reg.workspaces_for(&pid).into_iter().cloned().collect()
            };
            ApiResponse::ok(&req.id, json!({"workspaces": list}))
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

// ── Interaction commands ────────────────────────────────────────────────────

pub async fn handle_interaction_cmd(
    req: &ApiRequest,
    session_mgr: &SessionManagerHandle,
    hub_opt: &Option<InteractionHubHandle>,
) -> ApiResponse {
    let hub_handle = match hub_opt {
        Some(h) => h,
        None => return ApiResponse::err(&req.id, "InternalError", "Interaction hub not available"),
    };

    match req.cmd.as_str() {
        "interaction.list_pending" => {
            let session_id = req.params["session_id"].as_str().map(Id::from);
            let list = {
                let hub = hub_handle.0.lock().unwrap();
                let pending = hub.list_pending(session_id.as_ref());
                serde_json::to_value(&pending).unwrap_or(json!([]))
            };
            ApiResponse::ok(&req.id, json!({ "interactions": list }))
        }
        "interaction.list" => {
            let session_id = req.params["session_id"].as_str().map(Id::from);
            let state_filter: Option<InteractionState> = req.params["state"]
                .as_str()
                .and_then(|s| serde_json::from_value(json!(s)).ok());
            let list = {
                let hub = hub_handle.0.lock().unwrap();
                let items = hub.list(session_id.as_ref(), state_filter.as_ref());
                serde_json::to_value(&items).unwrap_or(json!([]))
            };
            ApiResponse::ok(&req.id, json!({ "interactions": list }))
        }
        "interaction.get" => {
            let iid = match get_id(&req.params, "interaction_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let found = {
                let hub = hub_handle.0.lock().unwrap();
                hub.get(&iid).cloned()
            };
            match found {
                Some(i) => match serde_json::to_value(i) {
                    Ok(v) => ApiResponse::ok(&req.id, v),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                },
                None => ApiResponse::err(&req.id, "NotFound", "Interaction not found"),
            }
        }
        "interaction.reply" | "interaction.resolve" => {
            let iid = match get_id(&req.params, "interaction_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let decision: Option<PolicyDecision> =
                req.params["decision"].as_str().and_then(|d| match d {
                    "allow" => Some(PolicyDecision::Allow),
                    "deny" => Some(PolicyDecision::Deny),
                    "require_human" => Some(PolicyDecision::RequireHuman),
                    _ => serde_json::from_str(d).ok(),
                });
            let response = req.params["response"].as_str().map(|s| s.to_owned());
            let actor = req.params["actor"].as_str().map(|s| s.to_owned());

            match session_mgr
                .respond_interaction(iid, decision, response, actor)
                .await
            {
                Ok(interaction) => match serde_json::to_value(interaction) {
                    Ok(v) => ApiResponse::ok(&req.id, v),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                },
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "interaction.dismiss" => {
            let iid = match get_id(&req.params, "interaction_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let actor = req.params["actor"].as_str().map(|s| s.to_owned());

            match session_mgr.dismiss_interaction(iid, actor).await {
                Ok(interaction) => match serde_json::to_value(interaction) {
                    Ok(v) => ApiResponse::ok(&req.id, v),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                },
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

// ── Policy & Audit helpers ──────────────────────────────────────────────────

fn with_engine_mut<R>(
    engine_opt: &Option<PolicyEngineHandle>,
    hub_opt: &Option<InteractionHubHandle>,
    f: impl FnOnce(&mut crate::policy_engine::PolicyEngine) -> R,
) -> Option<R> {
    if let Some(h) = engine_opt {
        let mut g = h.0.lock().unwrap();
        Some(f(&mut g))
    } else if let Some(h) = hub_opt {
        let mut g = h.0.lock().unwrap();
        Some(f(g.policy_engine_mut()))
    } else {
        None
    }
}

fn with_engine<R>(
    engine_opt: &Option<PolicyEngineHandle>,
    hub_opt: &Option<InteractionHubHandle>,
    f: impl FnOnce(&crate::policy_engine::PolicyEngine) -> R,
) -> Option<R> {
    if let Some(h) = engine_opt {
        let g = h.0.lock().unwrap();
        Some(f(&g))
    } else if let Some(h) = hub_opt {
        let g = h.0.lock().unwrap();
        Some(f(g.policy_engine()))
    } else {
        None
    }
}

// ── Policy commands ─────────────────────────────────────────────────────────

pub async fn handle_policy_cmd(
    req: &ApiRequest,
    engine_opt: &Option<PolicyEngineHandle>,
    hub_opt: &Option<InteractionHubHandle>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "policy.list" => {
            let scope_filter: Option<PolicyScope> = req.params["scope"].as_str().and_then(|s| {
                if s == "global" {
                    Some(PolicyScope::Global)
                } else if let Some(proj_id) = s.strip_prefix("project:") {
                    Some(PolicyScope::Project(Id::from(proj_id)))
                } else {
                    None
                }
            });
            let result = with_engine(engine_opt, hub_opt, |engine| {
                engine
                    .list_policies(scope_filter.as_ref())
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()
            });
            match result {
                Some(policies) => ApiResponse::ok(&req.id, json!({ "policies": policies })),
                None => ApiResponse::err(&req.id, "InternalError", "Policy engine not available"),
            }
        }
        "policy.get" => {
            let pid = match get_id(&req.params, "policy_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = with_engine(engine_opt, hub_opt, |engine| {
                engine.get_policy(&pid).cloned()
            });
            match result {
                Some(Some(p)) => match serde_json::to_value(p) {
                    Ok(v) => ApiResponse::ok(&req.id, v),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                },
                Some(None) => ApiResponse::err(&req.id, "NotFound", "Policy not found"),
                None => ApiResponse::err(&req.id, "InternalError", "Policy engine not available"),
            }
        }
        "policy.upsert" | "policy.create" | "policy.update" => {
            let policy_id_opt = req.params["policy_id"].as_str().map(Id::from);

            let result = with_engine_mut(engine_opt, hub_opt, |engine| {
                if let Some(pid) = policy_id_opt {
                    if engine.get_policy(&pid).is_some() {
                        // Update existing
                        let name = req.params["name"].as_str().map(|s| s.to_owned());
                        let priority = req.params["priority"].as_i64().map(|p| p as i32);
                        let conditions: Option<Vec<PolicyCondition>> = req.params["conditions"]
                            .as_array()
                            .and_then(|arr| serde_json::from_value(json!(arr)).ok());
                        let decision: Option<PolicyDecision> = req.params["decision"]
                            .as_str()
                            .and_then(|d| match d {
                                "allow" => Some(PolicyDecision::Allow),
                                "deny" => Some(PolicyDecision::Deny),
                                "require_human" => Some(PolicyDecision::RequireHuman),
                                _ => serde_json::from_str(d).ok(),
                            })
                            .or_else(|| {
                                req.params["outcome"].as_str().and_then(|d| match d {
                                    "allow" => Some(PolicyDecision::Allow),
                                    "deny" => Some(PolicyDecision::Deny),
                                    "require_human" => Some(PolicyDecision::RequireHuman),
                                    _ => serde_json::from_str(d).ok(),
                                })
                            });
                        let enabled = req.params["enabled"].as_bool();

                        match engine
                            .update_policy(&pid, name, priority, conditions, decision, enabled)
                        {
                            Ok(()) => {
                                let updated = engine.get_policy(&pid).cloned().unwrap();
                                ApiResponse::ok(&req.id, serde_json::to_value(updated).unwrap())
                            }
                            Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                        }
                    } else {
                        // Insert with explicit ID
                        let name = req.params["name"].as_str().unwrap_or("unnamed").to_owned();
                        let scope: PolicyScope = req.params["scope"]
                            .as_str()
                            .and_then(|s| {
                                if s == "global" {
                                    Some(PolicyScope::Global)
                                } else if let Some(proj_id) = s.strip_prefix("project:") {
                                    Some(PolicyScope::Project(Id::from(proj_id)))
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(PolicyScope::Global);
                        let priority = req.params["priority"].as_i64().unwrap_or(0) as i32;
                        let conditions: Vec<PolicyCondition> = req.params["conditions"]
                            .as_array()
                            .and_then(|arr| serde_json::from_value(json!(arr)).ok())
                            .unwrap_or_default();
                        let decision: PolicyDecision = req.params["decision"]
                            .as_str()
                            .and_then(|d| match d {
                                "allow" => Some(PolicyDecision::Allow),
                                "deny" => Some(PolicyDecision::Deny),
                                "require_human" => Some(PolicyDecision::RequireHuman),
                                _ => serde_json::from_str(d).ok(),
                            })
                            .or_else(|| {
                                req.params["outcome"].as_str().and_then(|d| match d {
                                    "allow" => Some(PolicyDecision::Allow),
                                    "deny" => Some(PolicyDecision::Deny),
                                    "require_human" => Some(PolicyDecision::RequireHuman),
                                    _ => serde_json::from_str(d).ok(),
                                })
                            })
                            .unwrap_or(PolicyDecision::RequireHuman);

                        let mut policy = Policy::new(name, scope, priority, conditions, decision);
                        policy.id = pid.clone();
                        if let Some(en) = req.params["enabled"].as_bool() {
                            policy.enabled = en;
                        }
                        match engine.create_policy(policy) {
                            Ok(id) => ApiResponse::ok(&req.id, json!({ "policy_id": id })),
                            Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                        }
                    }
                } else {
                    // Create new with generated ID
                    let name = req.params["name"].as_str().unwrap_or("unnamed").to_owned();
                    let scope: PolicyScope = req.params["scope"]
                        .as_str()
                        .and_then(|s| {
                            if s == "global" {
                                Some(PolicyScope::Global)
                            } else if let Some(proj_id) = s.strip_prefix("project:") {
                                Some(PolicyScope::Project(Id::from(proj_id)))
                            } else {
                                None
                            }
                        })
                        .unwrap_or(PolicyScope::Global);
                    let priority = req.params["priority"].as_i64().unwrap_or(0) as i32;
                    let conditions: Vec<PolicyCondition> = req.params["conditions"]
                        .as_array()
                        .and_then(|arr| serde_json::from_value(json!(arr)).ok())
                        .unwrap_or_default();
                    let decision: PolicyDecision = req.params["decision"]
                        .as_str()
                        .and_then(|d| match d {
                            "allow" => Some(PolicyDecision::Allow),
                            "deny" => Some(PolicyDecision::Deny),
                            "require_human" => Some(PolicyDecision::RequireHuman),
                            _ => serde_json::from_str(d).ok(),
                        })
                        .or_else(|| {
                            req.params["outcome"].as_str().and_then(|d| match d {
                                "allow" => Some(PolicyDecision::Allow),
                                "deny" => Some(PolicyDecision::Deny),
                                "require_human" => Some(PolicyDecision::RequireHuman),
                                _ => serde_json::from_str(d).ok(),
                            })
                        })
                        .unwrap_or(PolicyDecision::RequireHuman);

                    let mut policy = Policy::new(name, scope, priority, conditions, decision);
                    if let Some(en) = req.params["enabled"].as_bool() {
                        policy.enabled = en;
                    }
                    match engine.create_policy(policy) {
                        Ok(id) => ApiResponse::ok(&req.id, json!({ "policy_id": id })),
                        Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                    }
                }
            });

            match result {
                Some(resp) => resp,
                None => ApiResponse::err(&req.id, "InternalError", "Policy engine not available"),
            }
        }
        "policy.remove" | "policy.delete" => {
            let pid = match get_id(&req.params, "policy_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = with_engine_mut(engine_opt, hub_opt, |engine| engine.remove_policy(&pid));
            match result {
                Some(Ok(())) => ApiResponse::ok(&req.id, json!({})),
                Some(Err(e)) => ApiResponse::err(&req.id, "NotFound", e.to_string()),
                None => ApiResponse::err(&req.id, "InternalError", "Policy engine not available"),
            }
        }
        "policy.test" => {
            let tool_name = req.params["tool_name"].as_str();
            let agent_type = req.params["agent_type"].as_str();
            let project_id = req.params["project_id"].as_str().map(Id::from);

            let result = with_engine(engine_opt, hub_opt, |engine| {
                engine.test_evaluate(tool_name, agent_type, project_id.as_ref())
            });
            match result {
                Some(eval) => ApiResponse::ok(
                    &req.id,
                    json!({
                        "decision": eval.decision,
                        "matched_policy": eval.matched_policy,
                        "reason": eval.reason,
                    }),
                ),
                None => ApiResponse::err(&req.id, "InternalError", "Policy engine not available"),
            }
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

// ── Audit commands ──────────────────────────────────────────────────────────

pub async fn handle_audit_cmd(
    req: &ApiRequest,
    engine_opt: &Option<PolicyEngineHandle>,
    hub_opt: &Option<InteractionHubHandle>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "audit.list" | "audit.query" => {
            let session_id = req.params["session_id"].as_str().map(Id::from);
            let limit = req.params["limit"].as_u64();
            let result = with_engine(engine_opt, hub_opt, |engine| {
                engine.query_audit(session_id.as_ref(), limit)
            });
            match result {
                Some(Ok(entries)) => ApiResponse::ok(&req.id, json!({ "audit_entries": entries })),
                Some(Err(e)) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                None => ApiResponse::err(&req.id, "InternalError", "Policy engine not available"),
            }
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

async fn send_line(write: &mut tokio::net::unix::OwnedWriteHalf, resp: &ApiResponse) -> Result<()> {
    let line = serde_json::to_string(resp)?;
    write.write_all(format!("{line}\n").as_bytes()).await?;
    Ok(())
}

fn get_id(params: &serde_json::Value, field: &str) -> Result<Id> {
    params[field]
        .as_str()
        .map(Id::from)
        .ok_or_else(|| anyhow::anyhow!("Missing required param: {field}"))
}

fn enrich_conversation_labels(
    conversations: &mut [crate::agy_discovery::DiscoveredConversation],
    account_mgr: &Option<AccountManagerHandle>,
) {
    let Some(h) = account_mgr else {
        return;
    };
    let mgr = h.0.lock().unwrap();
    for conv in conversations {
        if let Some(ref aid) = conv.account_id {
            if let Some(acct) = mgr.get(aid) {
                conv.account_label = Some(acct.label.clone());
            }
        }
    }
}

fn resolve_account_id_for_ipc(
    raw: &str,
    account_mgr: &Option<AccountManagerHandle>,
) -> Result<(Id, Option<String>)> {
    match account_mgr {
        Some(h) => {
            let mgr = h.0.lock().unwrap();
            let acct = mgr.resolve_account(raw)?;
            Ok((acct.id.clone(), Some(acct.label.clone())))
        }
        None => Ok((Id::from(raw), None)),
    }
}

fn handle_conversation_cmd(
    req: &ApiRequest,
    account_mgr: &Option<AccountManagerHandle>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "conversation.list" => {
            let filter_raw = match req.params.get("account_id") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() { None } else { Some(t) }
                    }
                    None => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            "Invalid 'account_id' parameter: expected string",
                        );
                    }
                },
            };

            let filter_id = if let Some(raw) = filter_raw {
                match resolve_account_id_for_ipc(raw, account_mgr) {
                    Ok((id, _)) => Some(id),
                    Err(e) => return ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
                }
            } else {
                None
            };

            match crate::agy_discovery::discover_all_conversations(None, None) {
                Ok(mut conversations) => {
                    enrich_conversation_labels(&mut conversations, account_mgr);
                    if let Some(fid) = filter_id {
                        conversations.retain(|c| c.account_id.as_ref() == Some(&fid));
                    }
                    ApiResponse::ok(&req.id, json!({ "conversations": conversations }))
                }
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "conversation.show" | "conversation.get" | "conversation.history" => {
            let cid = match req
                .params
                .get("conversation_id")
                .filter(|v| !v.is_null())
                .or_else(|| req.params.get("conversation").filter(|v| !v.is_null()))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(c) if crate::agy_launch::is_valid_conversation_id(c) => c,
                Some(c) => {
                    return ApiResponse::err(
                        &req.id,
                        "ValidationError",
                        format!("Invalid conversation_id: {c}"),
                    );
                }
                None => {
                    return ApiResponse::err(
                        &req.id,
                        "ValidationError",
                        "Missing required param: conversation_id",
                    );
                }
            };

            let source_raw = match req
                .params
                .get("account_id")
                .filter(|v| !v.is_null())
                .or_else(|| {
                    req.params
                        .get("source_account_id")
                        .filter(|v| !v.is_null())
                })
            {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() { None } else { Some(t) }
                    }
                    None => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            "Invalid 'account_id' parameter: expected string",
                        );
                    }
                },
            };

            let source_id = if let Some(raw) = source_raw {
                match resolve_account_id_for_ipc(raw, account_mgr) {
                    Ok((id, _)) => Some(id),
                    Err(e) => return ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
                }
            } else {
                None
            };

            let limit = match req.params.get("limit") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
                    Some(n) => Some(n),
                    None => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            "Invalid 'limit' parameter: expected non-negative integer",
                        );
                    }
                },
            };

            match crate::agy_discovery::read_conversation_history(
                cid,
                source_id.as_ref(),
                None,
                None,
                limit,
            ) {
                Ok(mut history) => {
                    if history.source_account_label.is_none() {
                        if let (Some(ref aid), Some(h)) = (&history.source_account_id, account_mgr)
                        {
                            if let Some(acct) = h.0.lock().unwrap().get(aid) {
                                history.source_account_label = Some(acct.label.clone());
                            }
                        }
                    }
                    match serde_json::to_value(&history) {
                        Ok(val) => ApiResponse::ok(&req.id, val),
                        Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                    }
                }
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "conversation.share" | "conversation.copy" | "conversation.import" => {
            let cid = match req
                .params
                .get("conversation_id")
                .filter(|v| !v.is_null())
                .or_else(|| req.params.get("conversation").filter(|v| !v.is_null()))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(c) if crate::agy_launch::is_valid_conversation_id(c) => c,
                Some(c) => {
                    return ApiResponse::err(
                        &req.id,
                        "ValidationError",
                        format!("Invalid conversation_id: {c}"),
                    );
                }
                None => {
                    return ApiResponse::err(
                        &req.id,
                        "ValidationError",
                        "Missing required param: conversation_id",
                    );
                }
            };

            let target_raw = match req
                .params
                .get("target_account_id")
                .filter(|v| !v.is_null())
                .or_else(|| req.params.get("to_account_id").filter(|v| !v.is_null()))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => s,
                None => {
                    return ApiResponse::err(
                        &req.id,
                        "ValidationError",
                        "Missing required param: target_account_id",
                    );
                }
            };

            let (target_id, target_label) = match resolve_account_id_for_ipc(target_raw, account_mgr)
            {
                Ok(pair) => pair,
                Err(e) => return ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            };

            let source_raw = match req
                .params
                .get("source_account_id")
                .filter(|v| !v.is_null())
                .or_else(|| req.params.get("from_account_id").filter(|v| !v.is_null()))
            {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() { None } else { Some(t) }
                    }
                    None => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            "Invalid 'source_account_id' parameter: expected string",
                        );
                    }
                },
            };

            let source_id = if let Some(raw) = source_raw {
                match resolve_account_id_for_ipc(raw, account_mgr) {
                    Ok((id, _)) => Some(id),
                    Err(e) => return ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
                }
            } else {
                None
            };

            let overwrite = match req.params.get("overwrite") {
                None | Some(serde_json::Value::Null) => false,
                Some(v) => match v.as_bool() {
                    Some(b) => b,
                    None => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            "Invalid 'overwrite' parameter: expected boolean",
                        );
                    }
                },
            };

            match crate::agy_discovery::import_conversation_to_profile(
                &target_id,
                cid,
                source_id.as_ref(),
                None,
                None,
                overwrite,
            ) {
                Ok(res) => {
                    let mut val = match serde_json::to_value(&res) {
                        Ok(v) => v,
                        Err(e) => return ApiResponse::err(&req.id, "InternalError", e.to_string()),
                    };
                    if let Some(obj) = val.as_object_mut() {
                        if let Some(lbl) = target_label {
                            obj.insert("target_account_label".into(), serde_json::Value::String(lbl));
                        }
                        if let (Some(ref sid), Some(h)) = (&res.source_account_id, account_mgr) {
                            if let Some(acct) = h.0.lock().unwrap().get(sid) {
                                obj.insert(
                                    "source_account_label".into(),
                                    serde_json::Value::String(acct.label.clone()),
                                );
                            }
                        }
                    }
                    ApiResponse::ok(&req.id, val)
                }
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

/// Map an error message to a standard error code.
fn classify_error(e: &anyhow::Error) -> &'static str {
    let msg = e.to_string();
    if msg.contains("AccountNotFound") {
        "AccountNotFound"
    } else if msg.contains("AmbiguousAccount") {
        "AmbiguousAccount"
    } else if msg.contains("IncompatibleAccount") {
        "IncompatibleAccount"
    } else if msg.contains("AccountUnavailable") {
        "AccountUnavailable"
    } else if msg.contains("ConcurrencyLimitReached") {
        "ConcurrencyLimitReached"
    } else if msg.contains("NoAccountAvailable") {
        "NoAccountAvailable"
    } else if msg.contains("UnsupportedCapability") {
        "UnsupportedCapability"
    } else if msg.contains("SnapshotFailed") {
        "SnapshotFailed"
    } else if msg.contains("HandOffFailed") {
        "HandOffFailed"
    } else if msg.contains("StaleSession") {
        "StaleSession"
    } else if msg.starts_with("ValidationError") {
        "ValidationError"
    } else if msg.contains("not found") || msg.contains("Not found") {
        "NotFound"
    } else if msg.contains("not available") || msg.contains("InvalidState") {
        "InvalidState"
    } else {
        "InternalError"
    }
}
