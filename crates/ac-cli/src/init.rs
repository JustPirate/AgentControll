//! Guided `ac init` onboarding wizard.
//!
//! Detects installed agent binaries (`agy`, `claude`) and host kernel
//! sandboxing capabilities (`bwrap` / Landlock), safely initializes
//! `config.toml`, `settings.json`, and starter `presets.json` **before**
//! starting `agentcontrold`, optionally registers a workspace Project, and
//! optionally guides account onboarding.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;

use ac_core::{
    config::Config,
    platform::paths::{config_dir, find_executable_in_path},
    presets::PresetStore,
    sandbox::{SandboxBackend, SandboxCapabilities},
    settings::UserSettings,
};

use crate::{auth, client::DaemonClient};

/// CLI arguments for `ac init` / `agentcontroll init` / `agent-control init`.
#[derive(Args, Debug, Clone, Default)]
pub struct InitArgs {
    /// Run without interactive stdin prompts, using flags and detected defaults.
    #[arg(long)]
    pub non_interactive: bool,

    /// Automatically confirm prompts and overwrite existing config/settings/presets files.
    #[arg(short = 'y', long)]
    pub yes: bool,

    /// Skip account onboarding during initialization.
    #[arg(long)]
    pub skip_auth: bool,

    /// Workspace or git repository path to register as a Project.
    #[arg(long, value_name = "PATH")]
    pub workspace: Option<PathBuf>,

    /// Default agent type (`agy` or `claude`).
    #[arg(long, value_name = "TYPE")]
    pub agent: Option<String>,

    /// Kernel sandbox mode (`auto`, `bubblewrap`, `landlock`, or `off`).
    #[arg(long, value_name = "MODE")]
    pub sandbox: Option<String>,

    /// Enable or disable OS desktop notifications (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub desktop_notifications: Option<bool>,
}

/// Summary of actions taken by the onboarding wizard.
#[derive(Debug, Clone)]
pub struct InitSummary {
    pub config_path: PathBuf,
    pub settings_path: PathBuf,
    pub presets_path: PathBuf,
    pub config_written: bool,
    pub settings_written: bool,
    pub presets_written: bool,
    pub default_agent: String,
    pub sandbox_enabled: bool,
    pub sandbox_backend: SandboxBackend,
    pub desktop_notifications: bool,
    pub registered_project_id: Option<String>,
    pub registered_project_path: Option<PathBuf>,
    pub daemon_reachable: bool,
}

#[derive(Debug, Clone)]
struct DetectedEnvironment {
    agy_path: Option<PathBuf>,
    claude_path: Option<PathBuf>,
    sandbox: SandboxCapabilities,
}

fn detect_environment() -> DetectedEnvironment {
    let agy_path = find_executable_in_path("agy")
        .into_iter()
        .next()
        .or_else(|| {
            let fallback = PathBuf::from(ac_core::adapter::resolve_real_antigravity_bin());
            fallback.is_file().then_some(fallback)
        });
    let claude_path = find_executable_in_path("claude").into_iter().next();
    let sandbox = SandboxCapabilities::detect();
    DetectedEnvironment {
        agy_path,
        claude_path,
        sandbox,
    }
}

fn normalize_agent_type(raw: &str) -> Result<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Ok("agy".to_string()),
        "claude" | "claude-code" | "anthropic" => Ok("claude".to_string()),
        "pty" | "generic-pty" | "shell" => Ok(raw.trim().to_ascii_lowercase()),
        other => anyhow::bail!(
            "Unsupported agent type '{other}'. Supported values: agy, claude, pty, shell"
        ),
    }
}

fn parse_sandbox_mode(raw: &str) -> Result<(bool, SandboxBackend)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" | "false" => Ok((false, SandboxBackend::Off)),
        "auto" => Ok((true, SandboxBackend::Auto)),
        "bubblewrap" | "bwrap" => Ok((true, SandboxBackend::Bubblewrap)),
        "landlock" => Ok((true, SandboxBackend::Landlock)),
        other => anyhow::bail!(
            "Unsupported sandbox mode '{other}'. Supported values: auto, bubblewrap, landlock, off"
        ),
    }
}

fn settings_agent_label(agent_type: &str) -> String {
    match agent_type {
        "agy" => "Antigravity".to_string(),
        "claude" => "Claude Code".to_string(),
        other => other.to_string(),
    }
}

fn read_prompt(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    let n = io::stdin().lock().read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_string()))
}

