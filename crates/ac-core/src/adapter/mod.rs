//! Adapter contract and built-in adapters.
//!
//! An adapter wraps one agent type and translates its I/O into `AdapterEvent`s.
//! In Phase 1 only the `MockAdapter` is implemented.

pub mod claude;
pub mod mock;
pub mod pty;

use anyhow::Result;
use tokio::sync::mpsc;
use tracing::warn;

use crate::types::{AdapterEvent, Id, ProviderCapabilities, SessionContext};

/// Handle to a running adapter instance. Dropping it terminates the adapter.
pub struct AdapterHandle {
    pub(crate) _drop_guard: Box<dyn std::any::Any + Send>,
    pub(crate) cmd_tx: Option<tokio::sync::mpsc::Sender<crate::types::AgentCommand>>,
}

impl AdapterHandle {
    pub fn new(drop_guard: Box<dyn std::any::Any + Send>) -> Self {
        Self {
            _drop_guard: drop_guard,
            cmd_tx: None,
        }
    }

    pub fn with_cmd_tx(
        drop_guard: Box<dyn std::any::Any + Send>,
        cmd_tx: tokio::sync::mpsc::Sender<crate::types::AgentCommand>,
    ) -> Self {
        Self {
            _drop_guard: drop_guard,
            cmd_tx: Some(cmd_tx),
        }
    }

    /// Send a command to the adapter.
    pub fn send_command(&mut self, cmd: crate::types::AgentCommand) -> Result<()> {
        let Some(tx) = &self.cmd_tx else {
            anyhow::bail!("Adapter command channel is not configured");
        };
        tx.try_send(cmd)
            .map_err(|e| anyhow::anyhow!("Failed to enqueue adapter command: {e}"))
    }

    /// Request the adapter to stop. The adapter may not stop immediately.
    pub fn stop(&mut self) {
        if let Some(tx) = &self.cmd_tx {
            if let Err(e) = tx.try_send(crate::types::AgentCommand::Stop { reason: None }) {
                warn!("Failed to send stop command to adapter: {e}");
            }
        }
    }
}

/// Factory for creating adapter instances.
///
/// Injected into the `SessionManager` so that tests can provide a mock factory,
/// or production can provide multi-agent dispatch (Claude Code, Generic PTY, Mock).
pub trait AdapterFactory {
    /// Return capabilities for a given agent type.
    fn capabilities(&self, agent_type: &str) -> ProviderCapabilities;

    fn create(
        &mut self,
        ctx: SessionContext,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle>;

    /// Validate that a session can be launched (e.g. credentials are usable)
    /// without spawning anything. Used before destructive steps such as
    /// stopping a predecessor during hand-off.
    fn preflight(&self, _ctx: &SessionContext) -> Result<()> {
        Ok(())
    }

    fn create_simple(
        &mut self,
        session_id: Id,
        task_description: String,
        agent_type: String,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        self.create(
            SessionContext::new(session_id, task_description, agent_type),
            event_tx,
        )
    }
}

/// Default composite adapter factory that routes according to `agent_type`.
pub struct CompositeAdapterFactory {
    pub claude_config: claude::ClaudeConfig,
    pub pty_config: pty::PtyConfig,
    pub mock_factory: Option<mock::MockAdapterFactory>,
    pub sandbox_policy: crate::sandbox::SandboxPolicy,
}

impl CompositeAdapterFactory {
    pub fn new() -> Self {
        Self {
            claude_config: claude::ClaudeConfig::default(),
            pty_config: pty::PtyConfig::default(),
            mock_factory: None,
            sandbox_policy: crate::sandbox::SandboxPolicy::default(),
        }
    }

    pub fn with_claude_config(mut self, cfg: claude::ClaudeConfig) -> Self {
        self.claude_config = cfg;
        self
    }

    pub fn with_pty_config(mut self, cfg: pty::PtyConfig) -> Self {
        self.pty_config = cfg;
        self
    }

    pub fn with_mock_factory(mut self, factory: mock::MockAdapterFactory) -> Self {
        self.mock_factory = Some(factory);
        self
    }

