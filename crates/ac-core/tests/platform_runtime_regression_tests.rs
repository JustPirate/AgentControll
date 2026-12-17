//! Regression tests probing platform IPC/paths, preset merging/validation,
//! notification burst deduplication/HMAC/scope, and quota vs rate-limit splitting.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::{
        claude::parse_claude_event,
        mock::{MockAdapterFactory, ScriptedEvent},
        pty::{GenericPtyAdapter, PtyConfig, PtyPatternKind},
    },
    event_store::EventStore,
    interaction_hub::{InteractionHub, InteractionHubHandle, InteractionStore},
    ipc::{dispatch_request, dispatch_request_with_config},
    notifications::{
        DesktopNotifier, NotificationConfig, NotificationDispatcher, NotificationEventKind,
        WebhookConfig, WebhookFormat,
    },
    platform::{
        ipc::{split_stream, IpcListener, IpcStream},
        paths::{find_executable_in_path, split_path_env},
    },
    policy_engine::{PolicyEngine, PolicyEngineHandle, PolicyStore},
    presets::{PresetStore, SessionPreset},
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    sandbox::SandboxBackend,
    session::manager::{SessionManager, SessionManagerHandle},
    types::{
        Account, AdapterEvent, AgentEvent, ApiRequest, EventKind, Id, SessionContext, TokenScope,
    },
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvVarGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvVarGuard {
    fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for (k, v) in vars {
            saved.push((*k, std::env::var(k).ok()));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.drain(..).rev() {
            match prev {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn independent_hmac_sha256_hex(secret: &[u8], data: &[u8]) -> String {
    let mut k_pad = [0u8; 64];
    if secret.len() > 64 {
        let d = Sha256::digest(secret);
        k_pad[..32].copy_from_slice(&d);
    } else {
        k_pad[..secret.len()].copy_from_slice(secret);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }
    let inner = {
        let mut h = Sha256::new();
        h.update(ipad);
        h.update(data);
        h.finalize()
    };
    let outer = {
        let mut h = Sha256::new();
        h.update(opad);
        h.update(inner);
        h.finalize()
    };
    let mut hex = String::with_capacity(64);
    for b in outer {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("sha256={hex}")
}

#[derive(Default)]
struct CountingDesktopNotifier {
    calls: Mutex<Vec<(String, String)>>,
}

impl CountingDesktopNotifier {
    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl DesktopNotifier for CountingDesktopNotifier {
    fn notify<'a>(
        &'a self,
        title: &'a str,
        body: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        self.calls
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
        Box::pin(async { Ok(()) })
    }
}

async fn spawn_http_hook_sink() -> (
    String,
    Arc<Mutex<Vec<(HashMap<String, String>, Vec<u8>)>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/hook");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_bg = Arc::clone(&captured);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_bg);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut hdr_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(n) = sock.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if hdr_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            hdr_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = hdr_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                if let Some(end) = hdr_end {
                    let hdr = String::from_utf8_lossy(&buf[..end - 4]);
                    let mut headers = HashMap::new();
                    for line in hdr.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let body = buf[end..(end + content_len).min(buf.len())].to_vec();
                    cap.lock().unwrap().push((headers, body));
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

#[tokio::test]
async fn ipc_concurrent_connections_roundtrip() {
    let dir = tempdir().unwrap();
    let endpoint = dir.path().join("concurrent.sock");
    let mut listener = IpcListener::bind(&endpoint).unwrap();

    const N: usize = 24;
    let server = tokio::spawn(async move {
        let mut handlers = Vec::with_capacity(N);
        for _ in 0..N {
            let stream = listener.accept().await.unwrap();
            handlers.push(tokio::spawn(async move {
                let (r, mut w) = split_stream(stream);
                let mut lines = BufReader::new(r).lines();
                let line = lines.next_line().await.unwrap().unwrap();
                w.write_all(format!("ack:{line}\n").as_bytes())
                    .await
                    .unwrap();
                w.flush().await.unwrap();
            }));
        }
        join_all(handlers).await;
    });

    let clients = (0..N).map(|i| {
        let ep = endpoint.clone();
        tokio::spawn(async move {
            let stream = IpcStream::connect(&ep).await.unwrap();
            let (r, mut w) = split_stream(stream);
            let msg = format!("worker-{i}");
            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
            w.flush().await.unwrap();
            let mut lines = BufReader::new(r).lines();
            let reply = lines.next_line().await.unwrap().unwrap();
            assert_eq!(reply, format!("ack:{msg}"));
        })
    });

    for res in join_all(clients).await {
        res.unwrap();
    }
    server.await.unwrap();
}

#[tokio::test]
async fn ipc_stale_socket_replacement_and_live_collision() {
    let dir = tempdir().unwrap();
    let endpoint = dir.path().join("daemon.sock");

    // 1. Leave a stale/dead Unix socket on disk, then bind over it
    #[cfg(unix)]
    {
        let dead = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
        drop(dead);
        assert!(
            endpoint.exists(),
            "stale socket file should remain after drop"
        );
    }

    let mut live_listener = IpcListener::bind(&endpoint).unwrap();

    // 2. Live-daemon collision: binding a second listener must fail without breaking live listener
    let err = match IpcListener::bind(&endpoint) {
        Ok(_) => panic!("second bind on active endpoint must fail"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("already listening"),
        "unexpected collision error: {err}"
    );

    // 3. Original live listener still accepts connections cleanly (after ignoring the connect-probe)
    let accept_task = tokio::spawn(async move {
        loop {
            let stream = live_listener.accept().await.unwrap();
            let (r, mut w) = split_stream(stream);
            let mut lines = BufReader::new(r).lines();
            if let Some(line) = lines.next_line().await.unwrap() {
                w.write_all(format!("live:{line}\n").as_bytes())
                    .await
                    .unwrap();
                w.flush().await.unwrap();
                break;
            }
        }
    });

    let client = IpcStream::connect(&endpoint).await.unwrap();
    let (r, mut w) = split_stream(client);
    w.write_all(b"hello\n").await.unwrap();
    w.flush().await.unwrap();
    let reply = BufReader::new(r)
        .lines()
        .next_line()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, "live:hello");
    accept_task.await.unwrap();
}

#[test]
fn paths_split_path_env_and_find_executable_in_path() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempdir().unwrap();
    let dir_nonexec = tmp.path().join("nonexec");
    let dir_exec = tmp.path().join("exec");
    let dir_missing = tmp.path().join("does-not-exist");
    std::fs::create_dir_all(&dir_nonexec).unwrap();
    std::fs::create_dir_all(&dir_exec).unwrap();

    let nonexec_file = dir_nonexec.join("probe-tool");
    std::fs::write(&nonexec_file, "#!/bin/sh\necho nonexec\n").unwrap();
    let exec_file = dir_exec.join("probe-tool");
    std::fs::write(&exec_file, "#!/bin/sh\necho exec\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&nonexec_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&exec_file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let joined_paths = std::env::join_paths([&dir_nonexec, &dir_exec, &dir_exec, &dir_missing])
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let with_empties = format!("{sep}{joined_paths}{sep}{sep}");
    let split = split_path_env(&with_empties);
    assert_eq!(
        split,
        vec![
            dir_nonexec.clone(),
            dir_exec.clone(),
            dir_exec.clone(),
            dir_missing
        ]
    );

    let _env = EnvVarGuard::set(&[("PATH", Some(&with_empties))]);
    let found = find_executable_in_path("probe-tool");
    #[cfg(unix)]
    assert_eq!(found, vec![exec_file]);
    #[cfg(not(unix))]
    assert!(!found.is_empty());

    assert!(find_executable_in_path("   ").is_empty());
    assert!(find_executable_in_path("definitely-missing-binary-xyz-999").is_empty());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn presets_validation_and_sandbox_override_probe() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempdir().unwrap();
    let xdg_cfg = tmp.path().join("xdg_cfg");
    let _env = EnvVarGuard::set(&[
        ("XDG_CONFIG_HOME", Some(xdg_cfg.to_str().unwrap())),
        ("AC_CONFIG", None),
    ]);

    // PresetStore rejects empty, whitespace-only, and control-char names
    let mut direct_store = PresetStore::open(tmp.path().join("direct-presets.json")).unwrap();
    assert!(direct_store.create(SessionPreset::new("")).is_err());
    assert!(direct_store.create(SessionPreset::new("   \t  ")).is_err());
    assert!(direct_store
        .create(SessionPreset::new("bad\nname"))
        .is_err());

    let store = EventStore::open_in_memory().unwrap();
    let (event_tx, _) = broadcast::channel::<AgentEvent>(128);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
    let acct_mgr = AccountManagerHandle::new(
        AccountManager::new(AccountStore::open(&tmp.path().join("accounts.db")).unwrap()).unwrap(),
    );
    acct_mgr
        .0
        .lock()
        .unwrap()
        .register(Account::new(
            "ClaudeAcct".into(),
            "claude".into(),
            vec!["claude".into()],
            "ref:none".into(),
            4,
            vec![],
        ))
        .unwrap();
    let proj_reg = ProjectRegistryHandle::new(
        ProjectRegistry::new(ProjectStore::open(&tmp.path().join("projects.db")).unwrap()).unwrap(),
    );
    let pol_engine =
        PolicyEngine::new(PolicyStore::open(&tmp.path().join("policies.db")).unwrap()).unwrap();
    let hub = InteractionHubHandle::new(
        InteractionHub::new(
            InteractionStore::open(&tmp.path().join("interactions.db")).unwrap(),
            PolicyEngine::new(PolicyStore::open(&tmp.path().join("policies2.db")).unwrap())
                .unwrap(),
        )
        .unwrap(),
    );
    let policy_handle = PolicyEngineHandle::new(pol_engine);

    let factory = Box::new(MockAdapterFactory::always(vec![ScriptedEvent::immediate(
        AdapterEvent::Ready,
    )]));
    let manager = SessionManager::new(store, cmd_rx, event_tx, 3, factory)
        .with_account_manager_handle(acct_mgr.clone())
        .with_project_registry_handle(proj_reg.clone())
        .with_interaction_hub(hub.clone());
    tokio::spawn(async move { manager.run().await });
    let mgr = SessionManagerHandle::new(cmd_tx);

    // IPC preset.create rejects empty / whitespace names
    for bad_name in ["", "   "] {
        let req = ApiRequest {
            v: 1,
            id: "bad-name".into(),
            cmd: "preset.create".into(),
            params: json!({ "name": bad_name }),
        };
        let resp = dispatch_request(
            &req,
            &mgr,
            &Some(acct_mgr.clone()),
            &Some(proj_reg.clone()),
            &Some(hub.clone()),
            &Some(policy_handle.clone()),
            Some(TokenScope::Write),
        )
        .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, "ValidationError");
    }

    // Create preset with sandbox enabled
    let create_req = ApiRequest {
        v: 1,
        id: "c1".into(),
        cmd: "preset.create".into(),
        params: json!({
            "name": "Strict-Claude",
            "agent_type": "claude",
            "sandbox": {
                "enabled": true,
                "backend": "bubblewrap",
                "strict": false,
                "allow_network": false
            },
            "system_instructions": "SYS_FIRST",
            "default_task": "DEFAULT_SECOND"
        }),
    };
    let resp = dispatch_request(
        &create_req,
        &mgr,
        &Some(acct_mgr.clone()),
        &Some(proj_reg.clone()),
        &Some(hub.clone()),
        &Some(policy_handle.clone()),
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp.ok, "{:?}", resp.error);

    // Case-insensitive duplicate rejected via IPC
    let dup_req = ApiRequest {
        v: 1,
        id: "dup".into(),
        cmd: "preset.create".into(),
        params: json!({ "name": "strict-claude" }),
    };
    let dup_resp = dispatch_request(
        &dup_req,
        &mgr,
        &Some(acct_mgr.clone()),
        &Some(proj_reg.clone()),
        &Some(hub.clone()),
        &Some(policy_handle.clone()),
        Some(TokenScope::Write),
    )
    .await;
    assert!(!dup_resp.ok);
    assert_eq!(dup_resp.error.unwrap().code, "AlreadyExists");

    // session.run with whitespace task_description falls back to SYS_FIRST + DEFAULT_SECOND and inherits sandbox
    let run_inherit = ApiRequest {
        v: 1,
        id: "r-inh".into(),
        cmd: "session.run".into(),
        params: json!({
            "preset": "STRICT-CLAUDE",
            "task_description": "   "
        }),
    };
    let resp_inh = dispatch_request(
        &run_inherit,
        &mgr,
        &Some(acct_mgr.clone()),
        &Some(proj_reg.clone()),
        &Some(hub.clone()),
        &Some(policy_handle.clone()),
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp_inh.ok, "{:?}", resp_inh.error);
    let sid_inh = Id::from(resp_inh.result.unwrap()["session_id"].as_str().unwrap());
    let s_inh = mgr.get(sid_inh).await.unwrap().unwrap();
    assert_eq!(s_inh.task_description, "SYS_FIRST\n\nDEFAULT_SECOND");
    let sb_inh = s_inh.launch.unwrap().sandbox_policy.unwrap();
    assert!(sb_inh.enabled);
    assert_eq!(sb_inh.backend, SandboxBackend::Bubblewrap);
    assert!(!sb_inh.allow_network);

    // session.run with explicit launch.sandbox_policy overrides preset sandbox
    let run_override = ApiRequest {
        v: 1,
        id: "r-ovr".into(),
        cmd: "session.run".into(),
        params: json!({
            "preset": "strict-claude",
            "task_description": "EXPLICIT_TASK",
            "launch": {
                "sandbox_policy": {
                    "enabled": false,
                    "backend": "off",
                    "strict": false,
                    "allow_network": true
                }
            }
        }),
    };
    let resp_ovr = dispatch_request(
        &run_override,
        &mgr,
        &Some(acct_mgr.clone()),
        &Some(proj_reg.clone()),
        &Some(hub.clone()),
        &Some(policy_handle.clone()),
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp_ovr.ok, "{:?}", resp_ovr.error);
    let sid_ovr = Id::from(resp_ovr.result.unwrap()["session_id"].as_str().unwrap());
    let s_ovr = mgr.get(sid_ovr).await.unwrap().unwrap();
    assert_eq!(s_ovr.task_description, "SYS_FIRST\n\nEXPLICIT_TASK");
    let sb_ovr = s_ovr.launch.unwrap().sandbox_policy.unwrap();
    assert!(!sb_ovr.enabled);
    assert_eq!(sb_ovr.backend, SandboxBackend::Off);
    assert!(sb_ovr.allow_network);
}

#[tokio::test]
async fn notifications_rapid_burst_dedup_and_independent_hmac() {
    let (hook_url, captured, srv) = spawn_http_hook_sink().await;
    let secret = "burst-probe-secret-123";
    let cfg = NotificationConfig {
        desktop_enabled: true,
        events: NotificationEventKind::all(),
        cooldown_secs: 60,
        webhooks: vec![WebhookConfig {
            name: "sink".into(),
            url: hook_url,
            format: WebhookFormat::GenericJson,
            events: NotificationEventKind::all(),
            secret: Some(secret.into()),
            timeout_ms: 2000,
            enabled: true,
        }],
    };
    let desktop = Arc::new(CountingDesktopNotifier::default());
    let dispatcher = Arc::new(NotificationDispatcher::with_notifier(
        cfg.clone(),
        desktop.clone(),
    ));

    // Rapid concurrent burst of 40 identical events for sess-1
    let burst = (0..40).map(|i| {
        let d = Arc::clone(&dispatcher);
        tokio::spawn(async move {
            let ev = AgentEvent::new(
                EventKind::ApprovalRequested,
                Some(Id::from("sess-1")),
                json!({"tool_name": "Bash", "prompt": format!("cmd {i}")}),
                "interaction_hub",
            );
            d.dispatch_event(&ev).await
        })
    });
    let reports = join_all(burst).await;
    let delivered_count = reports
        .iter()
        .filter(|r| {
            let rep = r.as_ref().unwrap();
            rep.matched && !rep.deduplicated
        })
        .count();
    let dedup_count = reports
        .iter()
        .filter(|r| r.as_ref().unwrap().deduplicated)
        .count();
    assert_eq!(delivered_count, 1);
    assert_eq!(dedup_count, 39);

    // Independent targets / kinds are NOT blocked by sess-1's HumanInterventionRequired cooldown
    let rep_s2 = dispatcher
        .dispatch_event(&AgentEvent::new(
            EventKind::ApprovalRequested,
            Some(Id::from("sess-2")),
            json!({"tool_name": "Edit", "prompt": "edit?"}),
            "interaction_hub",
        ))
        .await;
    assert!(!rep_s2.deduplicated && rep_s2.desktop_sent);

    let rep_crash = dispatcher
        .dispatch_event(&AgentEvent::new(
            EventKind::SessionCrashed,
            Some(Id::from("sess-1")),
            json!({"exit_code": 1, "reason": "oom"}),
            "adapter",
        ))
        .await;
    assert!(!rep_crash.deduplicated && rep_crash.desktop_sent);

    assert_eq!(desktop.count(), 3);
    let hooks = captured.lock().unwrap().clone();
    assert_eq!(hooks.len(), 3);
    for (headers, body) in &hooks {
        let sig = headers
            .get("x-agentcontroll-signature")
            .expect("missing signature header");
        assert_eq!(sig, &independent_hmac_sha256_hex(secret.as_bytes(), body));
    }

    // Verify Read token rejected on notification.test
    let store = EventStore::open_in_memory().unwrap();
    let (event_tx, _) = broadcast::channel::<AgentEvent>(16);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);
    let manager = SessionManager::new(
        store,
        cmd_rx,
        event_tx,
        3,
        Box::new(MockAdapterFactory::always(vec![])),
    );
    tokio::spawn(async move { manager.run().await });
    let mgr = SessionManagerHandle::new(cmd_tx);
    let req = ApiRequest {
        v: 1,
        id: "r-notif".into(),
        cmd: "notification.test".into(),
        params: json!({}),
    };
    let resp = dispatch_request_with_config(
        &req,
        &mgr,
        &None,
        &None,
        &None,
        &None,
        Some(TokenScope::Read),
        &Some(cfg),
    )
    .await;
    assert!(!resp.ok);
    assert_eq!(resp.error.unwrap().code, "PermissionDenied");

    srv.abort();
}

#[tokio::test]
async fn claude_and_pty_quota_vs_rate_limit_splitting_probe() {
    // 1. Structured: 429 + insufficient_quota must map to QuotaExhausted, not RateLimitSignal
    let q_429 = parse_claude_event(
        r#"{"type":"error","message":"429 insufficient_quota: credit exhausted"}"#,
    )
    .unwrap();
    assert!(matches!(q_429, AdapterEvent::QuotaExhausted { .. }));

    // Structured: rate limit without quota keywords maps to RateLimitSignal
    let rl_429 = parse_claude_event(
        r#"{"type":"error","message":"429 Too Many Requests: rate limit exceeded"}"#,
    )
    .unwrap();
    assert!(matches!(rl_429, AdapterEvent::RateLimitSignal { .. }));

    // 2. PTY pattern splitting: both QuotaExhausted and RateLimitSignal emitted distinctly
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let ctx = SessionContext::new(Id::new(), "pty split".into(), "generic-pty".into());
    let cfg = PtyConfig::new("sh")
        .with_args([
            "-c",
            "printf 'HTTP 429 too many requests\\nError: billing hard limit reached\\n'",
        ])
        .with_pattern(
            r"(?i)(quota exhausted|insufficient_quota|credit balance is too low|billing hard limit)",
            PtyPatternKind::QuotaExhausted { reason: None },
        )
        .unwrap()
        .with_pattern(
            r"(?i)(rate limit exceeded|429 too many requests)",
            PtyPatternKind::RateLimitSignal {
                back_off_secs: Some(30),
            },
        )
        .unwrap();
    let _handle = GenericPtyAdapter::spawn(&ctx, cfg, tx).unwrap();

    let mut saw_rate_limit = false;
    let mut saw_quota_exhausted = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_rate_limit && saw_quota_exhausted) {
        if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            match evt {
                AdapterEvent::RateLimitSignal { back_off_secs } => {
                    assert_eq!(back_off_secs, Some(30));
                    saw_rate_limit = true;
                }
                AdapterEvent::QuotaExhausted { reason } => {
                    assert!(reason
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains("billing hard limit"));
                    saw_quota_exhausted = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_rate_limit, "expected RateLimitSignal from PTY");
    assert!(saw_quota_exhausted, "expected QuotaExhausted from PTY");
}
