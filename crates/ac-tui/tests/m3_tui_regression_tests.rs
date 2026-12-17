//! Regression tests for Milestone M3 (`ac-tui` modal flows, routing, and rendering).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{backend::TestBackend, Terminal};
use std::{path::PathBuf, time::Duration};
use tokio::sync::{broadcast, Mutex};

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::mock::{MockAdapterFactory, ScriptedEvent},
    claude_auth::{resolve_credential, ResolvedClaudeCredential},
    event_store::EventStore,
    interaction_hub::{InteractionHub, InteractionHubHandle, InteractionStore},
    ipc::IpcServer,
    policy_engine::{PolicyEngine, PolicyStore},
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    session::manager::{SessionManager, SessionManagerHandle},
    types::{Account, ApiRequest, ApiResponse, Id},
};
use ac_tui::{
    app::{App, Modal, StatusType, Tab},
    client::ApiClient,
    event::{handle_key, refresh_data},
    ui,
};

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, val: &std::path::Path) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.prev {
            std::env::set_var(self.key, p);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn render_to_string(app: &App) -> String {
    let mut t = Terminal::new(TestBackend::new(120, 40)).unwrap();
    t.draw(|f| ui::draw(f, app)).unwrap();
    let buf = t.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

async fn setup_live_server() -> (PathBuf, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("test.sock");

    let store = EventStore::open_in_memory().unwrap();
    let (event_tx, _) = broadcast::channel(256);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);

    let pstore = PolicyStore::open(&tmp.path().join("policies.db")).unwrap();
    let policy_engine = PolicyEngine::new(pstore).unwrap();

    let istore = InteractionStore::open(&tmp.path().join("interactions.db")).unwrap();
    let hub = InteractionHub::new(istore, policy_engine).unwrap();
    let hub_handle = InteractionHubHandle::new(hub);

    let astore = AccountStore::open(&tmp.path().join("accounts.db")).unwrap();
    let acct_mgr = AccountManager::new(astore).unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let astore2 = AccountStore::open(&tmp.path().join("accounts.db")).unwrap();
    let acct_mgr2 = AccountManager::new(astore2).unwrap();

    let prstore = ProjectStore::open(&tmp.path().join("projects.db")).unwrap();
    let proj_reg = ProjectRegistry::new(prstore).unwrap();
    let proj_handle = ProjectRegistryHandle::new(proj_reg);

    let prstore2 = ProjectStore::open(&tmp.path().join("projects.db")).unwrap();
    let proj_reg2 = ProjectRegistry::new(prstore2).unwrap();

    let adapter_factory = Box::new(MockAdapterFactory::always(vec![ScriptedEvent::immediate(
        ac_core::types::AdapterEvent::Ready,
    )]));

    let session_mgr = SessionManager::new(store, cmd_rx, event_tx.clone(), 2, adapter_factory)
        .with_account_manager(acct_mgr2)
        .with_project_registry(proj_reg2)
        .with_interaction_hub(hub_handle.clone());

    let mgr_handle = SessionManagerHandle::new(cmd_tx);
    tokio::spawn(async move {
        session_mgr.run().await;
    });

    let server = IpcServer::bind(&sock, mgr_handle, event_tx)
        .unwrap()
        .with_account_manager(acct_handle)
        .with_project_registry(proj_handle)
        .with_interaction_hub(hub_handle);

    tokio::spawn(async move {
        let _ = server.run().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    (sock, tmp)
}

async fn spawn_capture_ipc() -> (
    tempfile::TempDir,
    PathBuf,
    tokio::sync::mpsc::UnboundedReceiver<ApiRequest>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("capture.sock");
    let mut listener = ac_core::platform::ipc::IpcListener::bind(&endpoint).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = ac_core::platform::ipc::split_stream(stream);
                let mut lines = BufReader::new(read_half).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(req) = serde_json::from_str::<ApiRequest>(&line) {
                        let resp = ApiResponse::err(&req.id, "Captured", "captured");
                        let _ = tx.send(req);
                        let mut out = serde_json::to_vec(&resp).unwrap();
                        out.push(b'\n');
                        let _ = write_half.write_all(&out).await;
                    }
                }
            });
        }
    });
    (dir, endpoint, rx)
}

#[tokio::test]
async fn claude_add_account_api_key_registers_and_prepares_profile() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());

    let (sock, _srv_tmp) = setup_live_server().await;
    let client = ApiClient::new(sock);
    let mut app = App::new();

    app.active_modal = Some(Modal::AddAccount {
        label: "Claude API Work".into(),
        provider: "claude".into(),
        auth_method: 1,
        token: "sk-ant-test-key-123".into(),
        active_field: 3,
    });

    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();

    assert!(
        app.active_modal.is_none(),
        "modal should close after successful registration, status={:?}",
        app.status_message
    );
    let (_, status_type, _) = app.status_message.as_ref().expect("status set");
    assert_eq!(*status_type, StatusType::Success);

    let accounts = client.list_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    let acct = &accounts[0];
    assert_eq!(acct.label, "Claude API Work");
    assert_eq!(acct.provider, "claude");
    assert!(acct.credential_ref.starts_with("ref:claude:"));

    let resolved = resolve_credential(Some(&acct.credential_ref), &acct.label).unwrap();
    assert_eq!(
        resolved,
        ResolvedClaudeCredential::ApiKey("sk-ant-test-key-123".into())
    );

    let prof_dir = ac_core::claude_auth::profile_dir(&acct.id).unwrap();
    assert!(
        prof_dir.join(".claude").is_dir(),
        "prepare_claude_profile should pre-create .claude dir"
    );
}

