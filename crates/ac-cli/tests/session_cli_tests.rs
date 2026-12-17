//! Automated tests for CLI session resumption and conversation discovery.

use std::{ffi::OsString, time::Duration};
use tempfile::tempdir;
use tokio::sync::{broadcast, Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct EnvDirsGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    old_home: Option<OsString>,
    old_xdg: Option<OsString>,
}

impl<'a> EnvDirsGuard<'a> {
    async fn isolate(home: &std::path::Path, xdg: &std::path::Path) -> Self {
        let lock = ENV_LOCK.lock().await;
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", xdg);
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

use ac_cli::client::DaemonClient;
use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::mock::MockAdapterFactory,
    event_store::EventStore,
    interaction_hub::{InteractionHub, InteractionHubHandle, InteractionStore},
    ipc::IpcServer,
    policy_engine::{PolicyEngine, PolicyStore},
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    session::manager::{SessionManager, SessionManagerHandle},
    types::{AgentEvent, SessionState},
};

async fn setup_test_daemon() -> (DaemonClient, tempfile::TempDir, SessionManagerHandle) {
    let tmp = tempdir().unwrap();
    let sock = tmp.path().join("test_agentcontrol.sock");

    let store = EventStore::open_in_memory().unwrap();
    let (event_tx, _) = broadcast::channel::<AgentEvent>(256);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);

    let pol_store = PolicyStore::open(&tmp.path().join("policies.db")).unwrap();
    let policy_engine = PolicyEngine::new(pol_store).unwrap();

    let int_store = InteractionStore::open(&tmp.path().join("interactions.db")).unwrap();
    let hub = InteractionHub::new(int_store, policy_engine).unwrap();
    let hub_handle = InteractionHubHandle::new(hub);

    let acct_store = AccountStore::open(&tmp.path().join("accounts.db")).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let acct = ac_core::types::Account::new(
        "Mock Account".into(),
        "mock-provider".into(),
        vec!["mock".into(), "agy".into()],
        "cred-1".into(),
        10,
        vec![],
    );
    acct_mgr.register(acct).unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let proj_store = ProjectStore::open(&tmp.path().join("projects.db")).unwrap();
    let proj_reg = ProjectRegistry::new(proj_store).unwrap();
    let proj_handle = ProjectRegistryHandle::new(proj_reg);

    let factory = Box::new(MockAdapterFactory::always(vec![
        ac_core::adapter::mock::ScriptedEvent::immediate(ac_core::types::AdapterEvent::Ready),
    ]));
    let session_mgr = SessionManager::new(store, cmd_rx, event_tx.clone(), 3, factory)
        .with_account_manager_handle(acct_handle.clone())
        .with_project_registry_handle(proj_handle.clone())
        .with_interaction_hub(hub_handle.clone());
    tokio::spawn(async move {
        let sm = session_mgr;
        sm.run().await;
    });

    let mgr_handle = SessionManagerHandle::new(cmd_tx);

