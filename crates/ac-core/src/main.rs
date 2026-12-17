//! Agent Control daemon entry point.
//!
//! Startup sequence:
//!  1. Load configuration.
//!  2. Initialise tracing.
//!  3. Open event store (SQLite).
//!  4. Open account manager and project registry stores.
//!  5. Emit `DaemonStarted` event.
//!  6. Recover in-memory state from event log.
//!  7. Start session manager task.
//!  8. Start IPC server (Unix socket).
//!  9. Wait for SIGTERM / SIGINT and shut down gracefully.

use anyhow::{Context, Result};
use serde_json::json;
use std::path::PathBuf;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::CompositeAdapterFactory,
    config::Config,
    event_store::EventStore,
    ipc::IpcServer,
    project_registry::{ProjectRegistry, ProjectRegistryHandle, ProjectStore},
    session::manager::{SessionManager, SessionManagerHandle},
    types::{AgentEvent, EventKind},
};

struct DaemonCliArgs {
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
}

fn print_help() {
    println!(
        "AgentControll background supervisor daemon\n\n\
         Usage: agentcontrold [OPTIONS]\n\n\
         Options:\n\
         \x20 -c, --config <PATH>  Path to configuration TOML file [env: AC_CONFIG]\n\
         \x20 -s, --socket <PATH>  Override IPC socket / named pipe endpoint path\n\
         \x20 -h, --help           Print help\n\
         \x20 -V, --version        Print version"
    );
}

fn parse_cli_args() -> std::result::Result<Option<DaemonCliArgs>, String> {
    let mut args = std::env::args_os().skip(1);
    let mut parsed = DaemonCliArgs {
        config: None,
        socket: None,
    };
    while let Some(arg) = args.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("agentcontrold {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-c" | "--config" => {
                let val = args
                    .next()
                    .ok_or_else(|| format!("missing value for option '{s}'"))?;
                if val.is_empty() {
                    return Err(format!("empty value for option '{s}'"));
                }
                parsed.config = Some(PathBuf::from(val));
            }
            "-s" | "--socket" => {
                let val = args
                    .next()
                    .ok_or_else(|| format!("missing value for option '{s}'"))?;
                if val.is_empty() {
                    return Err(format!("empty value for option '{s}'"));
                }
                parsed.socket = Some(PathBuf::from(val));
            }
            _ if s.starts_with("--config=") => {
                let val = &s["--config=".len()..];
                if val.is_empty() {
                    return Err("empty value for option '--config'".into());
                }
                parsed.config = Some(PathBuf::from(val));
            }
            _ if s.starts_with("--socket=") => {
                let val = &s["--socket=".len()..];
                if val.is_empty() {
                    return Err("empty value for option '--socket'".into());
                }
                parsed.socket = Some(PathBuf::from(val));
            }
            _ => {
                return Err(format!("unexpected argument '{s}' (try '--help')"));
            }
        }
    }
    Ok(Some(parsed))
}

fn main() -> Result<()> {
    if let Some(code) = ac_core::sandbox::maybe_run_internal_landlock_exec() {
        std::process::exit(code);
    }
    let cli = match parse_cli_args() {
        Ok(Some(args)) => args,
        Ok(None) => return Ok(()),
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(cli))
}

