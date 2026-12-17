//! Control API IPC server — Unix domain socket, JSON request/response.
//!
//! Phase 7 additions: shared `dispatch_request`, `is_mutating_cmd`,
//! `SubscriptionFilter` filtering, and `since_seq` catch-up replay.

use anyhow::Result;
use serde_json::json;
use std::path::Path;
use tokio::{
    io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
        BufReader,
    },
    sync::broadcast,
};
use tracing::{debug, error, info, warn};

use crate::{
    account_manager::AccountManagerHandle,
    interaction_hub::InteractionHubHandle,
    platform::ipc::{split_stream, IpcListener, IpcStream},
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
    listener: IpcListener,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<crate::notifications::NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
}

impl IpcServer {
    pub fn bind(
        socket_path: &Path,
        session_mgr: SessionManagerHandle,
        event_tx: broadcast::Sender<AgentEvent>,
    ) -> Result<Self> {
        let listener = IpcListener::bind(socket_path)?;
        info!("IPC server listening on {}", socket_path.display());
        Ok(Self {
            listener,
            session_mgr,
            account_mgr: None,
            project_registry: None,
            interaction_hub: None,
            policy_engine: None,
            notification_config: None,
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

    pub fn with_notifications(mut self, cfg: crate::notifications::NotificationConfig) -> Self {
        self.notification_config = Some(cfg);
        self
    }

    pub async fn run(mut self) {
        loop {
            match self.listener.accept().await {
                Ok(stream) => {
                    debug!("IPC: new client connected");
                    let mgr = self.session_mgr.clone();
                    let evt_tx = self.event_tx.clone();
                    let acct_mgr = self.account_mgr.clone();
                    let proj_reg = self.project_registry.clone();
                    let hub = self.interaction_hub.clone();
                    let policy = self.policy_engine.clone();
                    let notif = self.notification_config.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_connection(
                            stream, mgr, acct_mgr, proj_reg, hub, policy, notif, evt_tx,
                        )
                        .await
                        {
                            warn!("IPC connection error: {e}");
                        }
                    });
                }
                Err(e) => {
                    if crate::is_transient_accept_error(&e) {
                        warn!("IPC transient accept error: {e}; retrying");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                    error!("IPC fatal accept error: {e}");
                    break;
                }
            }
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
            | "session.snapshot"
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
            | "preset.upsert"
            | "preset.create"
            | "preset.update"
            | "preset.remove"
            | "preset.delete"
            | "notification.test"
            | "conversation.share"
            | "conversation.copy"
            | "conversation.import"
    )
}

fn parse_bounded_u16(
    params: &serde_json::Value,
    field: &str,
    min: u16,
) -> std::result::Result<Option<u16>, String> {
    match params.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| format!("Invalid '{field}' parameter: expected integer >= {min}"))?;
            let val = u16::try_from(n).map_err(|_| {
                format!(
                    "Invalid '{field}' parameter: must be between {min} and {}",
                    u16::MAX
                )
            })?;
            if val < min {
                return Err(format!(
                    "Invalid '{field}' parameter: must be between {min} and {}",
                    u16::MAX
                ));
            }
            Ok(Some(val))
        }
    }
}

fn parse_bounded_u8(
    params: &serde_json::Value,
    field: &str,
    min: u8,
) -> std::result::Result<Option<u8>, String> {
    match params.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| format!("Invalid '{field}' parameter: expected integer >= {min}"))?;
            let val = u8::try_from(n).map_err(|_| {
                format!(
                    "Invalid '{field}' parameter: must be between {min} and {}",
                    u8::MAX
                )
            })?;
            if val < min {
                return Err(format!(
                    "Invalid '{field}' parameter: must be between {min} and {}",
                    u8::MAX
                ));
            }
            Ok(Some(val))
        }
    }
}

fn parse_opt_i32(
    params: &serde_json::Value,
    field: &str,
) -> std::result::Result<Option<i32>, String> {
    match params.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| format!("Invalid '{field}' parameter: expected integer"))?;
            i32::try_from(n)
                .map(Some)
                .map_err(|_| format!("Invalid '{field}' parameter: out of 32-bit integer range"))
        }
    }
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
    let r = parse_bounded_u16(params, "rows", 1)?;
    let c = parse_bounded_u16(params, "cols", 1)?;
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
    dispatch_request_with_config(
        req,
        session_mgr,
        account_mgr,
        project_registry,
        interaction_hub,
        policy_engine,
        token_scope,
        &None,
    )
    .await
}

/// Unified command dispatcher with optional daemon notification configuration.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_request_with_config(
    req: &ApiRequest,
    session_mgr: &SessionManagerHandle,
    account_mgr: &Option<AccountManagerHandle>,
    project_registry: &Option<ProjectRegistryHandle>,
    interaction_hub: &Option<InteractionHubHandle>,
    policy_engine: &Option<PolicyEngineHandle>,
    token_scope: Option<TokenScope>,
    notification_config: &Option<crate::notifications::NotificationConfig>,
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
        "session" => handle_session_cmd_full(req, session_mgr, account_mgr, project_registry).await,
        "conversation" => handle_conversation_cmd(req, account_mgr).await,
        "account" => handle_account_cmd(req, account_mgr, session_mgr).await,
        "project" => handle_project_cmd(req, project_registry).await,
        "interaction" => handle_interaction_cmd(req, session_mgr, interaction_hub).await,
        "policy" => handle_policy_cmd(req, policy_engine, interaction_hub).await,
        "preset" => handle_preset_cmd(req).await,
        "notification" => handle_notification_cmd(req, notification_config).await,
        "audit" => handle_audit_cmd(req, policy_engine, interaction_hub).await,
        "events" => {
            if req.cmd == "events.query" {
                let sid = req.params["session_id"].as_str().map(Id::from);
                let limit = req.params["limit"].as_u64();
                let latest = req.params["latest"].as_bool().unwrap_or(false);
                let res = if latest {
                    session_mgr
                        .query_latest_events(sid, limit.unwrap_or(100))
                        .await
                } else {
                    session_mgr.query_events(sid, limit).await
                };
                match res {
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
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "status": "running",
                "pid": std::process::id(),
                "sandbox_capabilities": crate::sandbox::SandboxCapabilities::detect(),
            }),
        ),
        _ => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {}", req.cmd)),
    }
}

