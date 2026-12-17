//! `ac` — Agent Control CLI
//!
//! Communicates with the daemon via the Unix domain socket.
//! Each command sends a JSON request and prints the JSON response.

use ac_core::{
    platform::ipc::{split_stream, IpcStream},
    types::{ApiRequest, ApiResponse},
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::io::IsTerminal;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "ac",
    version,
    about = "AgentControll CLI",
    long_about = "Control AgentControll daemon sessions and events from the command line."
)]
struct Cli {
    /// Path to the daemon Unix socket.
    #[arg(long, global = true, env = "AC_SOCKET")]
    socket: Option<PathBuf>,

    /// Output raw JSON responses (default: pretty-printed).
    #[arg(long, global = true)]
    json: bool,

    /// Output plain tab-delimited text without headers or dividers (ideal for unix pipes and scripts).
    #[arg(long, short = 'p', global = true)]
    plain: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Session management commands.
    #[command(subcommand)]
    Session(SessionCmd),
    /// Conversation inspection and discovery commands.
    #[command(subcommand)]
    Conversation(ConversationCmd),
    /// Account management commands.
    #[command(subcommand)]
    Account(AccountCmd),
    /// Project management commands.
    #[command(subcommand)]
    Project(ProjectCmd),
    /// Interaction management commands (Phase 3).
    #[command(subcommand)]
    Interaction(InteractionCmd),
    /// Policy management commands (Phase 3).
    #[command(subcommand)]
    Policy(PolicyCmd),
    /// Reusable session preset commands.
    #[command(subcommand)]
    Preset(PresetCmd),
    /// Desktop notification and webhook commands.
    #[command(subcommand)]
    Notify(NotifyCmd),
    /// Audit log commands (Phase 3).
    #[command(subcommand)]
    Audit(AuditCmd),
    /// Event log commands.
    #[command(subcommand)]
    Events(EventsCmd),
    /// Daemon status.
    Status,
    /// Log in to an account (Antigravity / Google or Claude Code).
    Login {
        /// Provider to authenticate with ("agy" or "claude").
        #[arg(long, default_value = "agy")]
        provider: String,
        /// Optional friendly label for the account.
        #[arg(short, long)]
        name: Option<String>,
        /// Don't open a browser: print the login URL and paste the redirect URL back (Antigravity).
        #[arg(long)]
        cli: bool,
        /// Read Anthropic API key from this environment variable (Claude).
        #[arg(long, conflicts_with = "api_key_stdin")]
        api_key_env: Option<String>,
        /// Read Anthropic API key from stdin (Claude).
        #[arg(long)]
        api_key_stdin: bool,
    },
    /// Launch the interactive Ratatui TUI dashboard.
    Tui,
    /// Launch the interactive Ratatui TUI dashboard (alias for tui).
    Dashboard,
    /// Guided onboarding wizard to initialize AgentControll configuration, presets, and projects.
    Init(ac_cli::init::InitArgs),
    /// Show or open the localhost Web Companion dashboard URL.
    Web {
        /// Open the Web Companion URL in your default browser.
        #[arg(long)]
        open: bool,
    },
    /// Diagnose AgentControll installation, configuration, Antigravity integration, accounts, profiles, and sessions.
    Doctor {
        /// Perform additional safe deep diagnostics.
        #[arg(long)]
        deep: bool,
    },
}