fn confirm_yes_no(prompt: &str, default_yes: bool) -> Result<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    let Some(ans) = read_prompt(&format!("{prompt} {suffix}: "))? else {
        return Ok(default_yes);
    };
    if ans.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(
        ans.to_ascii_lowercase().as_str(),
        "y" | "yes" | "true" | "1"
    ))
}

fn should_write_file(path: &Path, args: &InitArgs, label: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(true);
    }
    if args.yes {
        return Ok(true);
    }
    if args.non_interactive {
        return Ok(false);
    }
    confirm_yes_no(
        &format!("{label} already exists at {}. Overwrite?", path.display()),
        false,
    )
}

fn detect_git_root(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.join(".git").exists() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

/// Run the guided onboarding wizard.
pub async fn run_init_wizard(args: InitArgs, socket_path: PathBuf) -> Result<InitSummary> {
    println!("AgentControll Setup Wizard\n");

    let env_info = detect_environment();
    println!("Detected environment:");
    println!(
        "  Antigravity (agy): {}",
        env_info
            .agy_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".to_string())
    );
    println!(
        "  Claude Code:       {}",
        env_info
            .claude_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".to_string())
    );
    println!(
        "  Landlock ABI:      {}",
        env_info
            .sandbox
            .landlock_abi
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| "unavailable".to_string())
    );
    println!(
        "  Bubblewrap (bwrap):{}",
        if env_info.sandbox.bwrap_works {
            format!(
                " available ({})",
                env_info
                    .sandbox
                    .bwrap_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            )
        } else {
            " unavailable".to_string()
        }
    );
    println!();

    // 1. Resolve default agent
    let default_detected_agent = if env_info.agy_path.is_some() {
        "agy"
    } else if env_info.claude_path.is_some() {
        "claude"
    } else {
        "agy"
    };

    let default_agent = if let Some(ref a) = args.agent {
        normalize_agent_type(a)?
    } else if args.non_interactive {
        default_detected_agent.to_string()
    } else {
        let prompt = format!("Default agent (`agy` or `claude`) [{default_detected_agent}]: ");
        match read_prompt(&prompt)? {
            Some(s) if !s.is_empty() => normalize_agent_type(&s)?,
            _ => default_detected_agent.to_string(),
        }
    };

    // 2. Resolve sandbox policy
    let (sandbox_enabled, sandbox_backend) = if let Some(ref sb) = args.sandbox {
        parse_sandbox_mode(sb)?
    } else if args.non_interactive {
        if env_info.sandbox.any_available() {
            (true, SandboxBackend::Auto)
        } else {
            (false, SandboxBackend::Auto)
        }
    } else {
        let default_mode = if env_info.sandbox.any_available() {
            "auto"
        } else {
            "off"
        };
        let prompt = format!(
            "Kernel sandbox mode (`auto`, `bubblewrap`, `landlock`, `off`) [{default_mode}]: "
        );
        match read_prompt(&prompt)? {
            Some(s) if !s.is_empty() => parse_sandbox_mode(&s)?,
            _ => parse_sandbox_mode(default_mode)?,
        }
    };

    // 3. Resolve desktop notifications
    let desktop_notifications = if let Some(dn) = args.desktop_notifications {
        dn
    } else if args.non_interactive {
        true
    } else {
        confirm_yes_no(
            "Enable desktop notifications for approvals & crashes?",
            true,
        )?
    };

    // 4. Resolve workspace path (validate early if explicitly passed)
    let workspace_path: Option<PathBuf> = if let Some(ref ws) = args.workspace {
        if !ws.exists() || !ws.is_dir() {
            anyhow::bail!(
                "Workspace path does not exist or is not a directory: {}",
                ws.display()
            );
        }
        Some(std::fs::canonicalize(ws).unwrap_or_else(|_| ws.clone()))
    } else if !args.non_interactive {
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(repo_root) = detect_git_root(&cwd) {
                if confirm_yes_no(
                    &format!(
                        "Register git repository {} as a Project?",
                        repo_root.display()
                    ),
                    true,
                )? {
                    Some(std::fs::canonicalize(&repo_root).unwrap_or(repo_root))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    // 5. Write config.toml, settings.json, and starter presets.json BEFORE starting daemon
    let config_path = std::env::var("AC_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir().join("config.toml"));
    let settings_path = UserSettings::file_path();
    let presets_path = PresetStore::default_path();

    let mut cfg = Config::load_if_exists(&config_path)?;
    if !config_path.exists()
        || socket_path != Config::default().socket_path
        || cfg.socket_path == Config::default().socket_path
    {
        cfg.socket_path = socket_path.clone();
    }
    cfg.sandbox.enabled = sandbox_enabled;
    cfg.sandbox.backend = sandbox_backend;
    cfg.notifications.desktop_enabled = desktop_notifications;

    let config_written = if should_write_file(&config_path, &args, "Daemon config")? {
        cfg.save(&config_path)
            .with_context(|| format!("writing {}", config_path.display()))?;
        println!("✓ Wrote config:   {}", config_path.display());
        true
    } else {
        println!("• Kept existing:  {}", config_path.display());
        false
    };

    let mut settings = if settings_path.exists() {
        UserSettings::load()
    } else {
        UserSettings::default()
    };
    settings.default_agent = settings_agent_label(&default_agent);
    if let Some(ref ws) = workspace_path {
        settings.default_working_dir = Some(ws.display().to_string());
    }

    let settings_written = if should_write_file(&settings_path, &args, "User settings")? {
        settings
            .save()
            .map_err(|e| anyhow::anyhow!("writing {}: {e}", settings_path.display()))?;
        println!("✓ Wrote settings: {}", settings_path.display());
        true
    } else {
        println!("• Kept existing:  {}", settings_path.display());
        false
    };

    let presets_written = if should_write_file(&presets_path, &args, "Starter presets")? {
        let mut store = PresetStore::open(&presets_path)?;
        let _ = store.seed_starters()?;
        println!("✓ Wrote presets:  {}", presets_path.display());
        true
    } else {
        println!("• Kept existing:  {}", presets_path.display());
        false
    };

    // 6. Start / connect to daemon AFTER files are persisted on disk
    let client = DaemonClient::new(socket_path);
    client.ensure_daemon_running().await?;
    let daemon_reachable = true;

    // 7. Register project if workspace was selected
    let mut registered_project_id = None;
    if let Some(ref ws) = workspace_path {
        let ws_str = ws.display().to_string();
        let existing_projects = client.list_projects().await?;
        if let Some(existing) = existing_projects.iter().find(|p| p.repo_path == ws_str) {
            println!(
                "• Project already registered: {} ({})",
                existing.name, existing.id
            );
            registered_project_id = Some(existing.id.0.clone());
        } else {
            let proj_name = ws
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("workspace");
            let pid = client
                .register_project(proj_name, &ws_str, Some(&default_agent), &[], "shared")
                .await?;
            println!("✓ Registered project: {proj_name} ({pid}) -> {ws_str}");
            registered_project_id = Some(pid.0);
        }
    }

    // 8. Optional account onboarding (interactive only, unless --skip-auth)
    if !args.skip_auth && !args.non_interactive {
        let accounts = client.list_accounts().await.unwrap_or_default();
        println!(
            "\nRegistered accounts: {}",
            if accounts.is_empty() {
                "none".to_string()
            } else {
                format!("{}", accounts.len())
            }
        );
        println!("Onboard an account now?");
        println!("  1. Antigravity (Google OAuth)");
        println!("  2. Claude Code (API key or isolated OAuth profile)");
        println!("  [Enter] Skip");
        if let Some(choice) = read_prompt("Choice [skip]: ")? {
            match choice.as_str() {
                "1" => {
                    if let Err(e) = auth::run_add_account_flow(&client, None, false).await {
                        eprintln!("Account onboarding skipped/failed: {e}");
                    }
                }
                "2" => {
                    if let Err(e) =
                        auth::run_add_claude_account_flow(&client, None, None, false).await
                    {
                        eprintln!("Claude account onboarding skipped/failed: {e}");
                    }
                }
                _ => {}
            }
        }
    }

    println!("\nNext steps:");
    println!("  • Check system health:    ac doctor");
    println!("  • Inspect daemon status:  ac status");
    println!("  • Open Web Companion:     ac web --open");
    println!("  • Launch TUI dashboard:   ac tui");
    println!("  • List starter presets:   ac preset list");
    if args.skip_auth || args.non_interactive {
        println!("  • Add an account:         ac login --provider agy   (or --provider claude)");
    }

    Ok(InitSummary {
        config_path,
        settings_path,
        presets_path,
        config_written,
        settings_written,
        presets_written,
        default_agent,
        sandbox_enabled,
        sandbox_backend,
        desktop_notifications,
        registered_project_id,
        registered_project_path: workspace_path,
        daemon_reachable,
    })
}