#[allow(clippy::too_many_arguments)]
/// Maximum allowed byte length of a single IPC JSON-line request (4 MiB).
pub const MAX_IPC_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLarge,
    InvalidUtf8,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<BoundedLine> {
    let mut buf = Vec::new();
    let n = {
        let mut limited = reader.take((max_bytes + 1) as u64);
        limited.read_until(b'\n', &mut buf).await?
    };
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_bytes {
        return Ok(BoundedLine::TooLarge);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(BoundedLine::Line(s)),
        Err(_) => Ok(BoundedLine::InvalidUtf8),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: IpcStream,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<crate::notifications::NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
) -> Result<()> {
    let (read_half, write_half) = split_stream(stream);
    handle_connection_io(
        read_half,
        write_half,
        session_mgr,
        account_mgr,
        project_registry,
        interaction_hub,
        policy_engine,
        notification_config,
        event_tx,
        MAX_IPC_LINE_BYTES,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection_io<R, W>(
    read_half: R,
    mut write_half: W,
    session_mgr: SessionManagerHandle,
    account_mgr: Option<AccountManagerHandle>,
    project_registry: Option<ProjectRegistryHandle>,
    interaction_hub: Option<InteractionHubHandle>,
    policy_engine: Option<PolicyEngineHandle>,
    notification_config: Option<crate::notifications::NotificationConfig>,
    event_tx: broadcast::Sender<AgentEvent>,
    max_line_bytes: usize,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(read_half);

    loop {
        let line = match read_bounded_line(&mut reader, max_line_bytes).await? {
            BoundedLine::Eof => break,
            BoundedLine::TooLarge => {
                let resp = ApiResponse::err(
                    "?",
                    "PayloadTooLarge",
                    format!("IPC request line exceeds {max_line_bytes} bytes"),
                );
                let _ = send_line(&mut write_half, &resp).await;
                break;
            }
            BoundedLine::InvalidUtf8 => {
                let resp = ApiResponse::err("?", "ValidationError", "Invalid UTF-8 in IPC request");
                let _ = send_line(&mut write_half, &resp).await;
                break;
            }
            BoundedLine::Line(l) => l,
        };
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

            // Subscribe BEFORE querying historical events so no events emitted mid-query are lost.
            let (mut rx, replay, replay_watermark) =
                subscribe_with_catchup(&session_mgr, &event_tx, &filter).await;

            // Acknowledge subscription
            send_line(&mut write_half, &ApiResponse::ok(&req.id, json!({}))).await?;

            // Historical catch-up replay if since_seq was provided
            for event in replay {
                let line = serde_json::to_string(&json!({"v": 1, "event": event}))?;
                if write_half
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }

            // Live event streaming loop
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if replay_watermark.is_some_and(|w| event.seq <= w) {
                            continue;
                        }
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

        let resp = dispatch_request_with_config(
            &req,
            &session_mgr,
            &account_mgr,
            &project_registry,
            &interaction_hub,
            &policy_engine,
            None,
            &notification_config,
        )
        .await;

        send_line(&mut write_half, &resp).await?;
    }
    Ok(())
}

// ── Session commands ──────────────────────────────────────────────────────────

pub async fn handle_session_cmd(req: &ApiRequest, mgr: &SessionManagerHandle) -> ApiResponse {
    handle_session_cmd_full(req, mgr, &None, &None).await
}

async fn resolve_session_create_params(
    params: &serde_json::Value,
    account_mgr: &Option<AccountManagerHandle>,
    project_registry: &Option<ProjectRegistryHandle>,
) -> std::result::Result<
    (
        String,
        String,
        Option<Id>,
        Option<Id>,
        Option<crate::agy_launch::AgyLaunchOptions>,
    ),
    (&'static str, String),
> {
    let preset_name = match params.get("preset") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            }
            None => {
                return Err((
                    "ValidationError",
                    "Invalid 'preset' parameter: expected string".into(),
                ))
            }
        },
    };

    let explicit_launch = parse_launch(params).map_err(|e| ("ValidationError", e))?;

    let Some(pname) = preset_name else {
        let task = params["task_description"].as_str().unwrap_or("").to_owned();
        let agent_type = params["agent_type"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("agy")
            .to_owned();
        let project_id = params["project_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(Id::from);
        let account_id = params["account_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(Id::from);
        return Ok((task, agent_type, project_id, account_id, explicit_launch));
    };

    let store = tokio::task::spawn_blocking(crate::presets::PresetStore::load_default)
        .await
        .map_err(|e| ("InternalError", format!("preset task failed: {e}")))?
        .map_err(|e| ("InternalError", e.to_string()))?;
    let preset = store
        .get(pname)
        .ok_or_else(|| ("NotFound", format!("Preset '{pname}' not found")))?;

    let agent_type = params
        .get("agent_type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| preset.agent_type.clone());

    let task =
        preset.compose_task_description(params.get("task_description").and_then(|v| v.as_str()));

    let project_id = if let Some(pid) = params
        .get("project_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(Id::from(pid))
    } else if let Some(ref proj_ref) = preset.project {
        if let Some(reg_h) = project_registry {
            let reg = reg_h.lock();
            let resolved = reg
                .get(&Id::from(proj_ref.as_str()))
                .or_else(|| {
                    reg.list()
                        .into_iter()
                        .find(|p| p.name.eq_ignore_ascii_case(proj_ref))
                })
                .map(|p| p.id.clone());
            Some(resolved.unwrap_or_else(|| Id::from(proj_ref.as_str())))
        } else {
            Some(Id::from(proj_ref.as_str()))
        }
    } else {
        None
    };

    let account_id = if let Some(aid) = params
        .get("account_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(Id::from(aid))
    } else if let Some(ref acct_ref) = preset.account {
        if let Some(h) = account_mgr {
            let mgr = h.lock();
            let acct = mgr
                .resolve_account(acct_ref)
                .map_err(|e| (classify_error(&e), e.to_string()))?;
            Some(acct.id.clone())
        } else {
            Some(Id::from(acct_ref.as_str()))
        }
    } else if !preset.account_tags.is_empty() {
        if let Some(h) = account_mgr {
            let mgr = h.lock();
            let id = mgr
                .select(&agent_type, &preset.account_tags)
                .map_err(|e| (classify_error(&e), e.to_string()))?;
            Some(id)
        } else {
            None
        }
    } else {
        None
    };

    let raw_launch = params.get("launch").and_then(|v| v.as_object());
    let mut merged = explicit_launch.unwrap_or_default();
    if raw_launch.and_then(|o| o.get("execution_mode")).is_none() {
        merged.execution_mode = preset.execution_mode;
    }
    if raw_launch.and_then(|o| o.get("permission_mode")).is_none() {
        merged.permission_mode = preset.permission_mode;
    }
    if merged.model.is_none() {
        merged.model = preset.model.clone();
    }
    if merged.working_dir.is_none() {
        merged.working_dir = preset.working_dir.clone();
    }
    if merged.sandbox_policy.is_none() {
        merged.sandbox_policy = preset.sandbox.clone();
    }
    merged.validate().map_err(|e| ("ValidationError", e))?;

    Ok((task, agent_type, project_id, account_id, Some(merged)))
}

async fn handle_session_cmd_full(
    req: &ApiRequest,
    mgr: &SessionManagerHandle,
    account_mgr: &Option<AccountManagerHandle>,
    project_registry: &Option<ProjectRegistryHandle>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "session.create" => {
            let (task, agent_type, project_id, account_id, launch) =
                match resolve_session_create_params(&req.params, account_mgr, project_registry)
                    .await
                {
                    Ok(v) => v,
                    Err((code, msg)) => return ApiResponse::err(&req.id, code, msg),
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
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.create_and_start" | "session.run" => {
            let (task, agent_type, project_id, account_id, launch) =
                match resolve_session_create_params(&req.params, account_mgr, project_registry)
                    .await
                {
                    Ok(v) => v,
                    Err((code, msg)) => return ApiResponse::err(&req.id, code, msg),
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
                    ApiResponse::err(&req.id, classify_error(&e), e.to_string())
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
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.resume" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            match mgr.resume(sid).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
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
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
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
        "session.discover" => match crate::agy_discovery::discover_all_conversations(None, None) {
            Ok(mut conversations) => {
                enrich_conversation_labels(&mut conversations, account_mgr);
                ApiResponse::ok(&req.id, json!({ "conversations": conversations }))
            }
            Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
        },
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
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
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
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "session.resize" => {
            let sid = match get_id(&req.params, "session_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let rows = match parse_bounded_u16(&req.params, "rows", 1) {
                Ok(v) => v.unwrap_or(24),
                Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
            };
            let cols = match parse_bounded_u16(&req.params, "cols", 1) {
                Ok(v) => v.unwrap_or(80),
                Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
            };
            match mgr.resize(sid, rows, cols).await {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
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
            let concurrency_cap = match parse_bounded_u8(&req.params, "concurrency_cap", 1) {
                Ok(v) => v.unwrap_or(2),
                Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
            };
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
            match mgr_handle.lock().register(account) {
                Ok(id) => ApiResponse::ok(&req.id, json!({"account_id": id})),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "account.list" => {
            let list: Vec<_> = {
                let mgr = mgr_handle.lock();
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
                let mgr = mgr_handle.lock();
                mgr.query_availability(agent_type, &tags)
            };
            ApiResponse::ok(&req.id, json!({"accounts": list}))
        }
        "account.get" => {
            let raw = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = {
                let mgr = mgr_handle.lock();
                mgr.resolve_account(&raw.0)
                    .map(|a| serde_json::to_value(a).map_err(anyhow::Error::from))
            };
            match result {
                Ok(Ok(v)) => ApiResponse::ok(&req.id, v),
                Ok(Err(e)) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "account.disable" => {
            let raw = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = {
                let mut mgr = mgr_handle.lock();
                mgr.resolve_account(&raw.0)
                    .map(|a| a.id.clone())
                    .and_then(|aid| mgr.disable(&aid))
            };
            match result {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "account.enable" => {
            let raw = match get_id(&req.params, "account_id") {
                Ok(id) => id,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e.to_string()),
            };
            let result = {
                let mut mgr = mgr_handle.lock();
                mgr.resolve_account(&raw.0)
                    .map(|a| a.id.clone())
                    .and_then(|aid| mgr.enable(&aid))
            };
            match result {
                Ok(()) => ApiResponse::ok(&req.id, json!({})),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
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
    let Some(account) = mgr_handle.lock().get(&aid).cloned() else {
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

    enum AccountRemovalStaging {
        Agy(crate::agy_auth::RemovalStaging),
        Claude(crate::claude_auth::RemovalStaging),
    }

    impl AccountRemovalStaging {
        fn rollback(&mut self) {
            match self {
                Self::Agy(s) => s.rollback(),
                Self::Claude(s) => s.rollback(),
            }
        }

        fn commit(self) -> Vec<String> {
            match self {
                Self::Agy(s) => s.commit(),
                Self::Claude(s) => s.commit(),
            }
        }
    }

    let is_agy = matches!(account.provider.as_str(), "agy" | "antigravity");
    let is_claude = crate::claude_auth::is_claude_provider(&account.provider);
    let aid_stage = aid.clone();
    let cref_stage = account.credential_ref.clone();
    let staging_res = tokio::task::spawn_blocking(move || {
        if is_agy {
            crate::agy_auth::stage_account_removal(&aid_stage, &cref_stage)
                .map(|s| Some(AccountRemovalStaging::Agy(s)))
                .map_err(|e| e.to_string())
        } else if is_claude {
            crate::claude_auth::stage_account_removal(&aid_stage, &cref_stage)
                .map(|s| Some(AccountRemovalStaging::Claude(s)))
                .map_err(|e| e.to_string())
        } else {
            Ok(None)
        }
    })
    .await;

    let staging = match staging_res {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return ApiResponse::err(
                &req.id,
                "CleanupFailed",
                format!("Account \"{}\" was not removed: {e}", account.label),
            );
        }
        Err(e) => {
            return ApiResponse::err(
                &req.id,
                "InternalError",
                format!("Account removal staging task failed: {e}"),
            );
        }
    };

    let result = mgr_handle.lock().remove(&aid);
    if let Err(e) = result {
        if let Some(mut s) = staging {
            let _ = tokio::task::spawn_blocking(move || s.rollback()).await;
        }
        return ApiResponse::err(&req.id, "InvalidState", e.to_string());
    }
    let cleanup_errors = if let Some(s) = staging {
        tokio::task::spawn_blocking(move || s.commit())
            .await
            .unwrap_or_else(|e| vec![format!("cleanup task panicked: {e}")])
    } else {
        Vec::new()
    };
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
            let workspace_policy = match req.params.get("workspace_policy") {
                None | Some(serde_json::Value::Null) => WorkspacePolicy::Shared,
                Some(serde_json::Value::String(s)) => match s.trim() {
                    "shared" => WorkspacePolicy::Shared,
                    "worktree_per_session" => WorkspacePolicy::WorktreePerSession,
                    other => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            format!(
                                "Invalid workspace_policy '{}': expected 'shared' or 'worktree_per_session'",
                                other
                            ),
                        );
                    }
                },
                Some(_) => {
                    return ApiResponse::err(
                        &req.id,
                        "ValidationError",
                        "Invalid 'workspace_policy' parameter: expected string ('shared' or 'worktree_per_session')",
                    );
                }
            };
            let project = Project::new(
                name,
                repo_path,
                default_agent_type,
                default_account_tags,
                workspace_policy,
            );
            match reg_handle.lock().register(project) {
                Ok(id) => ApiResponse::ok(&req.id, json!({"project_id": id})),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
            }
        }
        "project.list" => {
            let list: Vec<_> = {
                let reg = reg_handle.lock();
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
                let reg = reg_handle.lock();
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
            let result = reg_handle.lock().remove(&pid);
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
                let reg = reg_handle.lock();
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
                let hub = hub_handle.lock();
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
                let hub = hub_handle.lock();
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
                let hub = hub_handle.lock();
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
            let decision: Option<PolicyDecision> = match req.params.get("decision") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match parse_policy_decision(v) {
                    Ok(d) => Some(d),
                    Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
                },
            };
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
        let mut g = h.lock();
        Some(f(&mut g))
    } else if let Some(h) = hub_opt {
        let mut g = h.lock();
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
        let g = h.lock();
        Some(f(&g))
    } else if let Some(h) = hub_opt {
        let g = h.lock();
        Some(f(g.policy_engine()))
    } else {
        None
    }
}

fn parse_policy_decision(v: &serde_json::Value) -> std::result::Result<PolicyDecision, String> {
    let Some(raw) = v.as_str() else {
        return Err(
            "Invalid 'decision' parameter: expected string ('allow', 'deny', or 'require_human')"
                .into(),
        );
    };
    match raw.trim() {
        "allow" => Ok(PolicyDecision::Allow),
        "deny" => Ok(PolicyDecision::Deny),
        "require_human" => Ok(PolicyDecision::RequireHuman),
        other => Err(format!(
            "Invalid decision '{}': expected 'allow', 'deny', or 'require_human'",
            other
        )),
    }
}

fn parse_policy_scope(v: &serde_json::Value) -> std::result::Result<PolicyScope, String> {
    let Some(raw) = v.as_str() else {
        return Err(
            "Invalid 'scope' parameter: expected string ('global' or 'project:<id>')".into(),
        );
    };
    let s = raw.trim();
    if s == "global" {
        Ok(PolicyScope::Global)
    } else if let Some(proj_id) = s.strip_prefix("project:") {
        let proj_id = proj_id.trim();
        if proj_id.is_empty() {
            Err("Invalid scope 'project:': project id cannot be empty".into())
        } else {
            Ok(PolicyScope::Project(Id::from(proj_id)))
        }
    } else {
        Err(format!(
            "Invalid scope '{}': expected 'global' or 'project:<id>'",
            s
        ))
    }
}

fn parse_policy_conditions(
    v: &serde_json::Value,
) -> std::result::Result<Vec<PolicyCondition>, String> {
    if !v.is_array() {
        return Err("Invalid 'conditions' parameter: expected JSON array".into());
    }
    serde_json::from_value::<Vec<PolicyCondition>>(v.clone())
        .map_err(|e| format!("Invalid 'conditions' parameter: {e}"))
}

// ── Policy commands ─────────────────────────────────────────────────────────

pub async fn handle_policy_cmd(
    req: &ApiRequest,
    engine_opt: &Option<PolicyEngineHandle>,
    hub_opt: &Option<InteractionHubHandle>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "policy.list" => {
            let scope_filter: Option<PolicyScope> = match req.params.get("scope") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match parse_policy_scope(v) {
                    Ok(s) => Some(s),
                    Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
                },
            };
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
            let policy_id_opt = match req.params.get("policy_id") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(s) => Some(Id::from(s)),
                    None => {
                        return ApiResponse::err(
                            &req.id,
                            "ValidationError",
                            "Invalid 'policy_id' parameter: expected non-empty string",
                        );
                    }
                },
            };
            let scope_opt = match req.params.get("scope") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match parse_policy_scope(v) {
                    Ok(s) => Some(s),
                    Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
                },
            };
            let conditions_opt = match req.params.get("conditions") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match parse_policy_conditions(v) {
                    Ok(c) => Some(c),
                    Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
                },
            };
            let decision_val = req
                .params
                .get("decision")
                .filter(|v| !v.is_null())
                .or_else(|| req.params.get("outcome").filter(|v| !v.is_null()));
            let decision_opt = match decision_val {
                None => None,
                Some(v) => match parse_policy_decision(v) {
                    Ok(d) => Some(d),
                    Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
                },
            };

            let priority_opt = match parse_opt_i32(&req.params, "priority") {
                Ok(p) => p,
                Err(msg) => return ApiResponse::err(&req.id, "ValidationError", msg),
            };

            let result = with_engine_mut(engine_opt, hub_opt, |engine| {
                if let Some(pid) = policy_id_opt {
                    if engine.get_policy(&pid).is_some() {
                        // Update existing
                        let name = req.params["name"].as_str().map(|s| s.to_owned());
                        let enabled = req.params["enabled"].as_bool();

                        match engine.update_policy(
                            &pid,
                            name,
                            scope_opt,
                            priority_opt,
                            conditions_opt,
                            decision_opt,
                            enabled,
                        ) {
                            Ok(()) => match engine.get_policy(&pid) {
                                Some(updated) => match serde_json::to_value(updated) {
                                    Ok(val) => ApiResponse::ok(&req.id, val),
                                    Err(e) => ApiResponse::err(
                                        &req.id,
                                        "InternalError",
                                        format!("Failed to serialize policy: {e}"),
                                    ),
                                },
                                None => ApiResponse::err(
                                    &req.id,
                                    "NotFound",
                                    format!("Policy {pid} not found after update"),
                                ),
                            },
                            Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
                        }
                    } else {
                        // Insert with explicit ID
                        let name = req.params["name"].as_str().unwrap_or("unnamed").to_owned();
                        let scope = scope_opt.unwrap_or(PolicyScope::Global);
                        let priority = priority_opt.unwrap_or(0);
                        let conditions = conditions_opt.unwrap_or_default();
                        let decision = decision_opt.unwrap_or(PolicyDecision::RequireHuman);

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
                    let scope = scope_opt.unwrap_or(PolicyScope::Global);
                    let priority = priority_opt.unwrap_or(0);
                    let conditions = conditions_opt.unwrap_or_default();
                    let decision = decision_opt.unwrap_or(PolicyDecision::RequireHuman);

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
                Some(Err(e)) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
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

/// Subscribe to `event_tx` BEFORE querying historical events so no events
/// emitted while `query_events_since` is awaiting are dropped.
pub(crate) async fn subscribe_with_catchup(
    session_mgr: &SessionManagerHandle,
    event_tx: &broadcast::Sender<AgentEvent>,
    filter: &SubscriptionFilter,
) -> (
    broadcast::Receiver<AgentEvent>,
    Vec<AgentEvent>,
    Option<u64>,
) {
    let rx = event_tx.subscribe();
    let Some(since) = filter.since_seq else {
        return (rx, Vec::new(), None);
    };
    let mut watermark = since;
    let mut replay = Vec::new();
    if let Ok(historical) = session_mgr
        .query_events_since(since, filter.session_id.clone(), None)
        .await
    {
        for event in historical {
            watermark = watermark.max(event.seq);
            if filter.matches(&event) {
                replay.push(event);
            }
        }
    }
    (rx, replay, Some(watermark))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

async fn send_line<W: AsyncWrite + Unpin>(write: &mut W, resp: &ApiResponse) -> Result<()> {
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
    let mgr = h.lock();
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
            let mgr = h.lock();
            let acct = mgr.resolve_account(raw)?;
            Ok((acct.id.clone(), Some(acct.label.clone())))
        }
        None => Ok((Id::from(raw), None)),
    }
}

async fn handle_conversation_cmd(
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
                        if t.is_empty() {
                            None
                        } else {
                            Some(t)
                        }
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

            match tokio::task::spawn_blocking(|| {
                crate::agy_discovery::discover_all_conversations(None, None)
            })
            .await
            {
                Ok(Ok(mut conversations)) => {
                    enrich_conversation_labels(&mut conversations, account_mgr);
                    if let Some(fid) = filter_id {
                        conversations.retain(|c| c.account_id.as_ref() == Some(&fid));
                    }
                    ApiResponse::ok(&req.id, json!({ "conversations": conversations }))
                }
                Ok(Err(e)) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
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
                .or_else(|| req.params.get("source_account_id").filter(|v| !v.is_null()))
            {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t)
                        }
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

            let cid_owned = cid.to_string();
            let source_id_clone = source_id.clone();
            match tokio::task::spawn_blocking(move || {
                crate::agy_discovery::read_conversation_history(
                    &cid_owned,
                    source_id_clone.as_ref(),
                    None,
                    None,
                    limit,
                )
            })
            .await
            {
                Ok(Ok(mut history)) => {
                    if history.source_account_label.is_none() {
                        if let (Some(ref aid), Some(h)) = (&history.source_account_id, account_mgr)
                        {
                            if let Some(acct) = h.lock().get(aid) {
                                history.source_account_label = Some(acct.label.clone());
                            }
                        }
                    }
                    match serde_json::to_value(&history) {
                        Ok(val) => ApiResponse::ok(&req.id, val),
                        Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                    }
                }
                Ok(Err(e)) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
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

            let (target_id, target_label) =
                match resolve_account_id_for_ipc(target_raw, account_mgr) {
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
                        if t.is_empty() {
                            None
                        } else {
                            Some(t)
                        }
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

            let cid_owned = cid.to_string();
            let target_id_clone = target_id.clone();
            let source_id_clone = source_id.clone();
            match tokio::task::spawn_blocking(move || {
                crate::agy_discovery::import_conversation_to_profile(
                    &target_id_clone,
                    &cid_owned,
                    source_id_clone.as_ref(),
                    None,
                    None,
                    overwrite,
                )
            })
            .await
            {
                Ok(Ok(res)) => {
                    let mut val = match serde_json::to_value(&res) {
                        Ok(v) => v,
                        Err(e) => return ApiResponse::err(&req.id, "InternalError", e.to_string()),
                    };
                    if let Some(obj) = val.as_object_mut() {
                        if let Some(lbl) = target_label {
                            obj.insert(
                                "target_account_label".into(),
                                serde_json::Value::String(lbl),
                            );
                        }
                        if let (Some(ref sid), Some(h)) = (&res.source_account_id, account_mgr) {
                            if let Some(acct) = h.lock().get(sid) {
                                obj.insert(
                                    "source_account_label".into(),
                                    serde_json::Value::String(acct.label.clone()),
                                );
                            }
                        }
                    }
                    ApiResponse::ok(&req.id, val)
                }
                Ok(Err(e)) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
                Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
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
    } else if msg.starts_with("AlreadyExists") {
        "AlreadyExists"
    } else if msg.starts_with("ValidationError") {
        "ValidationError"
    } else if msg.starts_with("NotFound") || msg.contains("not found") || msg.contains("Not found")
    {
        "NotFound"
    } else if msg.contains("not available")
        || msg.contains("InvalidState")
        || msg.contains("cannot be paused from state")
        || msg.contains("cannot be resumed from state")
        || msg.contains("is not Idle")
        || msg.contains("already in terminal state")
        || msg.contains("must be Working or WaitingForHuman")
        || msg.contains("Invalid transition for session")
        || msg.contains("is not Disabled")
    {
        "InvalidState"
    } else {
        "InternalError"
    }
}

// ── Preset & Notification commands ────────────────────────────────────────────

fn preset_lookup_key(params: &serde_json::Value) -> Option<String> {
    params
        .get("name")
        .or_else(|| params.get("preset_id"))
        .or_else(|| params.get("preset"))
        .or_else(|| params.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_preset_from_params(
    params: &serde_json::Value,
    existing: Option<&crate::presets::SessionPreset>,
) -> std::result::Result<(crate::presets::SessionPreset, bool), String> {
    let body = params
        .get("preset")
        .filter(|v| v.is_object())
        .unwrap_or(params);

    let explicit_id = body
        .get("id")
        .or_else(|| body.get("preset_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Id::from);

    let mut preset = existing.cloned().unwrap_or_default();
    if let Some(ref eid) = explicit_id {
        preset.id = eid.clone();
    }

    if let Some(v) = body.get("name").and_then(|v| v.as_str()) {
        preset.name = v.to_string();
    }
    if let Some(v) = body.get("description") {
        preset.description = v.as_str().map(String::from);
    }
    if let Some(v) = body.get("agent_type").and_then(|v| v.as_str()) {
        preset.agent_type = v.to_string();
    }
    if let Some(v) = body.get("account") {
        preset.account = v.as_str().map(String::from);
    }
    if let Some(arr) = body.get("account_tags").and_then(|v| v.as_array()) {
        preset.account_tags = arr
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
    }
    if let Some(v) = body.get("project") {
        preset.project = v.as_str().map(String::from);
    }
    if let Some(v) = body.get("working_dir") {
        preset.working_dir = v.as_str().map(String::from);
    }
    if let Some(v) = body.get("model") {
        preset.model = v.as_str().map(String::from);
    }
    if let Some(v) = body.get("execution_mode") {
        if !v.is_null() {
            preset.execution_mode = serde_json::from_value(v.clone())
                .map_err(|e| format!("invalid execution_mode: {e}"))?;
        }
    }
    if let Some(v) = body.get("permission_mode") {
        if !v.is_null() {
            preset.permission_mode = serde_json::from_value(v.clone())
                .map_err(|e| format!("invalid permission_mode: {e}"))?;
        }
    }
    if let Some(v) = body.get("sandbox") {
        if v.is_null() {
            preset.sandbox = None;
        } else {
            preset.sandbox = Some(
                serde_json::from_value(v.clone())
                    .map_err(|e| format!("invalid sandbox policy: {e}"))?,
            );
        }
    }
    if let Some(v) = body.get("system_instructions") {
        preset.system_instructions = v.as_str().map(String::from);
    }
    if let Some(v) = body.get("default_task") {
        preset.default_task = v.as_str().map(String::from);
    }
    if let Some(arr) = body.get("policy_ids").and_then(|v| v.as_array()) {
        preset.policy_ids = arr
            .iter()
            .filter_map(|x| x.as_str().map(Id::from))
            .collect();
    }

    Ok((preset, explicit_id.is_some()))
}

pub async fn handle_preset_cmd(req: &ApiRequest) -> ApiResponse {
    let req_owned = req.clone();
    match tokio::task::spawn_blocking(move || handle_preset_cmd_sync(&req_owned)).await {
        Ok(resp) => resp,
        Err(e) => ApiResponse::err(&req.id, "InternalError", format!("preset task failed: {e}")),
    }
}

fn handle_preset_cmd_sync(req: &ApiRequest) -> ApiResponse {
    let mut store = match crate::presets::PresetStore::load_default() {
        Ok(s) => s,
        Err(e) => return ApiResponse::err(&req.id, "InternalError", e.to_string()),
    };

    match req.cmd.as_str() {
        "preset.list" => ApiResponse::ok(&req.id, json!({ "presets": store.list() })),
        "preset.get" => {
            let Some(key) = preset_lookup_key(&req.params) else {
                return ApiResponse::err(
                    &req.id,
                    "ValidationError",
                    "Missing required param: name or preset_id",
                );
            };
            match store.get(&key) {
                Some(p) => match serde_json::to_value(p) {
                    Ok(v) => ApiResponse::ok(&req.id, v),
                    Err(e) => ApiResponse::err(&req.id, "InternalError", e.to_string()),
                },
                None => ApiResponse::err(&req.id, "NotFound", format!("Preset '{key}' not found")),
            }
        }
        "preset.create" => {
            let (preset, _) = match parse_preset_from_params(&req.params, None) {
                Ok(v) => v,
                Err(e) => return ApiResponse::err(&req.id, "ValidationError", e),
            };
            match store.create(preset) {
                Ok(saved) => ApiResponse::ok(&req.id, json!({ "preset": saved })),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "preset.upsert" | "preset.update" => {
            let body = req
                .params
                .get("preset")
                .filter(|v| v.is_object())
                .unwrap_or(&req.params);
            let existing = body
                .get("id")
                .or_else(|| body.get("preset_id"))
                .and_then(|v| v.as_str())
                .and_then(|id| store.get(id))
                .or_else(|| {
                    body.get("name")
                        .and_then(|v| v.as_str())
                        .and_then(|name| store.get(name))
                })
                .cloned();
            let (preset, has_explicit_id) =
                match parse_preset_from_params(&req.params, existing.as_ref()) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(&req.id, "ValidationError", e),
                };
            match store.upsert(preset, !has_explicit_id) {
                Ok(saved) => ApiResponse::ok(&req.id, json!({ "preset": saved })),
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        "preset.remove" | "preset.delete" => {
            let Some(key) = preset_lookup_key(&req.params) else {
                return ApiResponse::err(
                    &req.id,
                    "ValidationError",
                    "Missing required param: name or preset_id",
                );
            };
            match store.remove(&key) {
                Ok(removed) => {
                    ApiResponse::ok(&req.id, json!({ "removed": true, "preset": removed }))
                }
                Err(e) => ApiResponse::err(&req.id, classify_error(&e), e.to_string()),
            }
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

pub async fn handle_notification_cmd(
    req: &ApiRequest,
    notification_config: &Option<crate::notifications::NotificationConfig>,
) -> ApiResponse {
    match req.cmd.as_str() {
        "notification.test" => {
            let cfg = match notification_config {
                Some(c) => c.clone(),
                None => {
                    let config_path = std::env::var("AC_CONFIG")
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|_| {
                            crate::platform::paths::config_dir().join("config.toml")
                        });
                    crate::config::Config::load_or_default(&config_path).notifications
                }
            };
            let title = req.params.get("title").and_then(|v| v.as_str());
            let body = req.params.get("body").and_then(|v| v.as_str());
            let dispatcher = crate::notifications::NotificationDispatcher::new(cfg);
            let report = dispatcher.send_test(title, body).await;
            ApiResponse::ok(&req.id, json!(report))
        }
        other => ApiResponse::err(&req.id, "NotFound", format!("Unknown command: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_bounded_line_rejects_oversized_unterminated_input() {
        let (mut writer, reader) = tokio::io::duplex(256);
        tokio::spawn(async move {
            let _ = writer.write_all(&[b'x'; 128]).await;
        });
        let mut buf_reader = BufReader::new(reader);
        let res = read_bounded_line(&mut buf_reader, 32).await.unwrap();
        assert_eq!(res, BoundedLine::TooLarge);
    }

    #[tokio::test]
    async fn handle_connection_io_rejects_oversized_line_with_payload_too_large() {
        let (tx, _) = broadcast::channel(16);
        let (mgr_tx, _mgr_rx) = tokio::sync::mpsc::channel(16);
        let mgr_handle = SessionManagerHandle::new(mgr_tx);

        let (mut client_w, server_r) = tokio::io::duplex(256);
        let (server_w, client_r) = tokio::io::duplex(256);

        let server_task = tokio::spawn(async move {
            handle_connection_io(
                server_r, server_w, mgr_handle, None, None, None, None, None, tx, 64,
            )
            .await
        });

        client_w.write_all(&[b'a'; 128]).await.unwrap();
        let mut resp_reader = BufReader::new(client_r);
        let mut resp_line = String::new();
        resp_reader.read_line(&mut resp_line).await.unwrap();
        let resp: ApiResponse = serde_json::from_str(&resp_line).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.error.as_ref().unwrap().code, "PayloadTooLarge");
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn subscribe_with_catchup_captures_events_emitted_during_query() {
        let (tx, _) = broadcast::channel::<AgentEvent>(16);
        let (mgr_tx, mut mgr_rx) = tokio::sync::mpsc::channel(8);
        let mgr_handle = SessionManagerHandle::new(mgr_tx);

        let tx_emit = tx.clone();
        tokio::spawn(async move {
            if let Some(crate::session::manager::SessionCmd::QueryEventsSince { reply, .. }) =
                mgr_rx.recv().await
            {
                let mut e1 = AgentEvent::new(
                    crate::types::EventKind::SessionCreated,
                    None,
                    json!({}),
                    "test",
                );
                e1.seq = 1;
                // Emit e2 AFTER e1 was queried/snapshotted but BEFORE query returns
                let mut e2 = AgentEvent::new(
                    crate::types::EventKind::SessionStarted,
                    None,
                    json!({}),
                    "test",
                );
                e2.seq = 2;
                let _ = tx_emit.send(e2);
                let _ = reply.send(Ok(vec![e1]));
            }
        });

        let filter = SubscriptionFilter {
            since_seq: Some(0),
            ..Default::default()
        };
        let (mut rx, replay, watermark) = subscribe_with_catchup(&mgr_handle, &tx, &filter).await;
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].seq, 1);
        assert_eq!(watermark, Some(1));

        let live = rx.recv().await.unwrap();
        assert_eq!(live.seq, 2);
        assert!(!watermark.is_some_and(|w| live.seq <= w));
    }

    #[tokio::test]
    async fn ipc_rejects_out_of_range_integer_parameters_with_validation_error() {
        let (_tx, _) = broadcast::channel::<AgentEvent>(4);
        let (mgr_tx, _mgr_rx) = tokio::sync::mpsc::channel(4);
        let mgr = SessionManagerHandle::new(mgr_tx);

        let acct_store = crate::account_manager::AccountStore::open_in_memory().unwrap();
        let acct_mgr = Some(AccountManagerHandle::new(
            crate::account_manager::AccountManager::new(acct_store).unwrap(),
        ));
        let pol_store = crate::policy_engine::PolicyStore::open_in_memory().unwrap();
        let pol_engine = Some(PolicyEngineHandle::new(
            crate::policy_engine::PolicyEngine::new(pol_store).unwrap(),
        ));

        for (cmd, params) in [
            (
                "account.register",
                json!({
                    "label": "overflow",
                    "provider": "mock",
                    "agent_types": ["mock"],
                    "credential_ref": "env:X",
                    "concurrency_cap": 256
                }),
            ),
            (
                "account.register",
                json!({
                    "label": "zero",
                    "provider": "mock",
                    "agent_types": ["mock"],
                    "credential_ref": "env:X",
                    "concurrency_cap": 0
                }),
            ),
            (
                "session.resize",
                json!({ "session_id": "s1", "rows": 70000, "cols": 80 }),
            ),
            (
                "session.resize",
                json!({ "session_id": "s1", "rows": 0, "cols": 80 }),
            ),
            (
                "session.create",
                json!({ "task_description": "x", "agent_type": "mock", "rows": 70000 }),
            ),
            (
                "policy.upsert",
                json!({ "name": "huge", "priority": i64::MAX }),
            ),
        ] {
            let req = ApiRequest {
                v: 1,
                id: "t1".into(),
                cmd: cmd.into(),
                params,
            };
            let resp =
                dispatch_request(&req, &mgr, &acct_mgr, &None, &None, &pol_engine, None).await;
            assert!(!resp.ok, "expected {cmd} to fail validation");
            assert_eq!(resp.error.as_ref().unwrap().code, "ValidationError");
        }
    }

    #[tokio::test]
    async fn read_scope_rejects_session_snapshot() {
        assert!(is_mutating_cmd("session.snapshot"));

        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(4);
        let mgr = SessionManagerHandle::new(cmd_tx);
        let req = ApiRequest {
            v: 1,
            id: "snap-1".into(),
            cmd: "session.snapshot".into(),
            params: json!({ "session_id": "s1" }),
        };
        let resp = dispatch_request(
            &req,
            &mgr,
            &None,
            &None,
            &None,
            &None,
            Some(TokenScope::Read),
        )
        .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, "PermissionDenied");
    }
}