/// Conversation inspection and discovery subcommands.
#[derive(Subcommand)]
enum ConversationCmd {
    /// List discovered conversations from host storage and account profiles.
    List {
        /// Optional account ID or label to filter conversations.
        #[arg(long)]
        account: Option<String>,
    },
    /// Show read-only conversation metadata and transcript turns.
    #[command(aliases = ["history", "view"])]
    Show {
        /// Conversation ID.
        conversation_id: String,
        /// Optional source account ID or label.
        #[arg(long)]
        account: Option<String>,
        /// Optional maximum number of recent turns to display.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Copy allowlisted conversation data into a target account profile.
    #[command(aliases = ["share", "import"])]
    Copy {
        /// Conversation ID to copy.
        conversation_id: String,
        /// Optional source account ID or label (auto-discovered if omitted).
        #[arg(long = "from")]
        from: Option<String>,
        /// Target account ID or label.
        #[arg(long = "to")]
        to: String,
        /// Overwrite an existing conversation DB in the target profile.
        #[arg(long)]
        overwrite: bool,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    /// Create a new session (without starting it).
    Create {
        /// Task description for the agent (optional when --preset has a default task or instructions).
        #[arg(short, long)]
        task: Option<String>,
        /// Agent type (default: agy, or preset's agent_type when --preset is used).
        #[arg(short, long)]
        agent_type: Option<String>,
        /// Optional preset name or ID.
        #[arg(long)]
        preset: Option<String>,
        /// Optional project ID.
        #[arg(long)]
        project_id: Option<String>,
        /// Optional explicit account ID.
        #[arg(long)]
        account_id: Option<String>,
        /// Optional working directory.
        #[arg(long)]
        working_dir: Option<String>,
        /// Optional conversation ID to resume.
        #[arg(short = 'c', long = "conversation")]
        conversation: Option<String>,
        /// Optional source account ID or label to import --conversation from.
        #[arg(long = "from-account")]
        from_account: Option<String>,
    },
    /// Start a session (transition Idle → Starting → Working).
    Start {
        /// Session ID.
        session_id: String,
    },
    /// Create and immediately start a session.
    Run {
        /// Task description for the agent (optional when --preset has a default task or instructions).
        #[arg(short, long)]
        task: Option<String>,
        /// Agent type (default: agy, or preset's agent_type when --preset is used).
        #[arg(short, long)]
        agent_type: Option<String>,
        /// Optional preset name or ID.
        #[arg(long)]
        preset: Option<String>,
        /// Optional project ID.
        #[arg(long)]
        project_id: Option<String>,
        /// Optional explicit account ID.
        #[arg(long)]
        account_id: Option<String>,
        /// Optional working directory.
        #[arg(long)]
        working_dir: Option<String>,
        /// Optional conversation ID to resume.
        #[arg(short = 'c', long = "conversation")]
        conversation: Option<String>,
        /// Optional source account ID or label to import --conversation from.
        #[arg(long = "from-account")]
        from_account: Option<String>,
    },
    /// Pause a running session.
    Pause {
        /// Session ID.
        session_id: String,
    },
    /// Resume a paused session (or restart a stopped/crashed session).
    Resume {
        /// Session ID.
        session_id: String,
    },
    /// Stop a session.
    Stop {
        /// Session ID.
        session_id: String,
        /// Optional reason for stopping.
        #[arg(short, long)]
        reason: Option<String>,
    },
    /// Remove/delete a session permanently.
    #[command(alias = "delete")]
    Remove {
        /// Session ID.
        session_id: String,
    },
    /// Discover existing Antigravity conversations across host and account profiles.
    Discover,
    /// List all sessions.
    List,
    /// Get details for a specific session.
    Get {
        /// Session ID.
        session_id: String,
    },
    /// Steer a running session by injecting a human instruction.
    Steer {
        /// Session ID.
        session_id: String,
        /// Message/instruction to inject.
        #[arg(short, long)]
        message: String,
    },
    /// Explicitly select an account for an Idle session.
    SelectAccount {
        /// Session ID.
        session_id: String,
        /// Account ID.
        account_id: String,
    },
    /// Switch account for a session (Idle rebind or running hand-off/dynamic).
    SwitchAccount {
        /// Session ID.
        session_id: String,
        /// Target account ID.
        account_id: String,
    },
    /// Capture a safe session snapshot.
    Snapshot {
        /// Session ID.
        session_id: String,
    },
    /// Controlled session hand-off to another account.
    Handoff {
        /// Session ID.
        session_id: String,
        /// Optional target account ID.
        #[arg(short, long)]
        account_id: Option<String>,
    },
}

/// Account management subcommands.
#[derive(Subcommand)]
enum AccountCmd {
    /// Register a new provider account.
    Register {
        #[arg(short, long)]
        label: String,
        #[arg(long)]
        provider: String,
        /// Comma-separated list of agent types this account supports.
        #[arg(long, default_value = "agy")]
        agent_types: String,
        /// Reference key in the credential store (not a raw secret).
        #[arg(long, default_value = "ref:none")]
        credential_ref: String,
        /// Maximum concurrent sessions.
        #[arg(long, default_value = "2")]
        concurrency_cap: u8,
        /// Comma-separated tags for grouping/filtering.
        #[arg(long, default_value = "")]
        tags: String,
    },
    /// List all accounts.
    List,
    /// Query account availability for an agent type and optional tags.
    Availability {
        /// Agent type (e.g. agy, claude, pty).
        #[arg(short, long)]
        agent_type: Option<String>,
        /// Comma-separated tags.
        #[arg(long, default_value = "")]
        tags: String,
    },
    /// Get details for an account.
    Get { account_id: String },
    /// Disable an account (take it out of rotation).
    Disable { account_id: String },
    /// Re-enable a disabled account.
    Enable { account_id: String },
    /// Remove an account (only if it has no active sessions).
    /// Accepts an exact account ID or an unambiguous exact account name.
    Remove {
        account: String,
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
    },
    /// Add a new Antigravity account.
    Add {
        /// Optional friendly label for the account.
        #[arg(short, long)]
        name: Option<String>,
        /// Don't open a browser: print the login URL and paste the redirect URL back.
        #[arg(long)]
        cli: bool,
    },
    /// Add a new Claude Code account.
    AddClaude {
        /// Optional friendly label for the account.
        #[arg(short, long)]
        name: Option<String>,
        /// Read Anthropic API key from this environment variable.
        #[arg(long, conflicts_with = "api_key_stdin")]
        api_key_env: Option<String>,
        /// Read Anthropic API key from stdin.
        #[arg(long)]
        api_key_stdin: bool,
    },
    /// Log in to an account (alias for add).
    Login {
        /// Provider to authenticate with ("agy" or "claude").
        #[arg(long, default_value = "agy")]
        provider: String,
        /// Optional friendly label for the account.
        #[arg(short, long)]
        name: Option<String>,
        /// Don't open a browser: print the login URL and paste the redirect URL back.
        #[arg(long)]
        cli: bool,
        /// Read Anthropic API key from this environment variable (Claude).
        #[arg(long, conflicts_with = "api_key_stdin")]
        api_key_env: Option<String>,
        /// Read Anthropic API key from stdin (Claude).
        #[arg(long)]
        api_key_stdin: bool,
    },
}

/// Project management subcommands.
#[derive(Subcommand)]
enum ProjectCmd {
    /// Register a new project.
    Register {
        #[arg(short, long)]
        name: String,
        #[arg(short, long)]
        repo_path: String,
        /// Default agent type for sessions in this project.
        #[arg(long)]
        default_agent_type: Option<String>,
        /// Comma-separated default account tags.
        #[arg(long, default_value = "")]
        default_account_tags: String,
        /// Workspace policy: shared or worktree_per_session.
        #[arg(long, default_value = "shared")]
        workspace_policy: String,
    },
    /// List all projects.
    List,
    /// Get details for a project.
    Get { project_id: String },
    /// Remove a project (only if no active sessions).
    Remove { project_id: String },
    /// List workspaces for a project.
    Workspaces { project_id: String },
}

/// Interaction management subcommands (Phase 3).
#[derive(Subcommand)]
enum InteractionCmd {
    /// List pending interactions awaiting decision or input.
    ListPending {
        /// Optional session ID filter.
        #[arg(short, long)]
        session_id: Option<String>,
    },
    /// List interactions with optional filters.
    List {
        /// Optional session ID filter.
        #[arg(short, long)]
        session_id: Option<String>,
        /// Optional state filter (pending, auto_resolved, human_resolved, dismissed, expired).
        #[arg(long)]
        state: Option<String>,
    },
    /// Get details of a specific interaction.
    Get {
        /// Interaction ID.
        interaction_id: String,
    },
    /// Reply to an interaction (question or approval).
    Reply {
        /// Interaction ID.
        interaction_id: String,
        /// Decision for approval requests: "allow" or "deny".
        #[arg(short, long)]
        decision: Option<String>,
        /// Text response for questions or rationale.
        #[arg(short, long)]
        response: Option<String>,
        /// Actor identity (default: human).
        #[arg(long)]
        actor: Option<String>,
    },
    /// Approve an interaction directly.
    Approve {
        /// Interaction ID.
        interaction_id: String,
        /// Optional response note.
        #[arg(short, long)]
        note: Option<String>,
    },
    /// Deny an interaction directly.
    Deny {
        /// Interaction ID.
        interaction_id: String,
        /// Optional denial reason.
        #[arg(short, long)]
        reason: Option<String>,
    },
    /// Dismiss an interaction without a decision.
    Dismiss {
        /// Interaction ID.
        interaction_id: String,
        /// Actor identity.
        #[arg(long)]
        actor: Option<String>,
    },
}

/// Policy management subcommands (Phase 3).
#[derive(Subcommand)]
enum PolicyCmd {
    /// List policy rules.
    List {
        /// Optional scope filter ("global" or "project:<id>").
        #[arg(short, long)]
        scope: Option<String>,
    },
    /// Get details of a specific policy rule.
    Get {
        /// Policy ID.
        policy_id: String,
    },
    /// Create or update a policy rule.
    Upsert {
        /// Policy ID (if updating existing).
        #[arg(long)]
        policy_id: Option<String>,
        /// Policy rule name.
        #[arg(short, long)]
        name: String,
        /// Scope: "global" or "project:<id>".
        #[arg(short, long, default_value = "global")]
        scope: String,
        /// Priority (higher evaluates first).
        #[arg(long, default_value = "0")]
        priority: i32,
        /// Decision: "allow", "deny", or "require_human".
        #[arg(short, long)]
        decision: String,
        /// JSON array of conditions (e.g. '[{"tool_name_equals":"read_file"}]').
        #[arg(short, long, default_value = "[]")]
        conditions: String,
        /// Whether this policy is disabled.
        #[arg(long)]
        disabled: bool,
    },
    /// Remove a policy rule.
    Remove {
        /// Policy ID.
        policy_id: String,
    },
    /// Test policy evaluation without applying it.
    Test {
        /// Tool name to test.
        #[arg(short, long)]
        tool_name: Option<String>,
        /// Agent type to test.
        #[arg(short, long)]
        agent_type: Option<String>,
        /// Project ID to test.
        #[arg(long)]
        project_id: Option<String>,
    },
}

/// Session preset management subcommands.
#[derive(Subcommand)]
enum PresetCmd {
    /// List all saved session presets.
    List,
    /// Show details of a preset by name or ID.
    Show {
        /// Preset name or ID.
        name: String,
    },
    /// Create a new reusable session preset.
    Create {
        /// Unique preset name.
        name: String,
        /// Optional description.
        #[arg(short, long)]
        description: Option<String>,
        /// Agent type (default: agy).
        #[arg(short, long, default_value = "agy")]
        agent_type: String,
        /// Optional default account label or ID.
        #[arg(long)]
        account: Option<String>,
        /// Comma-separated account tags.
        #[arg(long, default_value = "")]
        account_tags: String,
        /// Optional project name or ID.
        #[arg(long)]
        project: Option<String>,
        /// Optional working directory.
        #[arg(long)]
        working_dir: Option<String>,
        /// Optional model ID.
        #[arg(long)]
        model: Option<String>,
        /// Execution mode: default, accept-edits, or plan.
        #[arg(long, default_value = "default")]
        execution_mode: String,
        /// Permission mode: normal or dangerously-skip-permissions.
        #[arg(long, default_value = "normal")]
        permission_mode: String,
        /// Enable host filesystem sandbox for sessions launched from this preset.
        #[arg(long)]
        sandbox: bool,
        /// Sandbox backend: auto, bubblewrap, landlock, or off.
        #[arg(long, default_value = "auto")]
        sandbox_backend: String,
        /// System instructions prepended to the session task.
        #[arg(long)]
        system_instructions: Option<String>,
        /// Default task description used when --task is omitted.
        #[arg(long)]
        default_task: Option<String>,
    },
    /// Remove a preset by name or ID.
    #[command(alias = "delete")]
    Remove {
        /// Preset name or ID.
        name: String,
    },
    /// Create and immediately start a session from a preset.
    Run {
        /// Preset name or ID.
        name: String,
        /// Optional task override.
        #[arg(short, long)]
        task: Option<String>,
        /// Optional working directory override.
        #[arg(long)]
        working_dir: Option<String>,
        /// Optional account ID or label override.
        #[arg(long)]
        account: Option<String>,
        /// Optional project ID override.
        #[arg(long)]
        project_id: Option<String>,
    },
}

/// Notification and webhook testing subcommands.
#[derive(Subcommand)]
enum NotifyCmd {
    /// Send a test desktop notification and fire configured webhooks.
    Test {
        /// Optional notification title override.
        #[arg(long)]
        title: Option<String>,
        /// Optional notification body override.
        #[arg(long)]
        body: Option<String>,
    },
}

/// Audit log subcommands (Phase 3).
#[derive(Subcommand)]
enum AuditCmd {
    /// List audit log entries.
    List {
        /// Optional session ID filter.
        #[arg(short, long)]
        session_id: Option<String>,
        /// Maximum number of entries to return.
        #[arg(short, long, default_value = "50")]
        limit: u64,
    },
}

#[derive(Subcommand)]
enum EventsCmd {
    /// Query events from the event log.
    Query {
        /// Filter by session ID.
        #[arg(long)]
        session_id: Option<String>,
        /// Maximum number of events to return.
        #[arg(long, default_value = "50")]
        limit: u64,
    },
    /// Stream live events from the daemon.
    Subscribe,
    /// Verify sequence integrity and continuity of the event store (Phase 8).
    Verify {
        /// Optional path to SQLite database (defaults to daemon config path).
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Replay and validate event log against the state machine (Phase 8).
    Replay {
        /// Optional path to SQLite database (defaults to daemon config path).
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

// ── Config & path helpers ─────────────────────────────────────────────────────

fn resolve_config_path() -> PathBuf {
    std::env::var("AC_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ac_core::platform::paths::config_dir().join("config.toml"))
}

fn load_config() -> Result<(PathBuf, ac_core::config::Config)> {
    let path = resolve_config_path();
    let cfg = ac_core::config::Config::load_if_exists(&path)?;
    Ok((path, cfg))
}

fn resolve_socket(
    cli_socket: Option<PathBuf>,
    loaded_cfg: Option<&ac_core::config::Config>,
) -> Result<PathBuf> {
    if let Some(p) = cli_socket.filter(|p| !p.as_os_str().is_empty()) {
        return Ok(p);
    }
    if let Some(cfg) = loaded_cfg {
        return Ok(cfg.socket_path.clone());
    }
    let (_, cfg) = load_config()?;
    Ok(cfg.socket_path)
}

/// Expand ONLY `~` or `~/` (or `~\`) prefixes against `home_dir()`, leaving
/// relative paths unexpanded so daemon validation rejects relative `--working-dir`.
fn expand_tilde_working_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return ac_core::platform::paths::home_dir()
            .to_string_lossy()
            .into_owned();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home = ac_core::platform::paths::home_dir();
        if rest.is_empty() {
            return home.to_string_lossy().into_owned();
        }
        return home.join(rest).to_string_lossy().into_owned();
    }
    raw.to_string()
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if matches!(cli.command, Commands::Tui | Commands::Dashboard) {
        let socket = resolve_socket(cli.socket, None)?;
        let client = ac_cli::client::DaemonClient::new(socket.clone());
        client.ensure_daemon_running().await?;
        return ac_tui::run_tui(socket).await;
    }

    if let Commands::Init(args) = cli.command {
        let socket = resolve_socket(cli.socket, None)?;
        let summary = ac_cli::init::run_init_wizard(args, socket).await?;
        if cli.json {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "config_path": summary.config_path,
                    "settings_path": summary.settings_path,
                    "presets_path": summary.presets_path,
                    "config_written": summary.config_written,
                    "settings_written": summary.settings_written,
                    "presets_written": summary.presets_written,
                    "default_agent": summary.default_agent,
                    "sandbox_enabled": summary.sandbox_enabled,
                    "desktop_notifications": summary.desktop_notifications,
                    "registered_project_id": summary.registered_project_id,
                    "daemon_reachable": summary.daemon_reachable,
                }))?
            );
        }
        return Ok(());
    }