    pub fn with_sandbox_policy(mut self, policy: crate::sandbox::SandboxPolicy) -> Self {
        self.sandbox_policy = policy;
        self
    }

    fn effective_sandbox_policy(&self, ctx: &SessionContext) -> crate::sandbox::SandboxPolicy {
        let launch_opts =
            crate::agy_launch::AgyLaunchOptions::from_agent_config(ctx.agent_config.as_ref());
        launch_opts
            .sandbox_policy
            .unwrap_or_else(|| self.sandbox_policy.clone())
    }
}

impl Default for CompositeAdapterFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl AdapterFactory for CompositeAdapterFactory {
    fn preflight(&self, ctx: &SessionContext) -> Result<()> {
        match ctx.agent_type.as_str() {
            "agy" | "antigravity" => {
                Self::preflight_agy(ctx)?;
                let policy = self.effective_sandbox_policy(ctx);
                crate::sandbox::validate_policy_for_launch(&policy, true)?;
                Ok(())
            }
            "claude" | "claude-code" => {
                Self::preflight_claude(ctx)?;
                let policy = self.effective_sandbox_policy(ctx);
                let require_pty = self.claude_config.mode == claude::ClaudeMode::Pty;
                crate::sandbox::validate_policy_for_launch(&policy, require_pty)?;
                Ok(())
            }
            "mock" => Ok(()),
            _ => {
                let policy = self.effective_sandbox_policy(ctx);
                crate::sandbox::validate_policy_for_launch(&policy, true)?;
                Ok(())
            }
        }
    }

    fn capabilities(&self, agent_type: &str) -> ProviderCapabilities {
        match agent_type {
            "claude-code" | "claude" => claude::ClaudeAdapter::capabilities(),
            "generic-pty" | "pty" | "shell" | "bash" | "zsh" | "agy" | "antigravity" => {
                pty::GenericPtyAdapter::capabilities()
            }
            "mock" => {
                if let Some(ref mock) = self.mock_factory {
                    mock.capabilities(agent_type)
                } else {
                    ProviderCapabilities::new(
                        crate::types::AccountSwitchMode::RequiresRestart,
                        true,
                        true,
                    )
                }
            }
            _ => pty::GenericPtyAdapter::capabilities(),
        }
    }

