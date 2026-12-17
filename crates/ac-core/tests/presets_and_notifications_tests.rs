//! Integration tests for Milestone 3: Session Presets (`v1.1.0` F10)
//! and Desktop Notifications / Webhook Alerts.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::{
        claude::parse_claude_event,
        mock::{MockAdapterFactory, ScriptedEvent},
        pty::{GenericPtyAdapter, PtyConfig, PtyPatternKind},
    },
    agy_launch::{AgyExecutionMode, AgyLaunchOptions, AgyPermissionMode},
    event_store::EventStore,
    interaction_hub::{InteractionHub, InteractionHubHandle, InteractionStore},
    ipc::{dispatch_request, dispatch_request_with_config},
    notifications::{
        sign_webhook_payload, DesktopNotifier, NotificationConfig, NotificationDispatcher,
        NotificationEventKind, WebhookConfig, WebhookFormat,
    },
    policy_engine::{PolicyEngine, PolicyEngineHandle, PolicyStore},
    presets::{PresetStore, SessionPreset},
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    sandbox::{SandboxBackend, SandboxPolicy},
    session::manager::{SessionManager, SessionManagerHandle},
    types::{
        Account, AccountState, AdapterEvent, AgentEvent, ApiRequest, EventKind, Id, SessionContext,
        TokenScope,
    },
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    prev_xdg: Option<String>,
    prev_cfg: Option<String>,
}

impl EnvGuard {
    fn set(xdg_config_home: &std::path::Path, ac_config: Option<&std::path::Path>) -> Self {
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_cfg = std::env::var("AC_CONFIG").ok();
        std::env::set_var("XDG_CONFIG_HOME", xdg_config_home);
        match ac_config {
            Some(p) => std::env::set_var("AC_CONFIG", p),
            None => std::env::remove_var("AC_CONFIG"),
        }
        Self { prev_xdg, prev_cfg }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match &self.prev_cfg {
            Some(v) => std::env::set_var("AC_CONFIG", v),
            None => std::env::remove_var("AC_CONFIG"),
        }
    }
}

#[derive(Default)]
struct MockDesktopNotifier {
    calls: Mutex<Vec<(String, String)>>,
}

impl MockDesktopNotifier {
    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

impl DesktopNotifier for MockDesktopNotifier {
    fn notify<'a>(
        &'a self,
        title: &'a str,
        body: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        self.calls
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone, Debug)]
struct CapturedHttpRequest {
    headers: std::collections::HashMap<String, String>,
    body: Vec<u8>,
}

async fn spawn_webhook_receiver() -> (
    String,
    Arc<Mutex<Vec<CapturedHttpRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/hook");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&captured_bg);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;

                loop {
                    let Ok(n) = sock.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr_str.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }

                if let Some(end) = header_end {
                    let hdr_str = String::from_utf8_lossy(&buf[..end - 4]);
                    let mut headers = std::collections::HashMap::new();
                    for line in hdr_str.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let body_end = (end + content_len).min(buf.len());
                    let body = buf[end..body_end].to_vec();
                    cap.lock()
                        .unwrap()
                        .push(CapturedHttpRequest { headers, body });
                }

                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });

    (url, captured, handle)
}

async fn setup_ipc_harness(
    tmp: &std::path::Path,
) -> (
    SessionManagerHandle,
    Option<AccountManagerHandle>,
    Option<ProjectRegistryHandle>,
    Option<InteractionHubHandle>,
    Option<PolicyEngineHandle>,
    broadcast::Sender<AgentEvent>,
) {
    let store = EventStore::open_in_memory().unwrap();
    let (event_tx, _) = broadcast::channel::<AgentEvent>(256);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);

    let pol_store = PolicyStore::open(&tmp.join("policies.db")).unwrap();
    let policy_engine = PolicyEngine::new(pol_store).unwrap();
    let policy_handle = PolicyEngineHandle::new(policy_engine);

    let pol_store2 = PolicyStore::open(&tmp.join("policies2.db")).unwrap();
    let policy_engine2 = PolicyEngine::new(pol_store2).unwrap();
    let int_store = InteractionStore::open(&tmp.join("interactions.db")).unwrap();
    let hub = InteractionHub::new(int_store, policy_engine2).unwrap();
    let hub_handle = InteractionHubHandle::new(hub);

    let acct_store = AccountStore::open(&tmp.join("accounts.db")).unwrap();
    let acct_mgr = AccountManager::new(acct_store).unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let proj_store = ProjectStore::open(&tmp.join("projects.db")).unwrap();
    let proj_reg = ProjectRegistry::new(proj_store).unwrap();
    let proj_handle = ProjectRegistryHandle::new(proj_reg);

    let factory = Box::new(MockAdapterFactory::always(vec![ScriptedEvent::immediate(
        AdapterEvent::Ready,
    )]));
    let manager = SessionManager::new(store, cmd_rx, event_tx.clone(), 3, factory)
        .with_account_manager_handle(acct_handle.clone())
        .with_project_registry_handle(proj_handle.clone())
        .with_interaction_hub(hub_handle.clone());
    tokio::spawn(async move { manager.run().await });

    (
        SessionManagerHandle::new(cmd_tx),
        Some(acct_handle),
        Some(proj_handle),
        Some(hub_handle),
        Some(policy_handle),
        event_tx,
    )
}