    if let Commands::Web { open } = cli.command {
        let (config_path, cfg) = load_config()?;
        if !cfg.web_enabled {
            anyhow::bail!(
                "Web Companion is disabled in config ({}). Set `web_enabled = true` to enable it.",
                config_path.display()
            );
        }
        let socket = resolve_socket(cli.socket, Some(&cfg))?;
        let client = ac_cli::client::DaemonClient::new(socket);
        client.ensure_daemon_running().await?;
        let url = format!("http://{}", cfg.web_bind_addr);
        if open && !ac_core::agy_auth::open_browser(&url) {
            eprintln!("Could not open a browser automatically.");
        }
        if cli.json {
            println!("{}", serde_json::to_string(&json!({ "url": url }))?);
        } else {
            println!("AgentControll Web Companion: {url}");
        }
        return Ok(());
    }

    if let Commands::Doctor { deep } = cli.command {
        let socket_path = cli
            .socket
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| load_config().ok().map(|(_, c)| c.socket_path));
        let code = ac_cli::doctor::run_doctor(ac_core::doctor::DoctorOpts {
            deep,
            json: cli.json,
            socket_path,
            ..Default::default()
        })
        .await?;
        std::process::exit(code);
    }

    if let Commands::Login {
        ref provider,
        ref name,
        cli: cli_mode,
        ref api_key_env,
        api_key_stdin,
    } = cli.command
    {
        let socket = resolve_socket(cli.socket, None)?;
        let client = ac_cli::client::DaemonClient::new(socket);
        client.ensure_daemon_running().await?;
        if ac_core::claude_auth::is_claude_provider(provider) {
            ac_cli::auth::run_add_claude_account_flow(
                &client,
                name.clone(),
                api_key_env.clone(),
                api_key_stdin,
            )
            .await?;
        } else if matches!(
            provider.trim().to_ascii_lowercase().as_str(),
            "agy" | "antigravity"
        ) {
            ac_cli::auth::run_add_account_flow(&client, name.clone(), cli_mode).await?;
        } else {
            anyhow::bail!("Unsupported provider '{provider}'. Supported providers: agy, claude");
        }
        return Ok(());
    }

    if let Commands::Account(AccountCmd::AddClaude {
        ref name,
        ref api_key_env,
        api_key_stdin,
    }) = cli.command
    {
        let socket = resolve_socket(cli.socket, None)?;
        let client = ac_cli::client::DaemonClient::new(socket);
        client.ensure_daemon_running().await?;
        ac_cli::auth::run_add_claude_account_flow(
            &client,
            name.clone(),
            api_key_env.clone(),
            api_key_stdin,
        )
        .await?;
        return Ok(());
    }

    if let Commands::Account(AccountCmd::Add {
        ref name,
        cli: cli_mode,
    }) = cli.command
    {
        let socket = resolve_socket(cli.socket, None)?;
        let client = ac_cli::client::DaemonClient::new(socket);
        client.ensure_daemon_running().await?;
        ac_cli::auth::run_add_account_flow(&client, name.clone(), cli_mode).await?;
        return Ok(());
    }

    if let Commands::Account(AccountCmd::Login {
        ref provider,
        ref name,
        cli: cli_mode,
        ref api_key_env,
        api_key_stdin,
    }) = cli.command
    {
        let socket = resolve_socket(cli.socket, None)?;
        let client = ac_cli::client::DaemonClient::new(socket);
        client.ensure_daemon_running().await?;
        if ac_core::claude_auth::is_claude_provider(provider) {
            ac_cli::auth::run_add_claude_account_flow(
                &client,
                name.clone(),
                api_key_env.clone(),
                api_key_stdin,
            )
            .await?;
        } else if matches!(
            provider.trim().to_ascii_lowercase().as_str(),
            "agy" | "antigravity"
        ) {
            ac_cli::auth::run_add_account_flow(&client, name.clone(), cli_mode).await?;
        } else {
            anyhow::bail!("Unsupported provider '{provider}'. Supported providers: agy, claude");
        }
        return Ok(());
    }

    if let Commands::Account(AccountCmd::Remove { ref account, yes }) = cli.command {
        let socket = resolve_socket(cli.socket, None)?;
        let client = ac_cli::client::DaemonClient::new(socket);
        client.ensure_daemon_running().await?;
        return ac_cli::launcher::remove_account_command(&client, account, yes).await;
    }

    if let Commands::Events(EventsCmd::Verify { ref db }) = cli.command {
        let db_path = match db {
            Some(p) => p.clone(),
            None => load_config()?.1.db_path,
        };
        let store = ac_core::event_store::EventStore::open_for_verification(&db_path)?;
        let report = store.verify_integrity()?;
        if cli.json {
            println!("{}", serde_json::to_string(&report)?);
        } else {
            println!("Event Store Integrity Report:");
            println!("  Database:        {}", db_path.display());
            println!("  Schema Version:  {}", report.schema_version);
            println!("  Total Events:    {}", report.total_events);
            println!("  Max Sequence:    {}", report.max_seq);
            println!("  Gaps Detected:   {}", report.gap_count);
            println!(
                "  Status:          {}",
                if report.is_valid {
                    "VALID"
                } else {
                    "CORRUPTED"
                }
            );
        }
        if !report.is_valid {
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Commands::Events(EventsCmd::Replay { ref db }) = cli.command {
        let db_path = match db {
            Some(p) => p.clone(),
            None => load_config()?.1.db_path,
        };
        let start = std::time::Instant::now();
        let store = ac_core::event_store::EventStore::open_read_only(&db_path)?;
        let total_events = store.max_seq()?;
        let (event_tx, _) = tokio::sync::broadcast::channel(16);
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(16);
        let adapter_factory = Box::new(ac_core::adapter::CompositeAdapterFactory::new());
        let mut mgr = ac_core::session::manager::SessionManager::new(
            store,
            cmd_rx,
            event_tx,
            3,
            adapter_factory,
        );
        mgr.replay_read_only()?;
        let elapsed = start.elapsed();
        let sessions = mgr.sessions();
        if cli.json {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "events_replayed": total_events,
                    "sessions_reconstructed": sessions.len(),
                    "duration_ms": elapsed.as_millis(),
                    "success": true
                }))?
            );
        } else {
            println!("Event Store Replay Report:");
            println!("  Database:               {}", db_path.display());
            println!("  Events Replayed:        {}", total_events);
            println!("  Sessions Reconstructed: {}", sessions.len());
            println!("  Duration:               {:?}", elapsed);
            println!("  Status:                 SUCCESS");
        }
        return Ok(());
    }

    let (cmd, params) = build_request(&cli.command)?;
    let socket = resolve_socket(cli.socket, None)?;

    if cmd == "events.subscribe" {
        // Streaming: print each event line as it arrives
        subscribe_events(&socket).await?;
        return Ok(());
    }

    let resp = send_command(&socket, &cmd, params).await?;

    let plain = cli.plain || !std::io::stdout().is_terminal();

    if cli.json {
        println!("{}", serde_json::to_string(&resp)?);
    } else {
        print_response(&resp, plain);
    }

    if !resp.ok {
        std::process::exit(1);
    }

    Ok(())
}