    fn create(
        &mut self,
        ctx: SessionContext,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        match ctx.agent_type.as_str() {
            "claude-code" | "claude" => {
                let mut cfg = self.claude_config.clone();
                if cfg.sandbox_policy.is_none() && self.sandbox_policy.enabled {
                    cfg.sandbox_policy = Some(self.sandbox_policy.clone());
                }
                claude::ClaudeAdapter::spawn(&ctx, cfg, event_tx)
            }
            "generic-pty" | "pty" => {
                let mut cfg = self.pty_config.clone();
                if cfg.sandbox_policy.is_none() && self.sandbox_policy.enabled {
                    cfg.sandbox_policy = Some(self.sandbox_policy.clone());
                }
                pty::GenericPtyAdapter::spawn(&ctx, cfg, event_tx)
            }
            "shell" | "bash" | "zsh" => {
                let mut shell_cfg = self.pty_config.clone();
                if shell_cfg.sandbox_policy.is_none() && self.sandbox_policy.enabled {
                    shell_cfg.sandbox_policy = Some(self.sandbox_policy.clone());
                }
                let user_shell = if ctx.agent_type == "bash" {
                    crate::platform::paths::find_executable_in_path("bash")
                        .into_iter()
                        .next()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| {
                            if cfg!(unix) {
                                "/bin/bash".to_string()
                            } else {
                                "bash".to_string()
                            }
                        })
                } else if ctx.agent_type == "zsh" {
                    crate::platform::paths::find_executable_in_path("zsh")
                        .into_iter()
                        .next()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| {
                            if cfg!(unix) {
                                "/bin/zsh".to_string()
                            } else {
                                "zsh".to_string()
                            }
                        })
                } else {
                    crate::platform::process::default_shell()
                };
                shell_cfg.program = user_shell.clone();
                if !ctx.task_description.is_empty()
                    && ctx.task_description != "shell"
                    && ctx.task_description != "Interactive Shell"
                {
                    shell_cfg.args = crate::platform::process::shell_command_args(
                        &user_shell,
                        &ctx.task_description,
                    );
                }
                pty::GenericPtyAdapter::spawn(&ctx, shell_cfg, event_tx)
            }
            "agy" | "antigravity" => {
                let mut agy_cfg = self.pty_config.clone();
                if agy_cfg.sandbox_policy.is_none() && self.sandbox_policy.enabled {
                    agy_cfg.sandbox_policy = Some(self.sandbox_policy.clone());
                }
                agy_cfg.program = resolve_real_antigravity_bin();
                tracing::info!(
                    "Launching agy for session {} with account_id={:?}, credential_ref={:?}",
                    ctx.session_id,
                    ctx.account_id,
                    ctx.credential_ref
                );
                agy_cfg.envs.extend(agy_account_env(&ctx)?);
                agy_cfg.env_remove.extend(
                    crate::agy_auth::AMBIENT_AUTH_ENV
                        .iter()
                        .map(|s| s.to_string()),
                );
                tracing::info!(
                    "Removed ambient auth env vars: {:?}",
                    crate::agy_auth::AMBIENT_AUTH_ENV
                );
                let launch_opts = crate::agy_launch::AgyLaunchOptions::from_agent_config(
                    ctx.agent_config.as_ref(),
                );
                if let Some(aid) = &ctx.account_id {
                    Self::ensure_agy_conversation(aid, &launch_opts)?;
                }
                agy_cfg.args.extend(launch_opts.args());
                if launch_opts.conversation_id.is_none() {
                    agy_cfg.args.extend(agy_task_args(&ctx.task_description));
                }
                pty::GenericPtyAdapter::spawn(&ctx, agy_cfg, event_tx).map_err(|e| {
                    crate::agy_auth::AgyAuthError::LaunchFailure {
                        label: ctx
                            .account_id
                            .as_ref()
                            .map(|a| a.0.clone())
                            .unwrap_or_default(),
                        reason: e.to_string(),
                    }
                    .into()
                })
            }
            "mock" => {
                if let Some(ref mut mock) = self.mock_factory {
                    mock.create(ctx, event_tx)
                } else {
                    let mut default_mock = mock::MockAdapterFactory::always(mock::default_script());
                    default_mock.create(ctx, event_tx)
                }
            }
            other => {
                // Fallback to Generic PTY with the given agent_type as command name
                warn!(
                    "Unknown agent_type '{}', falling back to Generic PTY",
                    other
                );
                let mut fallback_cfg = self.pty_config.clone();
                if fallback_cfg.sandbox_policy.is_none() && self.sandbox_policy.enabled {
                    fallback_cfg.sandbox_policy = Some(self.sandbox_policy.clone());
                }
                fallback_cfg.program = other.to_string();
                pty::GenericPtyAdapter::spawn(&ctx, fallback_cfg, event_tx)
            }
        }
    }
}

impl CompositeAdapterFactory {
    fn ensure_agy_conversation(
        aid: &Id,
        launch_opts: &crate::agy_launch::AgyLaunchOptions,
    ) -> Result<()> {
        if let Some(cid) = &launch_opts.conversation_id {
            crate::agy_discovery::import_conversation_to_profile(
                aid,
                cid,
                launch_opts.source_account_id.as_ref(),
                None,
                None,
                false,
            )?;
        }
        Ok(())
    }

    fn preflight_agy(ctx: &SessionContext) -> Result<()> {
        let (Some(aid), Some(cref)) = (&ctx.account_id, &ctx.credential_ref) else {
            return Err(crate::agy_auth::AgyAuthError::NoAccountSelected.into());
        };
        crate::agy_auth::validate_credential(cref, &aid.0)?;
        let launch_opts =
            crate::agy_launch::AgyLaunchOptions::from_agent_config(ctx.agent_config.as_ref());
        Self::ensure_agy_conversation(aid, &launch_opts)?;
        Ok(())
    }