#[test]
fn preset_store_crud_and_private_permissions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("presets.json");
    let mut store = PresetStore::open(&path).unwrap();

    let mut p = SessionPreset::new("  Fast-Claude  ");
    p.agent_type = "claude".into();
    p.model = Some("claude-sonnet-4-6".into());
    p.execution_mode = AgyExecutionMode::AcceptEdits;
    p.permission_mode = AgyPermissionMode::Normal;
    p.sandbox = Some(SandboxPolicy {
        enabled: true,
        backend: SandboxBackend::Auto,
        strict: false,
        allow_network: false,
        ..Default::default()
    });
    p.system_instructions = Some("Follow repo rules.".into());
    p.default_task = Some("Run audit".into());

    let created = store.create(p).unwrap();
    assert_eq!(created.name, "Fast-Claude");
    assert!(path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "presets.json must have 0o600 permissions");
    }

    // Duplicate case-insensitive name rejected
    assert!(store.create(SessionPreset::new("fast-claude")).is_err());

    // Upsert by name updates existing entry
    let mut update = SessionPreset::new("FAST-CLAUDE");
    update.description = Some("Updated desc".into());
    update.agent_type = "claude".into();
    let upserted = store.upsert(update, true).unwrap();
    assert_eq!(upserted.id, created.id);
    assert_eq!(upserted.description.as_deref(), Some("Updated desc"));

    // Reload from disk and verify
    let reloaded = PresetStore::open(&path).unwrap();
    assert_eq!(reloaded.list().len(), 1);
    assert_eq!(reloaded.get("fast-claude").unwrap().id, created.id);

    // Starter presets exist and contain expected defaults
    let starters = PresetStore::starter_presets();
    assert_eq!(starters.len(), 3);
    assert!(starters.iter().any(|s| s.name == "safe-review"));
    assert!(starters.iter().any(|s| s.name == "claude-sandboxed"));
    assert!(starters.iter().any(|s| s.name == "agy-accept-edits"));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn ipc_preset_crud_scope_and_session_run_merging() {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempdir().unwrap();
    let xdg_dir = tmp.path().join("xdg");
    let ws_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let _env = EnvGuard::set(&xdg_dir, None);

    let (mgr, acct_mgr, proj_reg, hub, policy, _tx) = setup_ipc_harness(tmp.path()).await;

    // Register a claude account matching preset tags & label
    let claude_acct = Account::new(
        "Claude Work".into(),
        "claude".into(),
        vec!["claude".into(), "agy".into()],
        "ref:none".into(),
        4,
        vec!["prod".into()],
    );
    let claude_acct_id = acct_mgr
        .as_ref()
        .unwrap()
        .0
        .lock()
        .unwrap()
        .register(claude_acct)
        .unwrap();

    // 1. Read token cannot mutate presets
    let read_create = ApiRequest {
        v: 1,
        id: "r1".into(),
        cmd: "preset.create".into(),
        params: json!({ "name": "blocked-by-read" }),
    };
    let resp = dispatch_request(
        &read_create,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Read),
    )
    .await;
    assert!(!resp.ok);
    assert_eq!(resp.error.unwrap().code, "PermissionDenied");

    // 2. Read token CAN list presets (includes starters on fresh config)
    let list_req = ApiRequest {
        v: 1,
        id: "r2".into(),
        cmd: "preset.list".into(),
        params: json!({}),
    };
    let resp = dispatch_request(
        &list_req,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Read),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);
    assert!(resp.result.unwrap()["presets"].as_array().unwrap().len() >= 3);

    // 3. Create custom preset via IPC
    let create_req = ApiRequest {
        v: 1,
        id: "w1".into(),
        cmd: "preset.create".into(),
        params: json!({
            "name": "claude-audit",
            "description": "Sandboxed Claude audit",
            "agent_type": "claude",
            "account": "Claude Work",
            "working_dir": ws_dir.to_string_lossy(),
            "model": "claude-sonnet-4-6",
            "execution_mode": "plan",
            "permission_mode": "normal",
            "sandbox": {
                "enabled": true,
                "backend": "auto",
                "strict": false,
                "allow_network": false
            },
            "system_instructions": "Read-only audit.",
            "default_task": "Audit crate dependencies"
        }),
    };
    let resp = dispatch_request(
        &create_req,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);

    // 4. session.run with preset (no explicit task -> uses system_instructions + default_task)
    let run_req = ApiRequest {
        v: 1,
        id: "run1".into(),
        cmd: "session.run".into(),
        params: json!({
            "preset": "claude-audit"
        }),
    };
    let resp = dispatch_request(
        &run_req,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);
    let sid1 = Id::from(resp.result.unwrap()["session_id"].as_str().unwrap());
    let s1 = mgr.get(sid1).await.unwrap().unwrap();
    assert_eq!(s1.agent_type, "claude");
    assert_eq!(s1.account_id, Some(claude_acct_id.clone()));
    assert_eq!(
        s1.task_description,
        "Read-only audit.\n\nAudit crate dependencies"
    );
    let launch1 = s1.launch.expect("launch options should be populated");
    assert_eq!(launch1.execution_mode, AgyExecutionMode::Plan);
    assert_eq!(launch1.permission_mode, AgyPermissionMode::Normal);
    assert_eq!(launch1.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(
        launch1.working_dir.as_deref(),
        Some(ws_dir.to_string_lossy().as_ref())
    );
    assert!(launch1.sandbox_policy.as_ref().unwrap().enabled);
    assert!(!launch1.sandbox_policy.as_ref().unwrap().allow_network);

    // 5. session.create with explicit task & execution_mode override
    let create_sess_req = ApiRequest {
        v: 1,
        id: "create1".into(),
        cmd: "session.create".into(),
        params: json!({
            "preset": "claude-audit",
            "task_description": "Check IPC auth",
            "launch": { "execution_mode": "accept-edits" }
        }),
    };
    let resp = dispatch_request(
        &create_sess_req,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);
    let sid2 = Id::from(resp.result.unwrap()["session_id"].as_str().unwrap());
    let s2 = mgr.get(sid2).await.unwrap().unwrap();
    assert_eq!(s2.task_description, "Read-only audit.\n\nCheck IPC auth");
    let launch2: AgyLaunchOptions = s2.launch.unwrap();
    assert_eq!(launch2.execution_mode, AgyExecutionMode::AcceptEdits);
    // Preset sandbox still inherited when not overridden
    assert!(launch2.sandbox_policy.as_ref().unwrap().enabled);

    // 6. Verify preset merging with project name & account_tags
    let proj_dir = tmp.path().join("proj-repo");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let project = ac_core::types::Project::new(
        "MyApp".into(),
        proj_dir.to_string_lossy().into_owned(),
        Some("claude".into()),
        vec!["prod".into()],
        ac_core::types::WorkspacePolicy::Shared,
    );
    let proj_id = proj_reg
        .as_ref()
        .unwrap()
        .0
        .lock()
        .unwrap()
        .register(project)
        .unwrap();

    let tagged_req = ApiRequest {
        v: 1,
        id: "w2".into(),
        cmd: "preset.create".into(),
        params: json!({
            "name": "tagged-proj",
            "agent_type": "claude",
            "account_tags": ["prod"],
            "project": "MyApp",
            "default_task": "Run tests"
        }),
    };
    let resp = dispatch_request(
        &tagged_req,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);

    let run_tagged = ApiRequest {
        v: 1,
        id: "run2".into(),
        cmd: "session.run".into(),
        params: json!({ "preset": "tagged-proj" }),
    };
    let resp = dispatch_request(
        &run_tagged,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);
    let sid3 = Id::from(resp.result.unwrap()["session_id"].as_str().unwrap());
    let s3 = mgr.get(sid3).await.unwrap().unwrap();
    assert_eq!(s3.project_id, Some(proj_id));
    assert_eq!(s3.account_id, Some(claude_acct_id));
    assert_eq!(s3.task_description, "Run tests");

    // 7. Remove preset
    let rm_req = ApiRequest {
        v: 1,
        id: "rm1".into(),
        cmd: "preset.remove".into(),
        params: json!({ "name": "claude-audit" }),
    };
    let resp = dispatch_request(
        &rm_req,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);
    assert_eq!(resp.result.unwrap()["removed"], true);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn notification_test_scope_and_webhook_delivery() {
    let _lock = ENV_LOCK.lock().unwrap();
    let tmp = tempdir().unwrap();
    let (mgr, acct_mgr, proj_reg, hub, policy, _tx) = setup_ipc_harness(tmp.path()).await;
    let (hook_url, captured, _srv) = spawn_webhook_receiver().await;

    let notif_cfg = NotificationConfig {
        desktop_enabled: false,
        events: NotificationEventKind::all(),
        cooldown_secs: 10,
        webhooks: vec![WebhookConfig {
            name: "test-hook".into(),
            url: hook_url,
            format: WebhookFormat::GenericJson,
            events: NotificationEventKind::all(),
            secret: Some("hmac-test-secret".into()),
            timeout_ms: 2000,
            enabled: true,
        }],
    };

    // TokenScope::Read must be rejected
    let req_read = ApiRequest {
        v: 1,
        id: "nt-read".into(),
        cmd: "notification.test".into(),
        params: json!({}),
    };
    let resp_read = dispatch_request_with_config(
        &req_read,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Read),
        &Some(notif_cfg.clone()),
    )
    .await;
    assert!(!resp_read.ok);
    assert_eq!(resp_read.error.unwrap().code, "PermissionDenied");

    // TokenScope::Write succeeds and delivers signed webhook
    let req_write = ApiRequest {
        v: 1,
        id: "nt-write".into(),
        cmd: "notification.test".into(),
        params: json!({
            "title": "Test Title",
            "body": "Test Body"
        }),
    };
    let resp_write = dispatch_request_with_config(
        &req_write,
        &mgr,
        &acct_mgr,
        &proj_reg,
        &hub,
        &policy,
        Some(TokenScope::Write),
        &Some(notif_cfg),
    )
    .await;
    assert!(resp_write.ok, "{:?}", resp_write.error);
    let result = resp_write.result.unwrap();
    assert_eq!(result["webhooks_sent"], 1);
    assert_eq!(result["webhooks_failed"], 0);

    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let expected_sig = sign_webhook_payload("hmac-test-secret", &reqs[0].body);
    assert_eq!(
        reqs[0]
            .headers
            .get("x-agentcontroll-signature")
            .map(String::as_str),
        Some(expected_sig.as_str())
    );
    let body_text = String::from_utf8_lossy(&reqs[0].body);
    assert!(body_text.contains("Test Title"));
    assert!(body_text.contains("Test Body"));
    assert!(!body_text.contains("hmac-test-secret"));
}

