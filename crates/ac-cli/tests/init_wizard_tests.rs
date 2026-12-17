//! Integration tests for Milestone 4: Guided `ac init` onboarding wizard.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use tempfile::{tempdir, TempDir};
use tokio::sync::{broadcast, mpsc};

use ac_cli::init::{run_init_wizard, InitArgs};
use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::CompositeAdapterFactory,
    config::Config,
    event_store::EventStore,
    interaction_hub::{InteractionHub, InteractionHubHandle, InteractionStore},
    ipc::IpcServer,
    policy_engine::{PolicyEngine, PolicyStore},
    presets::PresetStore,
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    sandbox::SandboxBackend,
    session::manager::{SessionManager, SessionManagerHandle},
    settings::UserSettings,
    types::AgentEvent,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct IsolatedEnv {
    _guard: MutexGuard<'static, ()>,
    _tmp: TempDir,
    socket_path: PathBuf,
    config_path: PathBuf,
    settings_path: PathBuf,
    presets_path: PathBuf,
    prev: Vec<(&'static str, Option<String>)>,
}

impl IsolatedEnv {
    fn new(empty_path: bool) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let xdg_cfg = tmp.path().join("xdg_config");
        let xdg_data = tmp.path().join("xdg_data");
        let xdg_cache = tmp.path().join("xdg_cache");
        let xdg_rt = tmp.path().join("xdg_runtime");
        for d in [&home, &xdg_cfg, &xdg_data, &xdg_cache, &xdg_rt] {
            std::fs::create_dir_all(d).unwrap();
        }
        let socket_path = xdg_rt.join("agentcontrol.sock");
        let config_path = xdg_cfg.join("agentcontrol").join("config.toml");
        let settings_path = xdg_cfg.join("agentcontrol").join("settings.json");
        let presets_path = xdg_cfg.join("agentcontrol").join("presets.json");

        let vars = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "AC_CONFIG",
            "AC_SOCKET",
            "PATH",
        ];
        let prev = vars.iter().map(|&k| (k, std::env::var(k).ok())).collect();

        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", &xdg_cfg);
        std::env::set_var("XDG_DATA_HOME", &xdg_data);
        std::env::set_var("XDG_CACHE_HOME", &xdg_cache);
        std::env::set_var("XDG_RUNTIME_DIR", &xdg_rt);
        std::env::set_var("AC_CONFIG", &config_path);
        std::env::set_var("AC_SOCKET", &socket_path);
        if empty_path {
            std::env::set_var("PATH", "");
        }

        Self {
            _guard: guard,
            _tmp: tmp,
            socket_path,
            config_path,
            settings_path,
            presets_path,
            prev,
        }
    }

    fn path(&self) -> &Path {
        self._tmp.path()
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        for (k, v) in self.prev.drain(..) {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

async fn start_test_daemon(
    base_dir: &Path,
    socket_path: &Path,
) -> (ProjectRegistryHandle, tokio::task::JoinHandle<()>) {
    let store = EventStore::open(&base_dir.join("events.db")).unwrap();
    let (event_tx, _) = broadcast::channel::<AgentEvent>(128);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);

    let acct_mgr = AccountManagerHandle::new(
        AccountManager::new(AccountStore::open(&base_dir.join("accounts.db")).unwrap()).unwrap(),
    );
    let proj_reg = ProjectRegistryHandle::new(
        ProjectRegistry::new(ProjectStore::open(&base_dir.join("projects.db")).unwrap()).unwrap(),
    );
    let policy_engine =
        PolicyEngine::new(PolicyStore::open(&base_dir.join("policies.db")).unwrap()).unwrap();
    let hub = InteractionHubHandle::new(
        InteractionHub::new(
            InteractionStore::open(&base_dir.join("interactions.db")).unwrap(),
            policy_engine,
        )
        .unwrap(),
    );

    let mut manager = SessionManager::new(
        store,
        cmd_rx,
        event_tx.clone(),
        3,
        Box::new(CompositeAdapterFactory::new()),
    )
    .with_account_manager_handle(acct_mgr.clone())
    .with_project_registry_handle(proj_reg.clone())
    .with_interaction_hub(hub.clone());
    manager.recover_from_store().unwrap();
    let mgr_handle = SessionManagerHandle::new(cmd_tx);
    tokio::spawn(async move { manager.run().await });

    let ipc = IpcServer::bind(socket_path, mgr_handle, event_tx)
        .unwrap()
        .with_account_manager(acct_mgr)
        .with_project_registry(proj_reg.clone())
        .with_interaction_hub(hub);
    let ipc_handle = tokio::spawn(async move { ipc.run().await });

    (proj_reg, ipc_handle)
}

#[tokio::test]
async fn test_init_non_interactive_writes_files_and_registers_project() {
    let env = IsolatedEnv::new(false);
    let (proj_reg, ipc_handle) = start_test_daemon(env.path(), &env.socket_path).await;

    let workspace = env.path().join("my-sample-repo");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();

    let summary = run_init_wizard(
        InitArgs {
            non_interactive: true,
            yes: false,
            skip_auth: true,
            workspace: Some(workspace.clone()),
            agent: Some("claude".into()),
            sandbox: Some("off".into()),
            desktop_notifications: Some(false),
        },
        env.socket_path.clone(),
    )
    .await
    .unwrap();

    assert!(summary.config_written);
    assert!(summary.settings_written);
    assert!(summary.presets_written);
    assert_eq!(summary.default_agent, "claude");
    assert!(!summary.sandbox_enabled);
    assert_eq!(summary.sandbox_backend, SandboxBackend::Off);
    assert!(!summary.desktop_notifications);
    assert!(summary.registered_project_id.is_some());
    assert!(summary.daemon_reachable);

    // Verify config.toml
    assert!(env.config_path.is_file());
    let cfg = Config::load(&env.config_path).unwrap();
    assert!(!cfg.sandbox.enabled);
    assert_eq!(cfg.sandbox.backend, SandboxBackend::Off);
    assert!(!cfg.notifications.desktop_enabled);
    assert!(cfg.web_enabled);
    assert_eq!(cfg.web_bind_addr, "127.0.0.1:4243");

    // Verify settings.json
    assert!(env.settings_path.is_file());
    let settings = UserSettings::load();
    assert_eq!(settings.default_agent, "Claude Code");
    let canonical_ws = std::fs::canonicalize(&workspace)
        .unwrap()
        .display()
        .to_string();
    assert_eq!(
        settings.default_working_dir.as_deref(),
        Some(canonical_ws.as_str())
    );

    // Verify presets.json has starters
    assert!(env.presets_path.is_file());
    let presets = PresetStore::open(&env.presets_path).unwrap();
    assert!(presets.get("safe-review").is_some());
    assert!(presets.get("claude-sandboxed").is_some());
    assert!(presets.get("agy-accept-edits").is_some());

    // Verify project registered in daemon
    let projects = proj_reg
        .0
        .lock()
        .unwrap()
        .list()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "my-sample-repo");
    assert_eq!(projects[0].repo_path, canonical_ws);
    assert_eq!(projects[0].default_agent_type.as_deref(), Some("claude"));

    // Re-run without --yes: existing files must NOT be clobbered, project must NOT duplicate
    let mut custom_cfg = Config::load(&env.config_path).unwrap();
    custom_cfg.log_level = "trace".into();
    custom_cfg.save(&env.config_path).unwrap();

    let rerun = run_init_wizard(
        InitArgs {
            non_interactive: true,
            yes: false,
            skip_auth: true,
            workspace: Some(workspace.clone()),
            agent: Some("agy".into()),
            sandbox: Some("auto".into()),
            desktop_notifications: Some(true),
        },
        env.socket_path.clone(),
    )
    .await
    .unwrap();
    assert!(!rerun.config_written);
    assert!(!rerun.settings_written);
    assert!(!rerun.presets_written);
    assert_eq!(Config::load(&env.config_path).unwrap().log_level, "trace");
    assert_eq!(proj_reg.0.lock().unwrap().list().len(), 1);

    // Re-run WITH --yes: files ARE overwritten with new settings
    let overwrite = run_init_wizard(
        InitArgs {
            non_interactive: true,
            yes: true,
            skip_auth: true,
            workspace: Some(workspace),
            agent: Some("agy".into()),
            sandbox: Some("bubblewrap".into()),
            desktop_notifications: Some(true),
        },
        env.socket_path.clone(),
    )
    .await
    .unwrap();
    assert!(overwrite.config_written);
    assert!(overwrite.settings_written);
    assert!(overwrite.presets_written);
    let updated_cfg = Config::load(&env.config_path).unwrap();
    assert!(updated_cfg.sandbox.enabled);
    assert_eq!(updated_cfg.sandbox.backend, SandboxBackend::Bubblewrap);
    assert!(updated_cfg.notifications.desktop_enabled);
    assert_eq!(UserSettings::load().default_agent, "Antigravity");

    ipc_handle.abort();
}