#[tokio::test]
async fn claude_add_account_oauth_profile_registers_and_prepares_profile() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());

    let (sock, _srv_tmp) = setup_live_server().await;
    let client = ApiClient::new(sock);
    let mut app = App::new();

    app.active_modal = Some(Modal::AddAccount {
        label: "Claude OAuth Personal".into(),
        provider: "claude".into(),
        auth_method: 0,
        token: String::new(),
        active_field: 2,
    });

    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();

    assert!(
        app.active_modal.is_none(),
        "modal should close after OAuth profile registration, status={:?}",
        app.status_message
    );
    let (_, status_type, _) = app.status_message.as_ref().expect("status set");
    assert_eq!(*status_type, StatusType::Success);

    let accounts = client.list_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    let acct = &accounts[0];
    assert_eq!(acct.label, "Claude OAuth Personal");
    assert_eq!(acct.provider, "claude");
    assert!(acct.credential_ref.starts_with("ref:claude:"));

    let resolved = resolve_credential(Some(&acct.credential_ref), &acct.label).unwrap();
    assert_eq!(resolved, ResolvedClaudeCredential::OAuthProfile);

    let prof_dir = ac_core::claude_auth::profile_dir(&acct.id).unwrap();
    assert!(prof_dir.join(".claude").is_dir());
}

#[tokio::test]
async fn claude_add_account_rejects_empty_api_key_and_preserves_modal() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());

    let client = ApiClient::new(cfg_tmp.path().join("missing.sock"));
    let mut app = App::new();

    app.active_modal = Some(Modal::AddAccount {
        label: "Empty Key Claude".into(),
        provider: "claude".into(),
        auth_method: 1,
        token: "   ".into(),
        active_field: 3,
    });

    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();

    assert!(matches!(
        &app.active_modal,
        Some(Modal::AddAccount { label, provider, auth_method: 1, .. })
            if label == "Empty Key Claude" && provider == "claude"
    ));
    let (msg, kind, _) = app.status_message.as_ref().expect("error status");
    assert_eq!(*kind, StatusType::Error);
    assert!(msg.contains("empty"), "{msg}");
    assert!(!cfg_tmp.path().join("agentcontrol/credentials").exists());
}

#[tokio::test]
async fn add_account_preserves_modal_and_rolls_back_credential_on_register_error_and_unhandled_key()
{
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());

    let client = ApiClient::new(cfg_tmp.path().join("unreachable.sock"));
    let mut app = App::new();

    app.active_modal = Some(Modal::AddAccount {
        label: "My Claude".into(),
        provider: "claude".into(),
        auth_method: 1,
        token: "sk-ant-rollback-test".into(),
        active_field: 3,
    });

    // 1. Unhandled key must preserve modal and all user input.
    handle_key(&mut app, &client, press(KeyCode::Home))
        .await
        .unwrap();
    assert!(matches!(
        &app.active_modal,
        Some(Modal::AddAccount { label, provider, auth_method: 1, token, active_field: 3 })
            if label == "My Claude" && provider == "claude" && token == "sk-ant-rollback-test"
    ));

    // 2. Register error must roll back saved credential and preserve modal.
    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();
    assert!(matches!(
        &app.active_modal,
        Some(Modal::AddAccount { label, provider, auth_method: 1, token, active_field: 3 })
            if label == "My Claude" && provider == "claude" && token == "sk-ant-rollback-test"
    ));
    let (msg, kind, _) = app.status_message.as_ref().expect("error status");
    assert_eq!(*kind, StatusType::Error);
    assert!(msg.contains("Failed to register account"), "{msg}");

    let creds_dir = ac_core::claude_auth::credentials_dir();
    if creds_dir.exists() {
        let count = std::fs::read_dir(&creds_dir).unwrap().count();
        assert_eq!(count, 0, "credential should be rolled back on failure");
    }
}

#[tokio::test]
async fn pty_add_account_auth_method_2_host_managed_and_method_0_rejected() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());

    let (sock, _srv_tmp) = setup_live_server().await;
    let client = ApiClient::new(sock);
    let mut app = App::new();

    // auth_method == 0 rejected cleanly for pty while keeping modal
    app.active_modal = Some(Modal::AddAccount {
        label: "Shell PTY".into(),
        provider: "pty".into(),
        auth_method: 0,
        token: String::new(),
        active_field: 2,
    });
    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();
    assert!(matches!(&app.active_modal, Some(Modal::AddAccount { .. })));
    assert_eq!(app.status_message.as_ref().unwrap().1, StatusType::Error);

    // auth_method == 2 succeeds as host-managed pty (ref:none)
    app.active_modal = Some(Modal::AddAccount {
        label: "Shell PTY".into(),
        provider: "pty".into(),
        auth_method: 2,
        token: String::new(),
        active_field: 2,
    });
    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();
    assert!(app.active_modal.is_none());
    assert_eq!(app.status_message.as_ref().unwrap().1, StatusType::Success);

    let accounts = client.list_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider, "pty");
    assert_eq!(accounts[0].credential_ref, "ref:none");
}