#[tokio::test]
async fn claude_and_pty_quota_exhausted_triggers_account_exhausted_event() {
    // 1. Structured Claude event parsing distinguishes QuotaExhausted from RateLimitSignal
    let q1 = parse_claude_event(
        r#"{"type":"error","error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#,
    )
    .unwrap();
    assert!(matches!(q1, AdapterEvent::QuotaExhausted { .. }));

    let q2 = parse_claude_event(
        r#"{"type":"error","message":"Your credit balance is too low to access the Anthropic API"}"#,
    )
    .unwrap();
    assert!(matches!(q2, AdapterEvent::QuotaExhausted { .. }));

    let q3 =
        parse_claude_event(r#"{"type":"error","message":"Billing hard limit reached"}"#).unwrap();
    assert!(matches!(q3, AdapterEvent::QuotaExhausted { .. }));

    let q4 = parse_claude_event(r#"{"type":"error","message":"Quota exhausted for workspace"}"#)
        .unwrap();
    assert!(matches!(q4, AdapterEvent::QuotaExhausted { .. }));

    let rl = parse_claude_event(
        r#"{"type":"error","error":{"type":"rate_limit_error"},"back_off_secs":30}"#,
    )
    .unwrap();
    assert!(matches!(rl, AdapterEvent::RateLimitSignal { .. }));

    // 2. PTY pattern rule emits AdapterEvent::QuotaExhausted
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let ctx = SessionContext::new(Id::new(), "pty quota".into(), "generic-pty".into());
    let cfg = PtyConfig::new("sh")
        .with_args(["-c", "echo 'Error: credit balance is too low'"])
        .with_pattern(
            r"(?i)(quota exhausted|insufficient_quota|credit balance is too low|billing hard limit)",
            PtyPatternKind::QuotaExhausted { reason: None },
        )
        .unwrap();
    let _handle = GenericPtyAdapter::spawn(&ctx, cfg, tx).unwrap();
    let mut got_quota = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            if matches!(evt, AdapterEvent::QuotaExhausted { .. }) {
                got_quota = true;
                break;
            }
        }
    }
    assert!(
        got_quota,
        "PTY pattern must emit AdapterEvent::QuotaExhausted"
    );

    // 3. SessionManager marks bound account Exhausted & emits EventKind::AccountExhausted
    let store = EventStore::open_in_memory().unwrap();
    let (event_tx, mut event_rx) = broadcast::channel::<AgentEvent>(64);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(32);

    let acct_store = AccountStore::open_in_memory().unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let acct = Account::new(
        "Quota Test".into(),
        "claude".into(),
        vec!["mock".into()],
        "ref:none".into(),
        2,
        vec![],
    );
    let aid = acct_mgr.register(acct).unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let factory = Box::new(MockAdapterFactory::always(vec![
        ScriptedEvent::immediate(AdapterEvent::Ready),
        ScriptedEvent::delayed(
            30,
            AdapterEvent::QuotaExhausted {
                reason: Some("credit balance is too low".into()),
            },
        ),
    ]));
    let manager = SessionManager::new(store, cmd_rx, event_tx, 3, factory)
        .with_account_manager_handle(acct_handle.clone());
    tokio::spawn(async move { manager.run().await });

    let mgr = SessionManagerHandle::new(cmd_tx);
    let sid = mgr
        .create_with_context("test quota".into(), "mock".into(), None, Some(aid.clone()))
        .await
        .unwrap();
    mgr.start(sid.clone()).await.unwrap();

    let mut saw_exhausted = false;
    let wait_until = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < wait_until {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await
        {
            if ev.kind == EventKind::AccountExhausted && ev.session_id.as_ref() == Some(&sid) {
                assert_eq!(ev.payload["account_id"].as_str(), Some(aid.0.as_str()));
                assert_eq!(
                    ev.payload["reason"].as_str(),
                    Some("credit balance is too low")
                );
                saw_exhausted = true;
                break;
            }
        }
    }
    assert!(
        saw_exhausted,
        "Expected EventKind::AccountExhausted broadcast"
    );

    let acct_after = acct_handle.0.lock().unwrap().get(&aid).unwrap().clone();
    assert_eq!(acct_after.state, AccountState::Exhausted);
}