    fn preflight_claude(ctx: &SessionContext) -> Result<()> {
        if let Some(ref aid) = ctx.account_id {
            crate::claude_auth::profile_dir(aid)?;
        }
        if ctx.account_id.is_some() || ctx.credential_ref.is_some() {
            let label = ctx
                .account_id
                .as_ref()
                .map(|id| id.0.as_str())
                .unwrap_or("claude");
            crate::claude_auth::validate_credential(ctx.credential_ref.as_deref(), label)?;
        }
        Ok(())
    }
}

/// Environment for an `agy` process: the selected account's isolated profile.
/// There is deliberately no path that launches `agy` without an account.
fn agy_account_env(ctx: &SessionContext) -> Result<std::collections::HashMap<String, String>> {
    let (Some(aid), Some(cref)) = (&ctx.account_id, &ctx.credential_ref) else {
        return Err(crate::agy_auth::AgyAuthError::NoAccountSelected.into());
    };
    Ok(crate::agy_auth::prepare_profile(aid, cref)?)
}

/// Arguments derived from the session task. Interactive sessions start a plain
/// `agy` terminal; only a real, explicit task becomes an initial prompt.
pub fn agy_task_args(task_description: &str) -> Vec<String> {
    let t = task_description.trim();
    if t.is_empty() || t.starts_with("[interactive]") {
        vec![]
    } else {
        vec!["-i".to_string(), t.to_string()]
    }
}

/// Helper to resolve the real Antigravity binary on disk without self-recursion.
pub fn resolve_real_antigravity_bin() -> String {
    if let Ok(bin) = std::env::var("ANTIGRAVITY_BIN").or_else(|_| std::env::var("AGY_BIN")) {
        if !bin.trim().is_empty() {
            return bin;
        }
    }

    let home = crate::platform::paths::home_dir();
    let bin_names: &[&str] = if cfg!(windows) {
        &["agy.exe", "agy.cmd", "agy.bat", "agy"]
    } else {
        &["agy"]
    };
    for name in bin_names {
        let p1 = home.join(".local").join("bin").join(name);
        if p1.is_file() {
            return p1.to_string_lossy().to_string();
        }
        let p2 = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("bin")
            .join(name);
        if p2.is_file() {
            return p2.to_string_lossy().to_string();
        }
    }

    #[cfg(windows)]
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let base = std::path::PathBuf::from(local_appdata);
        for rel in [
            "Programs\\antigravity\\agy.exe",
            "antigravity\\agy.exe",
            "Programs\\Antigravity\\agy.exe",
        ] {
            let p = base.join(rel);
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
    }

    if let Some(found) = crate::platform::paths::find_executable_in_path("agy")
        .into_iter()
        .next()
    {
        return found.to_string_lossy().to_string();
    }

    "agy".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AgentCommand;

    #[test]
    fn send_command_errors_when_unconfigured_full_or_closed() {
        let mut no_tx = AdapterHandle::new(Box::new(()));
        assert!(no_tx.send_command(AgentCommand::Pause).is_err());

        let (tx, mut rx) = mpsc::channel(1);
        let mut full_or_closed = AdapterHandle::with_cmd_tx(Box::new(()), tx);
        full_or_closed.send_command(AgentCommand::Pause).unwrap();
        // Queue capacity = 1 is now full
        let full_err = full_or_closed
            .send_command(AgentCommand::Resume)
            .unwrap_err();
        assert!(full_err.to_string().contains("full") || full_err.to_string().contains("enqueue"));

        // Drain and drop receiver -> closed error
        let _ = rx.try_recv().unwrap();
        drop(rx);
        assert!(full_or_closed.send_command(AgentCommand::Resume).is_err());
    }

    #[test]
    fn stop_enqueues_agent_stop_command() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut handle = AdapterHandle::with_cmd_tx(Box::new(()), tx);
        handle.stop();
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentCommand::Stop { reason: None }
        ));
    }
}