fn build_request(commands: &Commands) -> Result<(String, serde_json::Value)> {
    let (cmd, params) = match commands {
        Commands::Status => ("daemon.status".to_owned(), json!({})),
        Commands::Tui
        | Commands::Dashboard
        | Commands::Init(_)
        | Commands::Web { .. }
        | Commands::Login { .. }
        | Commands::Doctor { .. } => {
            unreachable!()
        }

        Commands::Session(s) => match s {
            SessionCmd::Create {
                task,
                agent_type,
                preset,
                project_id,
                account_id,
                working_dir,
                conversation,
                from_account,
            } => {
                if preset.is_none() && task.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    anyhow::bail!("--task is required unless --preset is specified");
                }
                let mut map = serde_json::Map::new();
                if let Some(t) = task {
                    map.insert("task_description".into(), json!(t));
                }
                if let Some(at) = agent_type {
                    map.insert("agent_type".into(), json!(at));
                } else if preset.is_none() {
                    map.insert("agent_type".into(), json!("agy"));
                }
                if let Some(p) = preset {
                    map.insert("preset".into(), json!(p));
                }
                if let Some(pid) = project_id {
                    map.insert("project_id".into(), json!(pid));
                }
                if let Some(aid) = account_id {
                    map.insert("account_id".into(), json!(aid));
                }
                if let Some(wd) = working_dir {
                    map.insert("working_dir".into(), json!(expand_tilde_working_dir(wd)));
                }
                if let Some(cid) = conversation {
                    map.insert("conversation_id".into(), json!(cid));
                    map.insert("launch".into(), json!({ "conversation_id": cid }));
                }
                if let Some(fa) = from_account {
                    map.insert("source_account_id".into(), json!(fa));
                }
                ("session.create".to_owned(), serde_json::Value::Object(map))
            }
            SessionCmd::Start { session_id } => (
                "session.start".to_owned(),
                json!({ "session_id": session_id }),
            ),
            SessionCmd::Run {
                task,
                agent_type,
                preset,
                project_id,
                account_id,
                working_dir,
                conversation,
                from_account,
            } => {
                if preset.is_none() && task.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    anyhow::bail!("--task is required unless --preset is specified");
                }
                let mut map = serde_json::Map::new();
                if let Some(t) = task {
                    map.insert("task_description".into(), json!(t));
                }
                if let Some(at) = agent_type {
                    map.insert("agent_type".into(), json!(at));
                } else if preset.is_none() {
                    map.insert("agent_type".into(), json!("agy"));
                }
                if let Some(p) = preset {
                    map.insert("preset".into(), json!(p));
                }
                if let Some(pid) = project_id {
                    map.insert("project_id".into(), json!(pid));
                }
                if let Some(aid) = account_id {
                    map.insert("account_id".into(), json!(aid));
                }
                if let Some(wd) = working_dir {
                    map.insert("working_dir".into(), json!(expand_tilde_working_dir(wd)));
                }
                if let Some(cid) = conversation {
                    map.insert("conversation_id".into(), json!(cid));
                    map.insert("launch".into(), json!({ "conversation_id": cid }));
                }
                if let Some(fa) = from_account {
                    map.insert("source_account_id".into(), json!(fa));
                }
                (
                    "session.create_and_start".to_owned(),
                    serde_json::Value::Object(map),
                )
            }
            SessionCmd::Pause { session_id } => (
                "session.pause".to_owned(),
                json!({ "session_id": session_id }),
            ),
            SessionCmd::Resume { session_id } => (
                "session.resume".to_owned(),
                json!({ "session_id": session_id }),
            ),
            SessionCmd::Stop { session_id, reason } => (
                "session.stop".to_owned(),
                json!({ "session_id": session_id, "reason": reason }),
            ),
            SessionCmd::Remove { session_id } => (
                "session.remove".to_owned(),
                json!({ "session_id": session_id }),
            ),
            SessionCmd::Discover => ("session.discover".to_owned(), json!({})),
            SessionCmd::List => ("session.list".to_owned(), json!({})),
            SessionCmd::Get { session_id } => (
                "session.get".to_owned(),
                json!({ "session_id": session_id }),
            ),
            SessionCmd::Steer {
                session_id,
                message,
            } => (
                "session.steer".to_owned(),
                json!({ "session_id": session_id, "message": message }),
            ),
            SessionCmd::SelectAccount {
                session_id,
                account_id,
            } => (
                "session.select_account".to_owned(),
                json!({ "session_id": session_id, "account_id": account_id }),
            ),
            SessionCmd::SwitchAccount {
                session_id,
                account_id,
            } => (
                "session.switch_account".to_owned(),
                json!({ "session_id": session_id, "target_account_id": account_id }),
            ),
            SessionCmd::Snapshot { session_id } => (
                "session.snapshot".to_owned(),
                json!({ "session_id": session_id }),
            ),
            SessionCmd::Handoff {
                session_id,
                account_id,
            } => (
                "session.handoff".to_owned(),
                json!({ "session_id": session_id, "target_account_id": account_id }),
            ),
        },

        Commands::Conversation(c) => match c {
            ConversationCmd::List { account } => {
                let mut map = serde_json::Map::new();
                if let Some(a) = account {
                    map.insert("account_id".into(), json!(a));
                }
                (
                    "conversation.list".to_owned(),
                    serde_json::Value::Object(map),
                )
            }
            ConversationCmd::Show {
                conversation_id,
                account,
                limit,
            } => {
                let mut map = serde_json::Map::new();
                map.insert("conversation_id".into(), json!(conversation_id));
                if let Some(a) = account {
                    map.insert("account_id".into(), json!(a));
                }
                if let Some(l) = limit {
                    map.insert("limit".into(), json!(l));
                }
                (
                    "conversation.show".to_owned(),
                    serde_json::Value::Object(map),
                )
            }
            ConversationCmd::Copy {
                conversation_id,
                from,
                to,
                overwrite,
            } => {
                let mut map = serde_json::Map::new();
                map.insert("conversation_id".into(), json!(conversation_id));
                map.insert("target_account_id".into(), json!(to));
                if let Some(src) = from {
                    map.insert("source_account_id".into(), json!(src));
                }
                map.insert("overwrite".into(), json!(overwrite));
                (
                    "conversation.copy".to_owned(),
                    serde_json::Value::Object(map),
                )
            }
        },

        Commands::Account(a) => match a {
            AccountCmd::Register {
                label,
                provider,
                agent_types,
                credential_ref,
                concurrency_cap,
                tags,
            } => {
                let agent_types_vec: Vec<&str> = agent_types.split(',').map(str::trim).collect();
                let tags_vec: Vec<&str> = if tags.is_empty() {
                    vec![]
                } else {
                    tags.split(',').map(str::trim).collect()
                };
                (
                    "account.register".to_owned(),
                    json!({
                        "label": label,
                        "provider": provider,
                        "agent_types": agent_types_vec,
                        "credential_ref": credential_ref,
                        "concurrency_cap": concurrency_cap,
                        "tags": tags_vec,
                    }),
                )
            }
            AccountCmd::List => ("account.list".to_owned(), json!({})),
            AccountCmd::Availability { agent_type, tags } => {
                let tags_vec: Vec<&str> = if tags.is_empty() {
                    vec![]
                } else {
                    tags.split(',').map(str::trim).collect()
                };
                (
                    "account.query_availability".to_owned(),
                    json!({
                        "agent_type": agent_type,
                        "tags": tags_vec,
                    }),
                )
            }
            AccountCmd::Get { account_id } => (
                "account.get".to_owned(),
                json!({ "account_id": account_id }),
            ),
            AccountCmd::Disable { account_id } => (
                "account.disable".to_owned(),
                json!({ "account_id": account_id }),
            ),
            AccountCmd::Enable { account_id } => (
                "account.enable".to_owned(),
                json!({ "account_id": account_id }),
            ),
            AccountCmd::Add { .. }
            | AccountCmd::AddClaude { .. }
            | AccountCmd::Login { .. }
            | AccountCmd::Remove { .. } => {
                unreachable!()
            }
        },

        Commands::Project(p) => match p {
            ProjectCmd::Register {
                name,
                repo_path,
                default_agent_type,
                default_account_tags,
                workspace_policy,
            } => {
                let tags_vec: Vec<&str> = if default_account_tags.is_empty() {
                    vec![]
                } else {
                    default_account_tags.split(',').map(str::trim).collect()
                };
                (
                    "project.register".to_owned(),
                    json!({
                        "name": name,
                        "repo_path": repo_path,
                        "default_agent_type": default_agent_type,
                        "default_account_tags": tags_vec,
                        "workspace_policy": workspace_policy,
                    }),
                )
            }
            ProjectCmd::List => ("project.list".to_owned(), json!({})),
            ProjectCmd::Get { project_id } => (
                "project.get".to_owned(),
                json!({ "project_id": project_id }),
            ),
            ProjectCmd::Remove { project_id } => (
                "project.remove".to_owned(),
                json!({ "project_id": project_id }),
            ),
            ProjectCmd::Workspaces { project_id } => (
                "project.workspaces".to_owned(),
                json!({ "project_id": project_id }),
            ),
        },

        Commands::Interaction(i) => match i {
            InteractionCmd::ListPending { session_id } => (
                "interaction.list_pending".to_owned(),
                json!({ "session_id": session_id }),
            ),
            InteractionCmd::List { session_id, state } => (
                "interaction.list".to_owned(),
                json!({ "session_id": session_id, "state": state }),
            ),
            InteractionCmd::Get { interaction_id } => (
                "interaction.get".to_owned(),
                json!({ "interaction_id": interaction_id }),
            ),
            InteractionCmd::Reply {
                interaction_id,
                decision,
                response,
                actor,
            } => (
                "interaction.reply".to_owned(),
                json!({
                    "interaction_id": interaction_id,
                    "decision": decision,
                    "response": response,
                    "actor": actor,
                }),
            ),
            InteractionCmd::Approve {
                interaction_id,
                note,
            } => (
                "interaction.reply".to_owned(),
                json!({
                    "interaction_id": interaction_id,
                    "decision": "allow",
                    "response": note,
                }),
            ),
            InteractionCmd::Deny {
                interaction_id,
                reason,
            } => (
                "interaction.reply".to_owned(),
                json!({
                    "interaction_id": interaction_id,
                    "decision": "deny",
                    "response": reason,
                }),
            ),
            InteractionCmd::Dismiss {
                interaction_id,
                actor,
            } => (
                "interaction.dismiss".to_owned(),
                json!({
                    "interaction_id": interaction_id,
                    "actor": actor,
                }),
            ),
        },

        Commands::Policy(p) => match p {
            PolicyCmd::List { scope } => ("policy.list".to_owned(), json!({ "scope": scope })),
            PolicyCmd::Get { policy_id } => {
                ("policy.get".to_owned(), json!({ "policy_id": policy_id }))
            }
            PolicyCmd::Upsert {
                policy_id,
                name,
                scope,
                priority,
                decision,
                conditions,
                disabled,
            } => {
                let conditions_val: serde_json::Value =
                    serde_json::from_str(conditions).context("Invalid --conditions JSON")?;
                if !conditions_val.is_array() {
                    anyhow::bail!("Invalid --conditions JSON: expected a JSON array");
                }
                (
                    "policy.upsert".to_owned(),
                    json!({
                        "policy_id": policy_id,
                        "name": name,
                        "scope": scope,
                        "priority": priority,
                        "decision": decision,
                        "conditions": conditions_val,
                        "enabled": !disabled,
                    }),
                )
            }
            PolicyCmd::Remove { policy_id } => (
                "policy.remove".to_owned(),
                json!({ "policy_id": policy_id }),
            ),
            PolicyCmd::Test {
                tool_name,
                agent_type,
                project_id,
            } => (
                "policy.test".to_owned(),
                json!({
                    "tool_name": tool_name,
                    "agent_type": agent_type,
                    "project_id": project_id,
                }),
            ),
        },

        Commands::Preset(p) => match p {
            PresetCmd::List => ("preset.list".to_owned(), json!({})),
            PresetCmd::Show { name } => ("preset.get".to_owned(), json!({ "name": name })),
            PresetCmd::Create {
                name,
                description,
                agent_type,
                account,
                account_tags,
                project,
                working_dir,
                model,
                execution_mode,
                permission_mode,
                sandbox,
                sandbox_backend,
                system_instructions,
                default_task,
            } => {
                let tags_vec: Vec<&str> = if account_tags.trim().is_empty() {
                    vec![]
                } else {
                    account_tags
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect()
                };
                let sandbox_val = if *sandbox {
                    json!({
                        "enabled": true,
                        "backend": sandbox_backend,
                        "strict": false,
                        "allow_network": true,
                    })
                } else {
                    serde_json::Value::Null
                };
                (
                    "preset.create".to_owned(),
                    json!({
                        "name": name,
                        "description": description,
                        "agent_type": agent_type,
                        "account": account,
                        "account_tags": tags_vec,
                        "project": project,
                        "working_dir": working_dir.as_deref().map(expand_tilde_working_dir),
                        "model": model,
                        "execution_mode": execution_mode,
                        "permission_mode": permission_mode,
                        "sandbox": sandbox_val,
                        "system_instructions": system_instructions,
                        "default_task": default_task,
                    }),
                )
            }
            PresetCmd::Remove { name } => ("preset.remove".to_owned(), json!({ "name": name })),
            PresetCmd::Run {
                name,
                task,
                working_dir,
                account,
                project_id,
            } => {
                let mut map = serde_json::Map::new();
                map.insert("preset".into(), json!(name));
                if let Some(t) = task {
                    map.insert("task_description".into(), json!(t));
                }
                if let Some(wd) = working_dir {
                    map.insert("working_dir".into(), json!(expand_tilde_working_dir(wd)));
                }
                if let Some(acct) = account {
                    map.insert("account_id".into(), json!(acct));
                }
                if let Some(pid) = project_id {
                    map.insert("project_id".into(), json!(pid));
                }
                ("session.run".to_owned(), serde_json::Value::Object(map))
            }
        },

        Commands::Notify(n) => match n {
            NotifyCmd::Test { title, body } => (
                "notification.test".to_owned(),
                json!({ "title": title, "body": body }),
            ),
        },

        Commands::Audit(a) => match a {
            AuditCmd::List { session_id, limit } => (
                "audit.list".to_owned(),
                json!({ "session_id": session_id, "limit": limit }),
            ),
        },

        Commands::Events(e) => match e {
            EventsCmd::Query { session_id, limit } => (
                "events.query".to_owned(),
                json!({ "session_id": session_id, "limit": limit }),
            ),
            EventsCmd::Subscribe => ("events.subscribe".to_owned(), json!({})),
            EventsCmd::Verify { .. } | EventsCmd::Replay { .. } => unreachable!(),
        },
    };
    Ok((cmd, params))
}