#[tokio::test]
async fn notification_dispatcher_filters_cooldown_and_delivers_all_three_kinds() {
    let (hook_all_url, cap_all, _srv1) = spawn_webhook_receiver().await;
    let (hook_crash_url, cap_crash, _srv2) = spawn_webhook_receiver().await;
    let (hook_disabled_url, cap_disabled, _srv3) = spawn_webhook_receiver().await;

    let secret = "webhook-hmac-secret-xyz";
    let cfg = NotificationConfig {
        desktop_enabled: true,
        events: vec![
            NotificationEventKind::HumanInterventionRequired,
            NotificationEventKind::SessionCrashed,
            NotificationEventKind::QuotaExhausted,
        ],
        cooldown_secs: 60,
        webhooks: vec![
            WebhookConfig {
                name: "all-json".into(),
                url: hook_all_url,
                format: WebhookFormat::GenericJson,
                events: NotificationEventKind::all(),
                secret: Some(secret.into()),
                timeout_ms: 2000,
                enabled: true,
            },
            WebhookConfig {
                name: "crashes-slack".into(),
                url: hook_crash_url,
                format: WebhookFormat::Slack,
                events: vec![NotificationEventKind::SessionCrashed],
                secret: None,
                timeout_ms: 2000,
                enabled: true,
            },
            WebhookConfig {
                name: "disabled-discord".into(),
                url: hook_disabled_url,
                format: WebhookFormat::Discord,
                events: NotificationEventKind::all(),
                secret: None,
                timeout_ms: 2000,
                enabled: false,
            },
        ],
    };

    let mock_desktop = Arc::new(MockDesktopNotifier::default());
    let dispatcher = Arc::new(NotificationDispatcher::with_notifier(
        cfg,
        mock_desktop.clone(),
    ));

    let sid = Id::from("sess-notif-1");
    let aid = Id::from("acct-notif-1");

    // 1. Policy-triggered ApprovalRequested must NOT trigger notification
    let policy_ev = AgentEvent::new(
        EventKind::ApprovalRequested,
        Some(sid.clone()),
        json!({"tool_name": "read_file", "prompt": "read"}),
        "policy",
    );
    let rep_policy = dispatcher.dispatch_event(&policy_ev).await;
    assert!(!rep_policy.matched);

    // 2. Human-escalated ApprovalRequested -> HumanInterventionRequired
    let human_ev = AgentEvent::new(
        EventKind::ApprovalRequested,
        Some(sid.clone()),
        json!({"tool_name": "Bash", "prompt": "Allow bash?"}),
        "interaction_hub",
    );
    let rep_human = dispatcher.dispatch_event(&human_ev).await;
    assert!(rep_human.matched && !rep_human.deduplicated);
    assert!(rep_human.desktop_sent);
    assert_eq!(rep_human.webhooks_sent, 1);

    // 3. Rapid AgentQuestion on same session -> deduplicated by cooldown
    let q_ev = AgentEvent::new(
        EventKind::AgentQuestion,
        Some(sid.clone()),
        json!({"prompt": "Confirm?"}),
        "interaction_hub",
    );
    let rep_dup = dispatcher.dispatch_event(&q_ev).await;
    assert!(rep_dup.matched && rep_dup.deduplicated);
    assert!(!rep_dup.desktop_sent);
    assert_eq!(rep_dup.webhooks_sent, 0);

    // 4. SessionCrashed -> delivered to desktop + GenericJson + Slack
    let crash_ev = AgentEvent::new(
        EventKind::SessionCrashed,
        Some(sid.clone()),
        json!({"exit_code": 137, "reason": "killed"}),
        "adapter",
    );
    let rep_crash = dispatcher.dispatch_event(&crash_ev).await;
    assert!(rep_crash.desktop_sent);
    assert_eq!(rep_crash.webhooks_sent, 2);

    // 5. AccountExhausted via broadcast loop -> QuotaExhausted
    let (tx, rx) = broadcast::channel(16);
    let bg = Arc::clone(&dispatcher);
    let bg_handle = tokio::spawn(async move { bg.run(rx).await });
    tx.send(AgentEvent::new(
        EventKind::AccountExhausted,
        Some(sid.clone()),
        json!({"account_id": aid, "reason": "insufficient_quota"}),
        "adapter",
    ))
    .unwrap();
    drop(tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), bg_handle).await;

    // Wait briefly for spawned webhook delivery
    for _ in 0..20 {
        if cap_all.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(mock_desktop.calls().len(), 3);
    assert!(cap_disabled.lock().unwrap().is_empty());

    let crash_reqs = cap_crash.lock().unwrap().clone();
    assert_eq!(crash_reqs.len(), 1);
    let slack_json: serde_json::Value = serde_json::from_slice(&crash_reqs[0].body).unwrap();
    assert!(slack_json["text"]
        .as_str()
        .unwrap()
        .contains("Session Crashed"));

    let all_reqs = cap_all.lock().unwrap().clone();
    assert_eq!(all_reqs.len(), 3);
    for r in &all_reqs {
        let sig = r
            .headers
            .get("x-agentcontroll-signature")
            .expect("HMAC signature header must be present");
        assert_eq!(sig, &sign_webhook_payload(secret, &r.body));
        let raw = String::from_utf8_lossy(&r.body);
        assert!(
            !raw.contains(secret),
            "Secret must never leak into webhook body"
        );
    }
}