#[tokio::test]
async fn test_init_writes_config_and_presets_before_ensure_daemon_running() {
    // No daemon listening and PATH empty so ensure_daemon_running() fails.
    // config.toml, settings.json, and presets.json must already be written on disk!
    let env = IsolatedEnv::new(true);
    let missing_sock = env.path().join("no-daemon.sock");

    let res = run_init_wizard(
        InitArgs {
            non_interactive: true,
            yes: false,
            skip_auth: true,
            workspace: None,
            agent: Some("agy".into()),
            sandbox: Some("auto".into()),
            desktop_notifications: Some(true),
        },
        missing_sock,
    )
    .await;

    assert!(
        res.is_err(),
        "expected ensure_daemon_running to fail when daemon is absent"
    );
    assert!(
        env.config_path.is_file(),
        "config.toml must be written before daemon startup"
    );
    assert!(
        env.settings_path.is_file(),
        "settings.json must be written before daemon startup"
    );
    assert!(
        env.presets_path.is_file(),
        "presets.json must be written before daemon startup"
    );

    let cfg = Config::load(&env.config_path).unwrap();
    assert!(cfg.sandbox.enabled);
    assert_eq!(cfg.sandbox.backend, SandboxBackend::Auto);
}

#[tokio::test]
async fn test_init_errors_on_corrupt_existing_config_toml() {
    let env = IsolatedEnv::new(true);
    std::fs::create_dir_all(env.config_path.parent().unwrap()).unwrap();
    std::fs::write(&env.config_path, "not = [valid toml").unwrap();

    let err = run_init_wizard(
        InitArgs {
            non_interactive: true,
            yes: false,
            skip_auth: true,
            workspace: None,
            agent: Some("agy".into()),
            sandbox: Some("auto".into()),
            desktop_notifications: Some(true),
        },
        env.socket_path.clone(),
    )
    .await
    .expect_err("corrupt config.toml must return an error instead of silently falling back");

    let msg = format!("{err:#}");
    assert!(msg.contains("parsing config file"), "got: {msg}");
}