async fn async_main(cli: DaemonCliArgs) -> Result<()> {
    // ── 1. Configuration ──────────────────────────────────────────────────
    let config_path = cli
        .config
        .or_else(|| {
            std::env::var("AC_CONFIG")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| ac_core::platform::paths::config_dir().join("config.toml"));

    let mut cfg = Config::load_if_exists(&config_path)?;
    if let Some(sock) = cli.socket {
        cfg.socket_path = sock;
    }

    // ── 2. Tracing ────────────────────────────────────────────────────────
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("AC_LOG").unwrap_or_else(|_| {
                cfg.log_level
                    .parse()
                    .unwrap_or_else(|_| "info".parse().unwrap())
            }),
        )
        .init();

    info!("agentcontrold v{} starting", env!("CARGO_PKG_VERSION"));

    // ── 3. Event store ────────────────────────────────────────────────────
    let mut store = EventStore::open(&cfg.db_path)
        .with_context(|| format!("opening event store at {}", cfg.db_path.display()))?;

    // ── 4. Account manager + project registry ─────────────────────────────
    let accounts_db = cfg.db_path.with_file_name("accounts.db");
    let projects_db = cfg.db_path.with_file_name("projects.db");

    let account_store = AccountStore::open(&accounts_db)
        .with_context(|| format!("opening account store at {}", accounts_db.display()))?;
    let account_mgr = AccountManager::new(account_store)?;
    let acct_handle = AccountManagerHandle::new(account_mgr);

    let project_store = ProjectStore::open(&projects_db)
        .with_context(|| format!("opening project store at {}", projects_db.display()))?;
    let project_reg = ProjectRegistry::new(project_store)?;
    let proj_handle = ProjectRegistryHandle::new(project_reg);

    // ── Phase 3: Policy engine + Interaction hub ──────────────────────────
    let policies_db = cfg.db_path.with_file_name("policies.db");
    let interactions_db = cfg.db_path.with_file_name("interactions.db");

    let policy_store = ac_core::policy_engine::PolicyStore::open(&policies_db)
        .with_context(|| format!("opening policy store at {}", policies_db.display()))?;
    let policy_engine = ac_core::policy_engine::PolicyEngine::new(policy_store)?;

    let interaction_store = ac_core::interaction_hub::InteractionStore::open(&interactions_db)
        .with_context(|| format!("opening interaction store at {}", interactions_db.display()))?;
    let interaction_hub =
        ac_core::interaction_hub::InteractionHub::new(interaction_store, policy_engine)?;
    let hub_handle = ac_core::interaction_hub::InteractionHubHandle::new(interaction_hub);

    // ── 5. DaemonStarted event ────────────────────────────────────────────
    let mut daemon_started = AgentEvent::new(
        EventKind::DaemonStarted,
        None,
        json!({ "version": env!("CARGO_PKG_VERSION") }),
        "system",
    );
    store.append(&mut daemon_started)?;

    // ── 6. Session manager ────────────────────────────────────────────────
    let (event_tx, _) = broadcast::channel::<AgentEvent>(1024);
    let (cmd_tx, cmd_rx) = mpsc::channel(256);

    let adapter_factory =
        Box::new(CompositeAdapterFactory::new().with_sandbox_policy(cfg.sandbox.clone()));

    let mut manager = SessionManager::new(
        store,
        cmd_rx,
        event_tx.clone(),
        cfg.max_restarts,
        adapter_factory,
    )
    .with_account_manager_handle(acct_handle.clone())
    .with_project_registry_handle(proj_handle.clone())
    .with_interaction_hub(hub_handle.clone());

    manager.recover_from_store()?;
    let mgr_handle = SessionManagerHandle::new(cmd_tx);
    let mut mgr_task = Some(tokio::spawn(async move { manager.run().await }));

    // ── 6b. Notification dispatcher (independent background subscriber) ────
    let notification_dispatcher = std::sync::Arc::new(
        ac_core::notifications::NotificationDispatcher::new(cfg.notifications.clone()),
    );
    let notif_rx = event_tx.subscribe();
    let mut notif_handle = Some(tokio::spawn(async move {
        notification_dispatcher.run(notif_rx).await
    }));

    // ── 7. IPC server ─────────────────────────────────────────────────────
    let server = IpcServer::bind(&cfg.socket_path, mgr_handle.clone(), event_tx.clone())
        .context("binding IPC socket")?
        .with_account_manager(acct_handle.clone())
        .with_project_registry(proj_handle.clone())
        .with_interaction_hub(hub_handle.clone())
        .with_notifications(cfg.notifications.clone());

    let mut ipc_handle = Some(tokio::spawn(async move { server.run().await }));

    // ── 8. Shared TokenRegistry for WebSocket & Web Companion ──────────────
    let token_registry = if cfg.ws_enabled || cfg.web_enabled {
        let registry = ac_core::ws::TokenRegistry::new();
        if let Ok(env_token) = std::env::var("AC_WS_TOKEN") {
            let trimmed = env_token.trim();
            if !trimmed.is_empty() {
                registry.insert(trimmed, ac_core::types::TokenScope::Admin);
            }
        }
        if let Some(ref path) = cfg.ws_auth_token_path {
            if path.exists() {
                if let Ok(content) = std::fs::read_to_string(path) {
                    registry.load_token_file_str(&content);
                }
            }
        }
        Some(registry)
    } else {
        None
    };

    // ── 8a. WebSocket server (Phase 7 / ADR-009) ──────────────────────────
    let mut ws_handle = if cfg.ws_enabled {
        let registry = token_registry.clone().unwrap_or_default();
        if registry.is_empty() {
            warn!(
                "WebSocket Control API enabled with no auth tokens configured (set AC_WS_TOKEN or ws_auth_token_path); unauthenticated WebSocket RPCs will be rejected"
            );
        }
        let ws_server = ac_core::ws::WsServer::bind(
            &cfg.ws_bind_addr,
            mgr_handle.clone(),
            event_tx.clone(),
            registry,
        )
        .await
        .map(|server| {
            server
                .with_account_manager(acct_handle.clone())
                .with_project_registry(proj_handle.clone())
                .with_interaction_hub(hub_handle.clone())
                .with_notifications(cfg.notifications.clone())
        });

        match ws_server {
            Ok(ws_server) => {
                let handle = tokio::spawn(async move { ws_server.run().await });
                info!(
                    "WebSocket Control API v1 listening on ws://{}",
                    cfg.ws_bind_addr
                );
                Some(handle)
            }
            Err(e) => {
                warn!(
                    "WebSocket Control API unavailable at ws://{}: {e}; continuing with Unix socket IPC",
                    cfg.ws_bind_addr
                );
                None
            }
        }
    } else {
        None
    };

    // ── 8b. Localhost Web Companion (v2.0.0 F3) ───────────────────────────
    let mut web_handle = if cfg.web_enabled {
        let registry = token_registry.clone().unwrap_or_default();
        let web_server = ac_core::web::WebCompanionServer::bind(
            &cfg.web_bind_addr,
            mgr_handle.clone(),
            event_tx.clone(),
            registry,
        )
        .await
        .map(|server| {
            server
                .with_account_manager(acct_handle.clone())
                .with_project_registry(proj_handle.clone())
                .with_interaction_hub(hub_handle.clone())
                .with_notifications(cfg.notifications.clone())
                .with_ws_bind_addr(cfg.ws_bind_addr.clone())
        });

        match web_server {
            Ok(web_server) => {
                let handle = tokio::spawn(async move { web_server.run().await });
                info!("Web Companion listening on http://{}", cfg.web_bind_addr);
                Some(handle)
            }
            Err(e) => {
                warn!(
                    "Web Companion unavailable at http://{}: {e}; continuing without web UI",
                    cfg.web_bind_addr
                );
                None
            }
        }
    } else {
        None
    };

    info!("Daemon ready. Listening on {}", cfg.socket_path.display());

    // ── 9. Monitor critical tasks & shutdown signal ──────────────────────
    let shutdown_fut = wait_for_shutdown_signal();
    tokio::pin!(shutdown_fut);
    let mut fatal_err: Option<anyhow::Error> = None;

    loop {
        tokio::select! {
            _ = &mut shutdown_fut => {
                break;
            }
            res = async {
                match mgr_task.as_mut() {
                    Some(h) => h.await,
                    None => std::future::pending().await,
                }
            } => {
                mgr_task = None;
                let msg = match res {
                    Ok(()) => "SessionManager task exited unexpectedly".to_string(),
                    Err(e) => format!("SessionManager task panicked or was cancelled: {e}"),
                };
                tracing::error!("{msg}");
                fatal_err = Some(anyhow::anyhow!(msg));
                break;
            }
            res = async {
                match ipc_handle.as_mut() {
                    Some(h) => h.await,
                    None => std::future::pending().await,
                }
            } => {
                ipc_handle = None;
                let msg = match res {
                    Ok(()) => "IPC server task exited unexpectedly".to_string(),
                    Err(e) => format!("IPC server task panicked or was cancelled: {e}"),
                };
                tracing::error!("{msg}");
                fatal_err = Some(anyhow::anyhow!(msg));
                break;
            }
            res = async {
                match notif_handle.as_mut() {
                    Some(h) => h.await,
                    None => std::future::pending().await,
                }
            } => {
                notif_handle = None;
                warn!("Notification dispatcher exited unexpectedly: {res:?}");
            }
            res = async {
                match ws_handle.as_mut() {
                    Some(h) => h.await,
                    None => std::future::pending().await,
                }
            } => {
                ws_handle = None;
                warn!("WebSocket server exited unexpectedly: {res:?}");
            }
            res = async {
                match web_handle.as_mut() {
                    Some(h) => h.await,
                    None => std::future::pending().await,
                }
            } => {
                web_handle = None;
                warn!("Web Companion server exited unexpectedly: {res:?}");
            }
        }
    }

    // ── 10. Cleanup ───────────────────────────────────────────────────────
    if let Some(handle) = ipc_handle {
        handle.abort();
        let _ = handle.await;
    }

    if let Some(handle) = ws_handle {
        handle.abort();
        let _ = handle.await;
    }

    if let Some(handle) = web_handle {
        handle.abort();
        let _ = handle.await;
    }

    if let Some(handle) = mgr_task {
        if tokio::time::timeout(std::time::Duration::from_secs(10), mgr_handle.shutdown())
            .await
            .is_err()
        {
            warn!("Timed out waiting for SessionManager graceful shutdown");
            handle.abort();
            let _ = handle.await;
        } else if tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .is_err()
        {
            warn!("SessionManager task did not exit within grace period");
        }
    }
    drop(mgr_handle);

    if let Some(handle) = notif_handle {
        handle.abort();
        let _ = handle.await;
    }

    match ac_core::platform::ipc::cleanup_ipc_endpoint(&cfg.socket_path) {
        Ok(true) => info!("Removed IPC socket {}", cfg.socket_path.display()),
        Ok(false) => {}
        Err(e) => warn!(
            "Failed to remove IPC socket {}: {e}",
            cfg.socket_path.display()
        ),
    }

    if let Some(err) = fatal_err {
        return Err(err);
    }

    info!("agentcontrold stopped");
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            warn!("Failed to register SIGTERM handler: {e}");
            match tokio::signal::ctrl_c().await {
                Ok(()) => info!("Received SIGINT, shutting down"),
                Err(e) => warn!("Signal error: {e}"),
            }
            return;
        }
    };

    tokio::select! {
        res = tokio::signal::ctrl_c() => {
            match res {
                Ok(()) => info!("Received SIGINT, shutting down"),
                Err(e) => warn!("Signal error: {e}"),
            }
        }
        _ = sigterm.recv() => {
            info!("Received SIGTERM, shutting down");
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("Received SIGINT, shutting down"),
        Err(e) => warn!("Signal error: {e}"),
    }
}
