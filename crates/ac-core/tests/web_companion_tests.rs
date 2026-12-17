//! Integration tests for Milestone 4: Localhost Web Companion (`v2.0.0` F3).

use std::process::Command;
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{broadcast, mpsc},
};
use tokio_tungstenite::{
    tungstenite::{protocol::Role, Message},
    WebSocketStream,
};

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::CompositeAdapterFactory,
    event_store::EventStore,
    interaction_hub::{InteractionHub, InteractionHubHandle, InteractionStore},
    policy_engine::{PolicyEngine, PolicyStore},
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    session::manager::{SessionManager, SessionManagerHandle},
    types::{
        Account, AgentEvent, ApiResponse, EventKind, Id, Project, TokenScope, WorkspacePolicy,
    },
    web::WebCompanionServer,
    ws::TokenRegistry,
};

struct TestHarness {
    session_mgr: SessionManagerHandle,
    account_mgr: AccountManagerHandle,
    project_reg: ProjectRegistryHandle,
    interaction_hub: InteractionHubHandle,
    event_tx: broadcast::Sender<AgentEvent>,
    _dir: tempfile::TempDir,
}

async fn setup_harness() -> TestHarness {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("events.db");
    let accts_db = dir.path().join("accounts.db");
    let projs_db = dir.path().join("projects.db");
    let policies_db = dir.path().join("policies.db");
    let interactions_db = dir.path().join("interactions.db");

    let store = EventStore::open(&db_path).unwrap();
    let (event_tx, _) = broadcast::channel::<AgentEvent>(256);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);

    let acct_store = AccountStore::open(&accts_db).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    acct_mgr
        .register(Account::new(
            "Mock Account".into(),
            "mock".into(),
            vec!["mock".into()],
            "mock-ref".into(),
            4,
            vec!["test".into()],
        ))
        .unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let proj_store = ProjectStore::open(&projs_db).unwrap();
    let proj_reg = ProjectRegistry::new(proj_store).unwrap();
    let proj_handle = ProjectRegistryHandle::new(proj_reg);

    let policy_store = PolicyStore::open(&policies_db).unwrap();
    let policy_engine = PolicyEngine::new(policy_store).unwrap();
    let inter_store = InteractionStore::open(&interactions_db).unwrap();
    let inter_hub = InteractionHub::new(inter_store, policy_engine).unwrap();
    let hub_handle = InteractionHubHandle::new(inter_hub);

    let acct_mgr2 = AccountManager::new(AccountStore::open(&accts_db).unwrap()).unwrap();
    let adapter_factory = Box::new(CompositeAdapterFactory::new());
    let mut manager = SessionManager::new(store, cmd_rx, event_tx.clone(), 3, adapter_factory)
        .with_account_manager(acct_mgr2)
        .with_project_registry_handle(proj_handle.clone())
        .with_interaction_hub(hub_handle.clone());
    manager.recover_from_store().unwrap();

    let session_mgr = SessionManagerHandle::new(cmd_tx);
    tokio::spawn(async move { manager.run().await });

    TestHarness {
        session_mgr,
        account_mgr: acct_handle,
        project_reg: proj_handle,
        interaction_hub: hub_handle,
        event_tx,
        _dir: dir,
    }
}

async fn spawn_web_server(
    h: &TestHarness,
    tokens: TokenRegistry,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let srv = WebCompanionServer::bind(
        "127.0.0.1:0",
        h.session_mgr.clone(),
        h.event_tx.clone(),
        tokens,
    )
    .await
    .unwrap()
    .with_account_manager(h.account_mgr.clone())
    .with_project_registry(h.project_reg.clone())
    .with_interaction_hub(h.interaction_hub.clone());
    let addr = srv.local_addr().unwrap();
    let handle = tokio::spawn(async move { srv.run().await });
    (addr, handle)
}

async fn resp_json<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> T {
    let bytes = resp.bytes().await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn post_json_req(http: &reqwest::Client, url: String, body: &Value) -> reqwest::RequestBuilder {
    http.post(url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(body).unwrap())
}

async fn send_raw_http(addr: std::net::SocketAddr, raw: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw).await.unwrap();
    stream.flush().await.unwrap();
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut resp)).await;
    String::from_utf8_lossy(&resp).into_owned()
}

fn build_masked_ws_text_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    // FIN=1, opcode=0x1 (text)
    frame.push(0x81);
    let mask_key = [0x12u8, 0x34, 0x56, 0x78];
    if payload.len() < 126 {
        frame.push(0x80 | (payload.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask_key);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask_key[i % 4]);
    }
    frame
}

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvDirsGuard<'a> {
    _lock: tokio::sync::MutexGuard<'a, ()>,
    old_home: Option<std::ffi::OsString>,
    old_xdg: Option<std::ffi::OsString>,
}