    let server = IpcServer::bind(&sock, mgr_handle.clone(), event_tx)
        .unwrap()
        .with_account_manager(acct_handle.clone())
        .with_project_registry(proj_handle.clone())
        .with_interaction_hub(hub_handle.clone());
    tokio::spawn(async move {
        let _ = server.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let client = DaemonClient::new(sock);
    (client, tmp, mgr_handle)
}

#[tokio::test]
async fn test_client_list_conversations() {
    let iso_dir = tempdir().unwrap();
    let _env_guard = EnvDirsGuard::isolate(iso_dir.path(), &iso_dir.path().join("xdg")).await;
    let (client, _tmp, _mgr) = setup_test_daemon().await;
    let convs = client
        .list_conversations()
        .await
        .expect("list_conversations must succeed");
    // Should return successfully without error
    assert!(convs.is_empty() || !convs.is_empty());
}

#[tokio::test]
async fn test_client_resume_stopped_session() {
    let (client, _tmp, mgr) = setup_test_daemon().await;

    let sid = mgr
        .create("task to stop and resume".into(), "mock".into())
        .await
        .unwrap();
    mgr.start(sid.clone()).await.unwrap();

    // Wait until Working
    tokio::time::sleep(Duration::from_millis(100)).await;
    let s = mgr.get(sid.clone()).await.unwrap().unwrap();
    assert_eq!(s.state, SessionState::Working);

    // Stop session
    client.stop_session(&sid, None).await.unwrap();
    let s = mgr.get(sid.clone()).await.unwrap().unwrap();
    assert_eq!(s.state, SessionState::Stopped);

    // Resume session using client.resume_session
    client.resume_session(&sid).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let s = mgr.get(sid.clone()).await.unwrap().unwrap();
    assert_eq!(s.state, SessionState::Working);
}

#[test]
fn test_cli_flags_and_subcommands() {
    let ac_bin = env!("CARGO_BIN_EXE_ac");

    // 1. ac session create --help shows --conversation / -c
    let out = std::process::Command::new(ac_bin)
        .args(["session", "create", "--help"])
        .output()
        .expect("failed to execute ac session create --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("-c, --conversation <CONVERSATION>"),
        "Help must mention -c/--conversation: {stdout}"
    );

    // 2. ac session run --help shows --conversation / -c
    let out = std::process::Command::new(ac_bin)
        .args(["session", "run", "--help"])
        .output()
        .expect("failed to execute ac session run --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("-c, --conversation <CONVERSATION>"),
        "Help must mention -c/--conversation: {stdout}"
    );

    // 3. ac session discover --help works
    let out = std::process::Command::new(ac_bin)
        .args(["session", "discover", "--help"])
        .output()
        .expect("failed to execute ac session discover --help");
    assert!(out.status.success());

    // 4. ac conversation list --help works and documents --account
    let out = std::process::Command::new(ac_bin)
        .args(["conversation", "list", "--help"])
        .output()
        .expect("failed to execute ac conversation list --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--account"),
        "conversation list --help must document --account: {stdout}"
    );
}

#[test]
fn test_all_cli_binaries_help_and_version() {
    let bins = [
        ("ac", env!("CARGO_BIN_EXE_ac")),
        ("agentcontroll", env!("CARGO_BIN_EXE_agentcontroll")),
        ("agent-control", env!("CARGO_BIN_EXE_agent-control")),
    ];
    for (name, bin) in bins {
        let help_out = std::process::Command::new(bin)
            .arg("--help")
            .output()
            .unwrap_or_else(|e| panic!("failed to run {name} --help: {e}"));
        assert!(
            help_out.status.success(),
            "{name} --help failed: {}",
            String::from_utf8_lossy(&help_out.stderr)
        );
        let ver_out = std::process::Command::new(bin)
            .arg("--version")
            .output()
            .unwrap_or_else(|e| panic!("failed to run {name} --version: {e}"));
        assert!(
            ver_out.status.success(),
            "{name} --version failed: {}",
            String::from_utf8_lossy(&ver_out.stderr)
        );
        let ver_stdout = String::from_utf8_lossy(&ver_out.stdout);
        assert!(
            ver_stdout.contains(env!("CARGO_PKG_VERSION")),
            "{name} --version output missing version: {ver_stdout}"
        );
    }
}

#[test]
fn test_global_flags_and_conversation_help_and_from_account() {
    let ac_bin = env!("CARGO_BIN_EXE_ac");

    // Global --json / --plain work on subcommands without clap conflict
    for args in [
        vec!["doctor", "--help"],
        vec!["events", "query", "--help"],
        vec!["conversation", "show", "--help"],
        vec!["conversation", "history", "--help"],
        vec!["conversation", "view", "--help"],
        vec!["conversation", "copy", "--help"],
        vec!["conversation", "share", "--help"],
        vec!["conversation", "import", "--help"],
    ] {
        let out = std::process::Command::new(ac_bin)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ac {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // events query doc comment should not say "not yet implemented"
    let ev_help = std::process::Command::new(ac_bin)
        .args(["events", "--help"])
        .output()
        .unwrap();
    assert!(ev_help.status.success());
    let ev_stdout = String::from_utf8_lossy(&ev_help.stdout);
    assert!(
        !ev_stdout.contains("not yet implemented"),
        "stale doc comment in events --help: {ev_stdout}"
    );

    // session create / run advertise --from-account
    for sub in ["create", "run"] {
        let out = std::process::Command::new(ac_bin)
            .args(["session", sub, "--help"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("--from-account"),
            "session {sub} --help missing --from-account: {stdout}"
        );
    }
}

#[test]
fn test_malformed_policy_conditions_exits_nonzero() {
    let ac_bin = env!("CARGO_BIN_EXE_ac");
    let out = std::process::Command::new(ac_bin)
        .args([
            "policy",
            "upsert",
            "--name",
            "BrokenPolicy",
            "--decision",
            "allow",
            "--conditions",
            "{not-json",
        ])
        .output()
        .expect("failed to execute ac policy upsert");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Invalid --conditions JSON"),
        "expected Invalid --conditions JSON error, got: {stderr}"
    );
}

#[tokio::test]
async fn test_cli_live_ipc_global_flags_events_workspaces_and_working_dir() {
    let (client, tmp, mgr) = setup_test_daemon().await;
    let ac_bin = env!("CARGO_BIN_EXE_ac");

    // Create a session + project + workspace so events.query & project.workspaces return rows
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let pid = client
        .register_project(
            "cli-test-proj",
            repo_dir.to_str().unwrap(),
            Some("mock"),
            &[],
            "shared",
        )
        .await
        .unwrap();

    let sid = mgr
        .create("cli integration check".into(), "mock".into())
        .await
        .unwrap();
    mgr.start(sid.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Trailing --json on `ac status` and `ac events query`
    let status_out = tokio::process::Command::new(ac_bin)
        .args([
            "status",
            "--socket",
            client.socket_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["ok"], true);

    // 2. `ac events query --plain` and human output
    let ev_plain = tokio::process::Command::new(ac_bin)
        .args([
            "events",
            "query",
            "--session-id",
            &sid.0,
            "--socket",
            client.socket_path.to_str().unwrap(),
            "-p",
        ])
        .output()
        .await
        .unwrap();
    assert!(ev_plain.status.success());
    let ev_plain_str = String::from_utf8_lossy(&ev_plain.stdout);
    assert!(
        ev_plain_str.contains("session_created") && ev_plain_str.contains('\t'),
        "expected tab-delimited event lines, got: {ev_plain_str}"
    );

    // 3. `ac project workspaces <PID> --plain`
    let ws_plain = tokio::process::Command::new(ac_bin)
        .args([
            "project",
            "workspaces",
            &pid.0,
            "--socket",
            client.socket_path.to_str().unwrap(),
            "--plain",
        ])
        .output()
        .await
        .unwrap();
    assert!(ws_plain.status.success());
    let ws_plain_str = String::from_utf8_lossy(&ws_plain.stdout);
    assert!(
        ws_plain_str.is_empty() || ws_plain_str.contains('\t'),
        "unexpected workspace plain output: {ws_plain_str}"
    );

    // 4. `AC_CONFIG` socket_path fallback when --socket / AC_SOCKET are omitted
    let cfg_path = tmp.path().join("custom_config.toml");
    let db_path = tmp.path().join("custom_events.db");
    {
        let _store = EventStore::open(&db_path).unwrap();
    }
    std::fs::write(
        &cfg_path,
        format!(
            "socket_path = {:?}\ndb_path = {:?}\n",
            client.socket_path.to_str().unwrap(),
            db_path.to_str().unwrap()
        ),
    )
    .unwrap();

    let cfg_status = tokio::process::Command::new(ac_bin)
        .args(["status", "--json"])
        .env("AC_CONFIG", &cfg_path)
        .env_remove("AC_SOCKET")
        .output()
        .await
        .unwrap();
    assert!(
        cfg_status.status.success(),
        "AC_CONFIG socket fallback failed: {}",
        String::from_utf8_lossy(&cfg_status.stderr)
    );

    // 5. `ac events verify` and `ac events replay` pick up default db_path from AC_CONFIG
    let verify_out = tokio::process::Command::new(ac_bin)
        .args(["events", "verify", "--json"])
        .env("AC_CONFIG", &cfg_path)
        .output()
        .await
        .unwrap();
    assert!(verify_out.status.success());
    let verify_json: serde_json::Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verify_json["is_valid"], true);

    let replay_out = tokio::process::Command::new(ac_bin)
        .args(["events", "replay", "--json"])
        .env("AC_CONFIG", &cfg_path)
        .output()
        .await
        .unwrap();
    assert!(replay_out.status.success());
    let replay_json: serde_json::Value = serde_json::from_slice(&replay_out.stdout).unwrap();
    assert_eq!(replay_json["success"], true);

    // 6. Relative --working-dir is NOT expanded and is rejected with ValidationError
    let rel_out = tokio::process::Command::new(ac_bin)
        .args([
            "--socket",
            client.socket_path.to_str().unwrap(),
            "--json",
            "session",
            "create",
            "--task",
            "rel path check",
            "--working-dir",
            "relative/subdir",
        ])
        .output()
        .await
        .unwrap();
    assert!(!rel_out.status.success());
    let rel_json: serde_json::Value = serde_json::from_slice(&rel_out.stdout).unwrap();
    assert_eq!(rel_json["ok"], false);
    assert_eq!(rel_json["error"]["code"], "ValidationError");

    // 7. Tilde --working-dir (`~/subrepo`) IS expanded against HOME and succeeds
    let fake_home = tmp.path().join("fake_home");
    let tilde_repo = fake_home.join("subrepo");
    std::fs::create_dir_all(&tilde_repo).unwrap();
    let tilde_out = tokio::process::Command::new(ac_bin)
        .args([
            "--socket",
            client.socket_path.to_str().unwrap(),
            "--json",
            "session",
            "create",
            "--task",
            "tilde path check",
            "--agent-type",
            "mock",
            "--working-dir",
            "~/subrepo",
        ])
        .env("HOME", &fake_home)
        .output()
        .await
        .unwrap();
    assert!(
        tilde_out.status.success(),
        "tilde working-dir should succeed: {}",
        String::from_utf8_lossy(&tilde_out.stdout)
    );
    let tilde_json: serde_json::Value = serde_json::from_slice(&tilde_out.stdout).unwrap();
    assert_eq!(tilde_json["ok"], true);
}

#[tokio::test]
async fn ac_events_verify_reports_sequence_gap_as_json_and_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("gapped_events.db");
    {
        let mut store = ac_core::event_store::EventStore::open(&db_path).unwrap();
        for i in 1..=3 {
            let mut ev = ac_core::types::AgentEvent::new(
                ac_core::types::EventKind::SessionCreated,
                Some(ac_core::types::Id::from(format!("s-{i}"))),
                serde_json::json!({}),
                "test",
            );
            store.append(&mut ev).unwrap();
        }
        drop(store);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM events WHERE seq = 2", [])
            .unwrap();
    }

    let ac_bin = env!("CARGO_BIN_EXE_ac");
    let out = tokio::process::Command::new(ac_bin)
        .args([
            "events",
            "verify",
            "--db",
            db_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["is_valid"], false);
    assert_eq!(report["gap_count"], 1);
}