// ── Socket helpers ────────────────────────────────────────────────────────────

async fn send_command(
    socket_path: &std::path::Path,
    cmd: &str,
    params: serde_json::Value,
) -> Result<ApiResponse> {
    let stream = IpcStream::connect(socket_path)
        .await
        .with_context(|| format!("connecting to daemon socket: {}", socket_path.display()))?;

    let (read_half, mut write_half) = split_stream(stream);

    let req = ApiRequest {
        v: 1,
        id: "cli-1".to_owned(),
        cmd: cmd.to_owned(),
        params,
    };

    let line = serde_json::to_string(&req)? + "\n";
    write_half.write_all(line.as_bytes()).await?;

    let reader = BufReader::new(read_half);
    let mut lines = reader.lines();
    let response_line = lines
        .next_line()
        .await?
        .context("Daemon closed connection without responding")?;

    let resp: ApiResponse =
        serde_json::from_str(&response_line).context("Failed to parse daemon response")?;
    Ok(resp)
}

async fn subscribe_events(socket_path: &std::path::Path) -> Result<()> {
    let stream = IpcStream::connect(socket_path)
        .await
        .with_context(|| format!("connecting to {}", socket_path.display()))?;

    let (read_half, mut write_half) = split_stream(stream);

    let req = ApiRequest {
        v: 1,
        id: "cli-sub".to_owned(),
        cmd: "events.subscribe".to_owned(),
        params: json!({}),
    };
    let line = serde_json::to_string(&req)? + "\n";
    write_half.write_all(line.as_bytes()).await?;

    let reader = BufReader::new(read_half);
    let mut lines = reader.lines();
    let ack_line = lines
        .next_line()
        .await?
        .context("Daemon closed connection without acknowledging subscription")?;
    let ack: ApiResponse = serde_json::from_str(&ack_line)
        .context("Failed to parse events.subscribe acknowledgement")?;
    if !ack.ok {
        if let Some(err) = ack.error {
            anyhow::bail!("events.subscribe failed ({}): {}", err.code, err.message);
        }
        anyhow::bail!("events.subscribe rejected by daemon");
    }

    println!("Subscribed to event stream (Ctrl-C to stop)...");

    while let Some(line) = lines.next_line().await? {
        // Pretty-print events
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{line}");
        }
    }
    Ok(())
}