impl<'a> EnvDirsGuard<'a> {
    async fn isolate(home: &std::path::Path, xdg_config: &std::path::Path) -> Self {
        let lock = ENV_LOCK.lock().await;
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", xdg_config);
        Self {
            _lock: lock,
            old_home,
            old_xdg,
        }
    }
}

impl Drop for EnvDirsGuard<'_> {
    fn drop(&mut self) {
        match &self.old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match &self.old_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

#[tokio::test]
async fn test_web_ui_health_and_overview_auth() {
    let iso_dir = tempdir().unwrap();
    let _env_guard = EnvDirsGuard::isolate(iso_dir.path(), &iso_dir.path().join("xdg")).await;
    let h = setup_harness().await;
    let tokens = TokenRegistry::new()
        .with_token("read-tok", TokenScope::Read)
        .with_token("admin-tok", TokenScope::Admin);
    let (addr, _srv) = spawn_web_server(&h, tokens).await;

    let http = reqwest::Client::new();

    // GET / serves embedded HTML SPA
    let root_resp = http.get(format!("http://{addr}/")).send().await.unwrap();
    assert_eq!(root_resp.status(), 200);
    let ct = root_resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct.contains("text/html"));
    let html = root_resp.text().await.unwrap();
    assert!(html.contains("AgentControll"));
    assert!(html.contains("Session Lineage Graph"));
    assert!(html.contains("/api/rpc"));

    // GET /api/health returns metadata without sensitive data
    let health_resp = http
        .get(format!("http://{addr}/api/health"))
        .send()
        .await
        .unwrap();
    let health: Value = resp_json(health_resp).await;
    assert_eq!(health["auth_required"], json!(true));
    assert!(health["version"].as_str().is_some());
    assert!(health.get("sandbox_capabilities").is_some());
    assert!(health.get("sessions").is_none());
    assert!(health.get("accounts").is_none());

    // GET /api/overview requires TokenRegistry auth
    let unauth = http
        .get(format!("http://{addr}/api/overview"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let bad = http
        .get(format!("http://{addr}/api/overview"))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);

    // Create a session so overview contains it
    let sid = h
        .session_mgr
        .create("Check web overview".into(), "mock".into())
        .await
        .unwrap();

    let ok_resp = http
        .get(format!("http://{addr}/api/overview"))
        .bearer_auth("read-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), 200);
    let overview: Value = resp_json(ok_resp).await;
    let sessions = overview["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|s| s["id"] == json!(sid.0)));
    assert!(sessions[0].get("predecessor_id").is_some());
    assert!(sessions[0].get("successor_id").is_some());
    assert!(!overview["accounts"].as_array().unwrap().is_empty());
    assert!(overview["presets"].is_array());
    assert!(overview["pending_interactions"].is_array());
    assert!(overview["recent_events"].is_array());
}

#[tokio::test]
async fn test_web_diff_inspector_real_git_repo_and_path_safety() {
    let h = setup_harness().await;
    let tokens = TokenRegistry::new().with_token("read-tok", TokenScope::Read);
    let (addr, _srv) = spawn_web_server(&h, tokens).await;

    // Set up a real temporary git repository
    let repo_dir = tempdir().unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo_dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    std::fs::write(repo_dir.path().join("hello.txt"), "line1\n").unwrap();
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-m", "initial commit"]);

    // Make an unstaged modification and an untracked file
    std::fs::write(repo_dir.path().join("hello.txt"), "line1\nline2-modified\n").unwrap();
    std::fs::write(repo_dir.path().join("untracked.txt"), "new\n").unwrap();

    // Register project & create session bound to it
    let project = Project::new(
        "diff-proj".into(),
        repo_dir.path().display().to_string(),
        Some("mock".into()),
        vec![],
        WorkspacePolicy::Shared,
    );
    let pid = h.project_reg.0.lock().unwrap().register(project).unwrap();
    let sid = h
        .session_mgr
        .create_with_launch("Inspect diff".into(), "mock".into(), Some(pid), None, None)
        .await
        .unwrap();

    let http = reqwest::Client::new();

    // Unauthenticated rejected
    let unauth = http
        .get(format!("http://{addr}/api/diff?session_id={sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // Even if user passes ?workspace_path=/etc, server ignores it and uses session workspace
    let diff_resp = http
        .get(format!(
            "http://{addr}/api/diff?session_id={sid}&workspace_path=/etc"
        ))
        .bearer_auth("read-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(diff_resp.status(), 200);
    let diff_json: Value = resp_json(diff_resp).await;
    let expected_ws = std::fs::canonicalize(repo_dir.path())
        .unwrap()
        .display()
        .to_string();
    assert_eq!(diff_json["workspace_path"], json!(expected_ws));
    assert_eq!(diff_json["is_git_repo"], json!(true));
    assert!(diff_json["branch"].as_str().is_some());
    assert!(diff_json["status"].as_str().unwrap().contains("hello.txt"));
    assert!(diff_json["status"]
        .as_str()
        .unwrap()
        .contains("untracked.txt"));
    assert!(diff_json["diff"]
        .as_str()
        .unwrap()
        .contains("+line2-modified"));
    assert_eq!(diff_json["truncated"], json!(false));

    // Unknown session returns 404
    let missing = http
        .get(format!("http://{addr}/api/diff?session_id=nonexistent"))
        .bearer_auth("read-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn test_web_rpc_scopes_and_csrf_hardening() {
    let h = setup_harness().await;

    // 1. Token scope enforcement
    let tokens = TokenRegistry::new()
        .with_token("read-tok", TokenScope::Read)
        .with_token("write-tok", TokenScope::Write);
    let (addr_auth, _srv1) = spawn_web_server(&h, tokens).await;
    let http = reqwest::Client::new();

    // Read token can query daemon.status
    let status_resp = post_json_req(
        &http,
        format!("http://{addr_auth}/api/rpc"),
        &json!({ "v": 1, "id": "r1", "cmd": "daemon.status", "params": {} }),
    )
    .bearer_auth("read-tok")
    .send()
    .await
    .unwrap();
    assert_eq!(status_resp.status(), 200);
    let api_r: ApiResponse = resp_json(status_resp).await;
    assert!(api_r.ok);

    // Read token cannot mutate (session.create)
    let denied_resp = post_json_req(
        &http,
        format!("http://{addr_auth}/api/rpc"),
        &json!({
            "v": 1,
            "id": "r2",
            "cmd": "session.create",
            "params": { "task_description": "nope", "agent_type": "mock" }
        }),
    )
    .bearer_auth("read-tok")
    .send()
    .await
    .unwrap();
    assert_eq!(denied_resp.status(), 403);
    let api_denied: ApiResponse = resp_json(denied_resp).await;
    assert!(!api_denied.ok);
    assert_eq!(api_denied.error.unwrap().code, "PermissionDenied");

    // Write token succeeds
    let write_resp = post_json_req(
        &http,
        format!("http://{addr_auth}/api/rpc"),
        &json!({
            "v": 1,
            "id": "r3",
            "cmd": "session.create",
            "params": { "task_description": "via rpc", "agent_type": "mock" }
        }),
    )
    .bearer_auth("write-tok")
    .send()
    .await
    .unwrap();
    assert_eq!(write_resp.status(), 200);
    let api_ok: ApiResponse = resp_json(write_resp).await;
    assert!(api_ok.ok);

    // 2. Empty TokenRegistry CSRF hardening (Host, Origin, Content-Type)
    let (addr_open, _srv2) = spawn_web_server(&h, TokenRegistry::new()).await;

    // Reject non-loopback Host header
    let bad_host = send_raw_http(
        addr_open,
        b"GET /api/health HTTP/1.1\r\nHost: evil.attacker:4243\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        bad_host.starts_with("HTTP/1.1 403 "),
        "Expected 403 for evil Host, got: {bad_host}"
    );

    // Reject cross-origin POST /api/rpc
    let bad_origin = post_json_req(
        &http,
        format!("http://{addr_open}/api/rpc"),
        &json!({ "v": 1, "id": "o1", "cmd": "daemon.status", "params": {} }),
    )
    .header("Origin", "https://evil.com")
    .send()
    .await
    .unwrap();
    assert_eq!(bad_origin.status(), 403);

    // Reject text/plain Content-Type on POST /api/rpc (simple form CSRF)
    let bad_ct = http
        .post(format!("http://{addr_open}/api/rpc"))
        .header("Content-Type", "text/plain")
        .body(r#"{"v":1,"id":"c1","cmd":"session.create","params":{"task_description":"x","agent_type":"mock"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ct.status(), 415);

    // Reject cross-origin GET /ws
    let ws_bad_origin = send_raw_http(
        addr_open,
        format!(
            "GET /ws HTTP/1.1\r\nHost: {addr_open}\r\nOrigin: http://evil.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    assert!(
        ws_bad_origin.starts_with("HTTP/1.1 403 "),
        "Expected 403 for cross-origin /ws, got: {ws_bad_origin}"
    );

    // Same-origin loopback POST /api/rpc with application/json succeeds
    let good_same_origin = post_json_req(
        &http,
        format!("http://{addr_open}/api/rpc"),
        &json!({ "v": 1, "id": "o2", "cmd": "daemon.status", "params": {} }),
    )
    .header("Origin", format!("http://{addr_open}"))
    .send()
    .await
    .unwrap();
    assert_eq!(good_same_origin.status(), 200);
}

#[tokio::test]
async fn test_web_ws_streaming_and_pipelined_frames() {
    let h = setup_harness().await;
    let tokens = TokenRegistry::new().with_token("ws-secret", TokenScope::Admin);
    let (addr, _srv) = spawn_web_server(&h, tokens).await;

    // Invalid token on /ws is rejected with 401 before upgrade
    let ws_bad_tok = send_raw_http(
        addr,
        format!(
            "GET /ws?token=wrong HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    assert!(
        ws_bad_tok.starts_with("HTTP/1.1 401 "),
        "Expected 401 for bad WS token, got: {ws_bad_tok}"
    );

    // Send HTTP Upgrade AND a pipelined WebSocket frame in the SAME TCP write!
    let key = base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef");
    let mut raw_req = format!(
        "GET /ws?token=ws-secret HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .into_bytes();

    let sub_payload = serde_json::to_vec(&json!({
        "v": 1,
        "id": "pipe-sub",
        "cmd": "events.subscribe",
        "params": {}
    }))
    .unwrap();
    let rpc_payload = serde_json::to_vec(&json!({
        "v": 1,
        "id": "pipe-rpc",
        "cmd": "daemon.status",
        "params": {}
    }))
    .unwrap();
    raw_req.extend_from_slice(&build_masked_ws_text_frame(&sub_payload));
    raw_req.extend_from_slice(&build_masked_ws_text_frame(&rpc_payload));

    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(&raw_req).await.unwrap();
    tcp.flush().await.unwrap();

    // Read 101 Switching Protocols header
    let mut head_buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        tcp.read_exact(&mut b).await.unwrap();
        head_buf.push(b[0]);
        if head_buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head_str = String::from_utf8_lossy(&head_buf);
    assert!(head_str.starts_with("HTTP/1.1 101 Switching Protocols"));

    let mut ws = WebSocketStream::from_raw_socket(tcp, Role::Client, None).await;

    // Receive responses for BOTH pipelined frames (events.subscribe and daemon.status)
    let msg1 = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let resp1: ApiResponse = serde_json::from_str(&msg1.into_text().unwrap()).unwrap();
    assert_eq!(resp1.id, "pipe-sub");
    assert!(resp1.ok);

    let msg2 = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let resp2: ApiResponse = serde_json::from_str(&msg2.into_text().unwrap()).unwrap();
    assert_eq!(resp2.id, "pipe-rpc");
    assert!(resp2.ok);

    // Trigger a live event and ensure it arrives over /ws
    let _ = h.event_tx.send(AgentEvent::new(
        EventKind::SessionCreated,
        Some(Id::from("sess-live-ws")),
        json!({"task": "live-ws-test"}),
        "test",
    ));

    let ev_msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ev_val: Value = serde_json::from_str(&ev_msg.into_text().unwrap()).unwrap();
    assert_eq!(ev_val["event"]["session_id"], json!("sess-live-ws"));

    let _ = ws.send(Message::Close(None)).await;
}

#[tokio::test]
async fn test_web_diff_route_expands_tilde_working_dir() {
    let home_dir = tempdir().unwrap();
    let _env_guard = EnvDirsGuard::isolate(home_dir.path(), &home_dir.path().join("xdg")).await;
    let repo_dir = home_dir.path().join("my-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo_dir)
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    std::fs::write(repo_dir.join("file.txt"), "hello\n").unwrap();
    run_git(&["add", "file.txt"]);
    run_git(&["commit", "-m", "init"]);
    std::fs::write(repo_dir.join("file.txt"), "hello\nworld\n").unwrap();

    let h = setup_harness().await;
    let tokens = TokenRegistry::new().with_token("read-tok", TokenScope::Read);
    let (addr, _srv) = spawn_web_server(&h, tokens).await;

    let project = Project::new(
        "tilde-proj".into(),
        "~/my-repo".into(),
        Some("mock".into()),
        vec![],
        WorkspacePolicy::Shared,
    );
    let pid = h.project_reg.0.lock().unwrap().register(project).unwrap();
    let sid = h
        .session_mgr
        .create_with_launch("Tilde diff".into(), "mock".into(), Some(pid), None, None)
        .await
        .unwrap();

    let http = reqwest::Client::new();
    let resp = http
        .get(format!("http://{addr}/api/diff?session_id={sid}"))
        .bearer_auth("read-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp_json(resp).await;
    assert_eq!(body["is_git_repo"], json!(true));
    assert!(body["diff"].as_str().unwrap().contains("+world"));
}