#[tokio::test]
async fn modal_new_session_routes_pty_and_generic_pty_to_pty_agent() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());
    let (_dir, endpoint, mut rx) = spawn_capture_ipc().await;
    let client = ApiClient::new(endpoint);

    for prov in ["pty", "generic-pty"] {
        let mut app = App::new();
        app.accounts.push(Account::new(
            format!("Acct {prov}"),
            prov.into(),
            vec![prov.into()],
            "ref:none".into(),
            2,
            vec![],
        ));
        app.active_modal = Some(Modal::NewSession {
            account_index: 0,
            session_name: "shell-task".into(),
            active_field: 1,
        });

        handle_key(&mut app, &client, press(KeyCode::Enter))
            .await
            .unwrap();

        let req = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("IPC request timeout")
            .expect("captured request");
        assert_eq!(req.cmd, "session.create");
        assert_eq!(
            req.params["agent_type"].as_str(),
            Some("pty"),
            "provider {prov} must route to pty"
        );
    }
}

#[tokio::test]
async fn tab_agents_enter_opens_start_session_for_selected_agent() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());
    let client = ApiClient::new(PathBuf::from("/tmp/nonexistent-ac-test.sock"));

    for (idx, expected_agent) in [(0usize, "agy"), (1usize, "claude"), (2usize, "pty")] {
        let mut app = App::new();
        app.accounts.push(Account::new(
            "My Claude".into(),
            "claude".into(),
            vec!["claude".into()],
            "ref:none".into(),
            2,
            vec![],
        ));
        app.set_tab(Tab::Agents);
        app.selected_agent = idx;

        handle_key(&mut app, &client, press(KeyCode::Enter))
            .await
            .unwrap();

        let Some(Modal::StartSession(form)) = app.active_modal else {
            panic!("expected StartSession modal for agent idx {idx}");
        };
        assert_eq!(form.preset_agent_type, expected_agent);
        if expected_agent == "claude" {
            assert_eq!(form.account_index, 0);
        }
    }
}

#[tokio::test]
async fn command_palette_copy_session_id_invokes_copy_and_sets_status() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());
    let client = ApiClient::new(PathBuf::from("/tmp/nonexistent-ac-test.sock"));
    let mut app = App::new();
    let sid = Id::from("sess-copy-check-99");
    app.active_modal = Some(Modal::CommandPalette {
        session_id: sid.clone(),
        selected_index: 7,
    });

    handle_key(&mut app, &client, press(KeyCode::Enter))
        .await
        .unwrap();

    assert!(app.active_modal.is_none());
    let (msg, kind, _) = app.status_message.as_ref().expect("status message");
    assert!(msg.contains("sess-copy-check-99"), "{msg}");
    assert!(matches!(kind, StatusType::Success | StatusType::Info));
}

#[test]
fn help_and_add_account_modals_render_updated_hints() {
    let _lock = ENV_LOCK.blocking_lock();
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());
    let mut app = App::new();
    app.active_modal = Some(Modal::Help);
    let help_screen = render_to_string(&app);
    assert!(
        help_screen.contains("Shift+P"),
        "Help modal must document Shift+P"
    );

    app.active_modal = Some(Modal::AddAccount {
        label: "Claude".into(),
        provider: "claude".into(),
        auth_method: 0,
        token: String::new(),
        active_field: 1,
    });
    let claude_oauth_screen = render_to_string(&app);
    assert!(
        !claude_oauth_screen.contains("Tab/Space"),
        "Must not falsely advertise Tab for switching provider"
    );
    assert!(claude_oauth_screen.contains("Space or a/c/p"));
    assert!(claude_oauth_screen.contains("CLAUDE_CONFIG_DIR"));

    app.active_modal = Some(Modal::AddAccount {
        label: "PTY".into(),
        provider: "pty".into(),
        auth_method: 2,
        token: String::new(),
        active_field: 2,
    });
    let pty_screen = render_to_string(&app);
    assert!(pty_screen.contains("Host-managed"));
    assert!(pty_screen.contains("ref:none"));
}

#[tokio::test]
async fn refresh_data_is_usable_against_live_server() {
    let _lock = ENV_LOCK.lock().await;
    let cfg_tmp = tempfile::tempdir().unwrap();
    let _xdg = EnvGuard::set("XDG_CONFIG_HOME", cfg_tmp.path());
    let (sock, _srv_tmp) = setup_live_server().await;
    let client = ApiClient::new(sock);
    let mut app = App::new();
    refresh_data(&mut app, &client).await;
    assert!(app.daemon_connected);
}