// ── Output formatting ─────────────────────────────────────────────────────────

fn print_response(resp: &ApiResponse, plain: bool) {
    if resp.ok {
        let out = format_response(resp, plain);
        print!("{out}");
    } else if let Some(err) = &resp.error {
        eprintln!("Error [{}]: {}", err.code, err.message);
    }
}

fn format_response(resp: &ApiResponse, plain: bool) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if !resp.ok {
        return out;
    }

    let Some(result) = &resp.result else {
        let _ = writeln!(out, "OK");
        return out;
    };

    // Sessions list
    if let Some(sessions) = result.get("sessions").and_then(|s| s.as_array()) {
        if sessions.is_empty() {
            if !plain {
                let _ = writeln!(out, "No sessions.");
            }
            return out;
        }
        if plain {
            for s in sessions {
                let is_ext = s["is_external"].as_bool().unwrap_or(false);
                let ext_tag = if is_ext { "[EXT] " } else { "" };
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}{}",
                    s["id"].as_str().unwrap_or("?"),
                    s["state"].as_str().unwrap_or("?"),
                    s["agent_type"].as_str().unwrap_or("?"),
                    ext_tag,
                    s["task_description"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<26}  {:<12}  {:<20}  TASK",
            "SESSION ID", "STATE", "AGENT"
        );
        let _ = writeln!(out, "{}", "-".repeat(80));
        for s in sessions {
            let is_ext = s["is_external"].as_bool().unwrap_or(false);
            let ext_badge = if is_ext { " [EXT]" } else { "" };
            let agent_str = format!("{}{}", s["agent_type"].as_str().unwrap_or("?"), ext_badge);
            let _ = writeln!(
                out,
                "{:<26}  {:<12}  {:<20}  {}",
                s["id"].as_str().unwrap_or("?"),
                s["state"].as_str().unwrap_or("?"),
                agent_str,
                s["task_description"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Conversations list
    if let Some(conversations) = result.get("conversations").and_then(|c| c.as_array()) {
        if conversations.is_empty() {
            if !plain {
                let _ = writeln!(out, "No conversations found.");
            }
            return out;
        }
        let format_source = |c: &serde_json::Value| -> String {
            let is_ext = c["is_external"].as_bool().unwrap_or(false);
            if is_ext {
                "external".to_string()
            } else {
                match (c["account_label"].as_str(), c["account_id"].as_str()) {
                    (Some(lbl), Some(aid)) => format!("{lbl} ({aid})"),
                    (Some(lbl), None) => lbl.to_string(),
                    (None, Some(aid)) => format!("profile ({aid})"),
                    (None, None) => "profile".to_string(),
                }
            }
        };
        if plain {
            for c in conversations {
                let source = format_source(c);
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    c["conversation_id"].as_str().unwrap_or("?"),
                    source,
                    c["step_count"].as_u64().unwrap_or(0),
                    c["last_modified_time"].as_str().unwrap_or("?"),
                    c["title"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<38}  {:<24}  {:<6}  {:<22}  TITLE",
            "CONVERSATION ID", "SOURCE", "STEPS", "LAST MODIFIED"
        );
        let _ = writeln!(out, "{}", "-".repeat(110));
        for c in conversations {
            let source = format_source(c);
            let _ = writeln!(
                out,
                "{:<38}  {:<24}  {:<6}  {:<22}  {}",
                c["conversation_id"].as_str().unwrap_or("?"),
                source,
                c["step_count"].as_u64().unwrap_or(0),
                c["last_modified_time"].as_str().unwrap_or("?"),
                c["title"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Conversation history (conversation.show)
    if let Some(turns) = result.get("turns").and_then(|t| t.as_array()) {
        if plain {
            for t in turns {
                let user_body = t["user_body"]
                    .as_str()
                    .unwrap_or("")
                    .replace(['\r', '\n', '\t'], " ");
                let agent_body = t["agent_body"]
                    .as_str()
                    .unwrap_or("")
                    .replace(['\r', '\n', '\t'], " ");
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}",
                    t["chunk_index"].as_i64().unwrap_or(0),
                    user_body,
                    agent_body,
                );
            }
            return out;
        }
        let cid = result["conversation_id"].as_str().unwrap_or("?");
        let title = result["title"].as_str().unwrap_or("");
        let is_ext = result["is_external"].as_bool().unwrap_or(false);
        let source = if is_ext {
            "external".to_string()
        } else {
            match (
                result["source_account_label"].as_str(),
                result["source_account_id"].as_str(),
            ) {
                (Some(lbl), Some(aid)) => format!("{lbl} ({aid})"),
                (Some(lbl), None) => lbl.to_string(),
                (None, Some(aid)) => format!("profile ({aid})"),
                (None, None) => "profile".to_string(),
            }
        };
        let _ = writeln!(out, "Conversation: {}", cid);
        if !title.is_empty() {
            let _ = writeln!(out, "Title:        {}", title);
        }
        let _ = writeln!(out, "Source:       {}", source);
        let _ = writeln!(
            out,
            "Steps:        {}",
            result["step_count"].as_u64().unwrap_or(0)
        );
        let _ = writeln!(
            out,
            "Modified:     {}",
            result["last_modified_time"].as_str().unwrap_or("?")
        );
        if let Some(ws) = result["workspace_path"].as_str() {
            let _ = writeln!(out, "Workspace:    {}", ws);
        }
        let _ = writeln!(out);
        if turns.is_empty() {
            let _ = writeln!(out, "No transcript turns.");
            return out;
        }
        for (idx, t) in turns.iter().enumerate() {
            let chunk = t["chunk_index"].as_i64().unwrap_or(idx as i64);
            let _ = writeln!(out, "[Turn {}]", chunk);
            let _ = writeln!(out, "User:  {}", t["user_body"].as_str().unwrap_or(""));
            let _ = writeln!(out, "Agent: {}", t["agent_body"].as_str().unwrap_or(""));
            if idx + 1 < turns.len() {
                let _ = writeln!(out);
            }
        }
        return out;
    }

    // Conversation copy/import result (conversation.copy)
    if result.get("target_account_id").is_some()
        && result.get("already_present").is_some()
        && result.get("conversation_id").is_some()
    {
        let cid = result["conversation_id"].as_str().unwrap_or("?");
        let is_ext = result["source_is_external"].as_bool().unwrap_or(false);
        let source = if is_ext {
            "external".to_string()
        } else {
            match (
                result["source_account_label"].as_str(),
                result["source_account_id"].as_str(),
            ) {
                (Some(lbl), Some(aid)) => format!("{lbl} ({aid})"),
                (Some(lbl), None) => lbl.to_string(),
                (None, Some(aid)) => aid.to_string(),
                (None, None) => "profile".to_string(),
            }
        };
        let target = match (
            result["target_account_label"].as_str(),
            result["target_account_id"].as_str(),
        ) {
            (Some(lbl), Some(aid)) => format!("{lbl} ({aid})"),
            (Some(lbl), None) => lbl.to_string(),
            (None, Some(aid)) => aid.to_string(),
            (None, None) => "?".to_string(),
        };
        let already = result["already_present"].as_bool().unwrap_or(false);
        let brain_files = result["copied_brain_files"].as_u64().unwrap_or(0);
        let annotations = result["copied_annotations"].as_bool().unwrap_or(false);
        if plain {
            let _ = writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\t{}",
                cid,
                source,
                target,
                if already { "already_present" } else { "copied" },
                brain_files,
                annotations,
            );
            return out;
        }
        if already {
            let _ = writeln!(
                out,
                "Conversation {} already present in {} (source: {}).",
                cid, target, source
            );
        } else {
            let _ = writeln!(
                out,
                "Copied conversation {} from {} to {} (brain files: {}, annotations: {}).",
                cid, source, target, brain_files, annotations
            );
        }
        return out;
    }

    // Accounts list
    if let Some(accounts) = result.get("accounts").and_then(|a| a.as_array()) {
        if accounts.is_empty() {
            if !plain {
                let _ = writeln!(out, "No accounts.");
            }
            return out;
        }
        if plain {
            for a in accounts {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    a["id"]
                        .as_str()
                        .or_else(|| a["account_id"].as_str())
                        .unwrap_or("?"),
                    a["state"].as_str().unwrap_or("?"),
                    a["provider"].as_str().unwrap_or("?"),
                    a["concurrency_cap"].as_u64().unwrap_or(0),
                    a["label"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<26}  {:<12}  {:<14}  {:<4}  LABEL",
            "ACCOUNT ID", "STATE", "PROVIDER", "CAP"
        );
        let _ = writeln!(out, "{}", "-".repeat(80));
        for a in accounts {
            let _ = writeln!(
                out,
                "{:<26}  {:<12}  {:<14}  {:<4}  {}",
                a["id"]
                    .as_str()
                    .or_else(|| a["account_id"].as_str())
                    .unwrap_or("?"),
                a["state"].as_str().unwrap_or("?"),
                a["provider"].as_str().unwrap_or("?"),
                a["concurrency_cap"].as_u64().unwrap_or(0),
                a["label"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Projects list
    if let Some(projects) = result.get("projects").and_then(|p| p.as_array()) {
        if projects.is_empty() {
            if !plain {
                let _ = writeln!(out, "No projects.");
            }
            return out;
        }
        if plain {
            for p in projects {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}",
                    p["id"].as_str().unwrap_or("?"),
                    p["name"].as_str().unwrap_or("?"),
                    p["repo_path"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(out, "{:<26}  {:<20}  REPO", "PROJECT ID", "NAME");
        let _ = writeln!(out, "{}", "-".repeat(80));
        for p in projects {
            let _ = writeln!(
                out,
                "{:<26}  {:<20}  {}",
                p["id"].as_str().unwrap_or("?"),
                p["name"].as_str().unwrap_or("?"),
                p["repo_path"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Workspaces list (project.workspaces)
    if let Some(workspaces) = result.get("workspaces").and_then(|w| w.as_array()) {
        if workspaces.is_empty() {
            if !plain {
                let _ = writeln!(out, "No workspaces.");
            }
            return out;
        }
        if plain {
            for w in workspaces {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    w["id"].as_str().unwrap_or("?"),
                    w["kind"].as_str().unwrap_or("?"),
                    w["branch"].as_str().unwrap_or("-"),
                    w["session_id"].as_str().unwrap_or("-"),
                    w["path"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<26}  {:<10}  {:<20}  {:<26}  PATH",
            "WORKSPACE ID", "KIND", "BRANCH", "SESSION ID"
        );
        let _ = writeln!(out, "{}", "-".repeat(104));
        for w in workspaces {
            let _ = writeln!(
                out,
                "{:<26}  {:<10}  {:<20}  {:<26}  {}",
                w["id"].as_str().unwrap_or("?"),
                w["kind"].as_str().unwrap_or("?"),
                w["branch"].as_str().unwrap_or("-"),
                w["session_id"].as_str().unwrap_or("-"),
                w["path"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Interactions list
    if let Some(interactions) = result.get("interactions").and_then(|i| i.as_array()) {
        if interactions.is_empty() {
            if !plain {
                let _ = writeln!(out, "No interactions.");
            }
            return out;
        }
        if plain {
            for i in interactions {
                let details = i["tool_name"]
                    .as_str()
                    .or_else(|| i["prompt"].as_str())
                    .unwrap_or("");
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    i["id"].as_str().unwrap_or("?"),
                    i["session_id"].as_str().unwrap_or("?"),
                    i["kind"].as_str().unwrap_or("?"),
                    i["state"].as_str().unwrap_or("?"),
                    details,
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<26}  {:<26}  {:<16}  {:<14}  DETAILS",
            "INTERACTION ID", "SESSION ID", "KIND", "STATE"
        );
        let _ = writeln!(out, "{}", "-".repeat(100));
        for i in interactions {
            let details = i["tool_name"]
                .as_str()
                .or_else(|| i["prompt"].as_str())
                .unwrap_or("");
            let _ = writeln!(
                out,
                "{:<26}  {:<26}  {:<16}  {:<14}  {}",
                i["id"].as_str().unwrap_or("?"),
                i["session_id"].as_str().unwrap_or("?"),
                i["kind"].as_str().unwrap_or("?"),
                i["state"].as_str().unwrap_or("?"),
                details,
            );
        }
        return out;
    }

    // Policies list
    if let Some(policies) = result.get("policies").and_then(|p| p.as_array()) {
        if policies.is_empty() {
            if !plain {
                let _ = writeln!(out, "No policies.");
            }
            return out;
        }
        if plain {
            for p in policies {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    p["id"].as_str().unwrap_or("?"),
                    p["priority"].as_i64().unwrap_or(0),
                    p["decision"].as_str().unwrap_or("?"),
                    p["scope"].as_str().unwrap_or("?"),
                    p["name"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<26}  {:<8}  {:<12}  {:<14}  NAME",
            "POLICY ID", "PRIORITY", "DECISION", "SCOPE"
        );
        let _ = writeln!(out, "{}", "-".repeat(80));
        for p in policies {
            let _ = writeln!(
                out,
                "{:<26}  {:<8}  {:<12}  {:<14}  {}",
                p["id"].as_str().unwrap_or("?"),
                p["priority"].as_i64().unwrap_or(0),
                p["decision"].as_str().unwrap_or("?"),
                p["scope"].as_str().unwrap_or("?"),
                p["name"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Presets list
    if let Some(presets) = result.get("presets").and_then(|p| p.as_array()) {
        if presets.is_empty() {
            if !plain {
                let _ = writeln!(out, "No presets.");
            }
            return out;
        }
        if plain {
            for p in presets {
                let sb = p
                    .get("sandbox")
                    .and_then(|s| s.get("enabled"))
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    p["name"].as_str().unwrap_or("?"),
                    p["agent_type"].as_str().unwrap_or("?"),
                    p["execution_mode"].as_str().unwrap_or("default"),
                    if sb { "sandbox" } else { "off" },
                    p["description"].as_str().unwrap_or(""),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<20}  {:<10}  {:<14}  {:<8}  DESCRIPTION",
            "NAME", "AGENT", "EXEC MODE", "SANDBOX"
        );
        let _ = writeln!(out, "{}", "-".repeat(86));
        for p in presets {
            let sb = p
                .get("sandbox")
                .and_then(|s| s.get("enabled"))
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let _ = writeln!(
                out,
                "{:<20}  {:<10}  {:<14}  {:<8}  {}",
                p["name"].as_str().unwrap_or("?"),
                p["agent_type"].as_str().unwrap_or("?"),
                p["execution_mode"].as_str().unwrap_or("default"),
                if sb { "enabled" } else { "off" },
                p["description"].as_str().unwrap_or(""),
            );
        }
        return out;
    }

    // Events list (events.query)
    if let Some(events) = result.get("events").and_then(|e| e.as_array()) {
        if events.is_empty() {
            if !plain {
                let _ = writeln!(out, "No events.");
            }
            return out;
        }
        if plain {
            for e in events {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    e["seq"].as_u64().unwrap_or(0),
                    e["timestamp"].as_str().unwrap_or("?"),
                    e["kind"].as_str().unwrap_or("?"),
                    e["session_id"].as_str().unwrap_or("-"),
                    e["triggered_by"].as_str().unwrap_or("?"),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<8}  {:<24}  {:<26}  {:<26}  TRIGGERED BY",
            "SEQ", "TIMESTAMP", "KIND", "SESSION ID"
        );
        let _ = writeln!(out, "{}", "-".repeat(104));
        for e in events {
            let _ = writeln!(
                out,
                "{:<8}  {:<24}  {:<26}  {:<26}  {}",
                e["seq"].as_u64().unwrap_or(0),
                e["timestamp"].as_str().unwrap_or("?"),
                e["kind"].as_str().unwrap_or("?"),
                e["session_id"].as_str().unwrap_or("-"),
                e["triggered_by"].as_str().unwrap_or("?"),
            );
        }
        return out;
    }

    // Audit entries list
    if let Some(entries) = result.get("audit_entries").and_then(|e| e.as_array()) {
        if entries.is_empty() {
            if !plain {
                let _ = writeln!(out, "No audit entries.");
            }
            return out;
        }
        if plain {
            for e in entries {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}",
                    e["timestamp"].as_str().unwrap_or("?"),
                    e["actor"].as_str().unwrap_or("?"),
                    e["action"].as_str().unwrap_or("?"),
                    e["rationale"].as_str().unwrap_or(""),
                );
            }
            return out;
        }
        let _ = writeln!(
            out,
            "{:<24}  {:<20}  {:<14}  RATIONALE",
            "TIMESTAMP", "ACTOR", "ACTION"
        );
        let _ = writeln!(out, "{}", "-".repeat(80));
        for e in entries {
            let _ = writeln!(
                out,
                "{:<24}  {:<20}  {:<14}  {}",
                e["timestamp"].as_str().unwrap_or("?"),
                e["actor"].as_str().unwrap_or("?"),
                e["action"].as_str().unwrap_or("?"),
                e["rationale"].as_str().unwrap_or(""),
            );
        }
        return out;
    }

    let _ = writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(result).unwrap_or_default()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_global_flags_in_trailing_positions() {
        let cli = Cli::try_parse_from(["ac", "session", "list", "--plain"]).unwrap();
        assert!(cli.plain);
        assert!(!cli.json);

        let cli = Cli::try_parse_from(["ac", "session", "list", "-p"]).unwrap();
        assert!(cli.plain);

        let cli = Cli::try_parse_from(["ac", "doctor", "--json"]).unwrap();
        assert!(cli.json);

        let cli = Cli::try_parse_from(["ac", "status", "--socket", "/tmp/custom.sock", "--json"])
            .unwrap();
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/custom.sock")));
        assert!(cli.json);
    }

    #[test]
    fn cli_parses_conversation_and_from_account_flags() {
        let cli = Cli::try_parse_from(["ac", "conversation", "list", "--account", "Work"]).unwrap();
        match cli.command {
            Commands::Conversation(ConversationCmd::List { account }) => {
                assert_eq!(account.as_deref(), Some("Work"));
            }
            _ => panic!("expected conversation list"),
        }

        for alias in ["show", "history", "view"] {
            let cli = Cli::try_parse_from([
                "ac",
                "conversation",
                alias,
                "cid-1",
                "--account",
                "AcctA",
                "--limit",
                "5",
            ])
            .unwrap();
            let (cmd, params) = build_request(&cli.command).unwrap();
            assert_eq!(cmd, "conversation.show");
            assert_eq!(params["conversation_id"], "cid-1");
            assert_eq!(params["account_id"], "AcctA");
            assert_eq!(params["limit"], 5);
        }

        for alias in ["copy", "share", "import"] {
            let cli = Cli::try_parse_from([
                "ac",
                "conversation",
                alias,
                "cid-2",
                "--from",
                "Src",
                "--to",
                "Dst",
                "--overwrite",
            ])
            .unwrap();
            let (cmd, params) = build_request(&cli.command).unwrap();
            assert_eq!(cmd, "conversation.copy");
            assert_eq!(params["conversation_id"], "cid-2");
            assert_eq!(params["source_account_id"], "Src");
            assert_eq!(params["target_account_id"], "Dst");
            assert_eq!(params["overwrite"], true);
        }

        let cli = Cli::try_parse_from([
            "ac",
            "session",
            "run",
            "--task",
            "Resume task",
            "--account-id",
            "Tgt",
            "-c",
            "cid-9",
            "--from-account",
            "Src",
            "--working-dir",
            "relative/path",
        ])
        .unwrap();
        let (cmd, params) = build_request(&cli.command).unwrap();
        assert_eq!(cmd, "session.create_and_start");
        assert_eq!(params["source_account_id"], "Src");
        assert_eq!(params["conversation_id"], "cid-9");
        // Relative working_dir MUST remain unexpanded so daemon ValidationError catches it
        assert_eq!(params["working_dir"], "relative/path");
    }

    #[test]
    fn expand_tilde_only_expands_tilde_prefixes() {
        let home = ac_core::platform::paths::home_dir();
        assert_eq!(
            expand_tilde_working_dir("~"),
            home.to_string_lossy().as_ref()
        );
        assert_eq!(
            expand_tilde_working_dir("~/"),
            home.to_string_lossy().as_ref()
        );
        assert_eq!(
            expand_tilde_working_dir("~/repo"),
            home.join("repo").to_string_lossy().as_ref()
        );
        assert_eq!(
            expand_tilde_working_dir("relative/subdir"),
            "relative/subdir"
        );
        assert_eq!(expand_tilde_working_dir("./local"), "./local");
        assert_eq!(expand_tilde_working_dir("/abs/path"), "/abs/path");
    }

    #[test]
    fn cli_command_debug_assert_has_no_conflicts() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn policy_upsert_rejects_malformed_conditions_json() {
        let cli = Cli::try_parse_from([
            "ac",
            "policy",
            "upsert",
            "--name",
            "BadRule",
            "--decision",
            "allow",
            "--conditions",
            "{not valid json",
        ])
        .unwrap();
        let err = build_request(&cli.command).expect_err("malformed JSON must error");
        let msg = format!("{err:#}");
        assert!(msg.contains("Invalid --conditions JSON"), "got: {msg}");

        let cli_non_arr = Cli::try_parse_from([
            "ac",
            "policy",
            "upsert",
            "--name",
            "BadRule2",
            "--decision",
            "allow",
            "--conditions",
            "{\"tool\":\"x\"}",
        ])
        .unwrap();
        let err = build_request(&cli_non_arr.command).expect_err("non-array JSON must error");
        assert!(format!("{err:#}").contains("expected a JSON array"));
    }

    #[test]
    fn format_response_renders_events_and_workspaces_in_human_and_plain_modes() {
        let ev_resp = ApiResponse::ok(
            "1",
            json!({
                "events": [{
                    "seq": 42,
                    "timestamp": "2026-12-15T12:00:00Z",
                    "kind": "session_started",
                    "session_id": "01SESS",
                    "triggered_by": "system"
                }]
            }),
        );
        let human_ev = format_response(&ev_resp, false);
        assert!(human_ev.contains("SEQ"));
        assert!(human_ev.contains("session_started"));
        assert!(human_ev.contains("01SESS"));

        let plain_ev = format_response(&ev_resp, true);
        assert_eq!(
            plain_ev.trim(),
            "42\t2026-12-15T12:00:00Z\tsession_started\t01SESS\tsystem"
        );

        let empty_ev = ApiResponse::ok("2", json!({ "events": [] }));
        assert_eq!(format_response(&empty_ev, false).trim(), "No events.");
        assert_eq!(format_response(&empty_ev, true), "");

        let ws_resp = ApiResponse::ok(
            "3",
            json!({
                "workspaces": [{
                    "id": "01WS",
                    "kind": "worktree",
                    "branch": "ac/feat",
                    "session_id": "01SESS",
                    "path": "/tmp/ws"
                }]
            }),
        );
        let human_ws = format_response(&ws_resp, false);
        assert!(human_ws.contains("WORKSPACE ID"));
        assert!(human_ws.contains("worktree"));
        assert!(human_ws.contains("/tmp/ws"));

        let plain_ws = format_response(&ws_resp, true);
        assert_eq!(plain_ws.trim(), "01WS\tworktree\tac/feat\t01SESS\t/tmp/ws");

        let empty_ws = ApiResponse::ok("4", json!({ "workspaces": [] }));
        assert_eq!(format_response(&empty_ws, false).trim(), "No workspaces.");
        assert_eq!(format_response(&empty_ws, true), "");
    }
}
