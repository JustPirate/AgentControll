//! Claude Code agent adapter.
//!
//! Supports both:
//! - **Structured mode** (preferred, high confidence): NDJSON streaming over stdio
//!   via `--output-format stream-json --input-format stream-json`.
//! - **PTY fallback mode** (mandatory, low confidence): pseudo-terminal execution
//!   using the `GenericPtyAdapter` configured with Claude CLI patterns.
//!
//! Enforces workspace isolation (sets `cwd` to `workspace_path`), credential
//! resolution via `credential_ref` without secret leakage, and bi-directional
//! translation between Claude events/commands and Agent Control types.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::adapter::pty::{GenericPtyAdapter, PtyConfig, PtyPatternKind};
use crate::adapter::AdapterHandle;
use crate::types::{
    AccountSwitchMode, AdapterEvent, AgentCommand, Confidence, ProviderCapabilities, SessionContext,
};

/// Operating mode for the Claude Code adapter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ClaudeMode {
    /// Structured mode with NDJSON communication (High confidence).
    #[default]
    Structured,
    /// Pseudo-terminal execution with regex pattern matching (Low confidence).
    Pty,
}

/// Configuration for the Claude Code adapter.
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    /// Path or command name for the Claude executable.
    pub executable: String,
    /// Arguments to pass to Claude Code.
    pub args: Vec<String>,
    /// Environment variables (e.g. non-secret settings).
    pub envs: HashMap<String, String>,
    /// Operating mode.
    pub mode: ClaudeMode,
    /// Optional fallback host sandbox policy (overridden by `launch.sandbox_policy`).
    pub sandbox_policy: Option<crate::sandbox::SandboxPolicy>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        let executable = std::env::var("CLAUDE_CODE_BIN").unwrap_or_else(|_| "claude".into());
        Self {
            executable,
            args: vec![
                "--output-format".into(),
                "stream-json".into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            envs: HashMap::new(),
            mode: ClaudeMode::Structured,
            sandbox_policy: None,
        }
    }
}

impl ClaudeConfig {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            args: vec![
                "--output-format".into(),
                "stream-json".into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            envs: HashMap::new(),
            mode: ClaudeMode::Structured,
            sandbox_policy: None,
        }
    }

    /// Construct configuration with custom arguments (useful for tests or wrapper scripts).
    pub fn custom(executable: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            executable: executable.into(),
            args,
            envs: HashMap::new(),
            mode: ClaudeMode::Structured,
            sandbox_policy: None,
        }
    }

    pub fn with_sandbox_policy(mut self, policy: crate::sandbox::SandboxPolicy) -> Self {
        self.sandbox_policy = Some(policy);
        self
    }

    pub fn with_mode(mut self, mode: ClaudeMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for a in args {
            self.args.push(a.into());
        }
        self
    }

    pub fn with_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.envs.insert(k.into(), v.into());
        self
    }
}

/// Parse a single line of Claude Code output into an `AdapterEvent`.
pub fn parse_claude_event(line: &str) -> Option<AdapterEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let event_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match event_type {
            "system" | "ready" => {
                let subtype = val.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
                if event_type == "ready" || subtype == "ready" || subtype == "init" {
                    Some(AdapterEvent::Ready)
                } else {
                    Some(AdapterEvent::OutputChunk {
                        text: format!("[system] {}", trimmed),
                        confidence: Confidence::High,
                    })
                }
            }
            "assistant" => {
                // Check for nested message.content array
                if let Some(content) = val
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                {
                    let texts: Vec<String> = content
                        .iter()
                        .filter_map(|block| {
                            if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                                block
                                    .get("text")
                                    .and_then(|t| t.as_str())
                                    .map(|s| s.to_string())
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !texts.is_empty() {
                        return Some(AdapterEvent::OutputChunk {
                            text: texts.join("\n"),
                            confidence: Confidence::High,
                        });
                    }
                }
                let text = val
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or(trimmed)
                    .to_string();
                Some(AdapterEvent::OutputChunk {
                    text,
                    confidence: Confidence::High,
                })
            }
            "content_block_delta" => {
                let text = val
                    .get("delta")
                    .and_then(|d| d.get("text"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();
                Some(AdapterEvent::OutputChunk {
                    text,
                    confidence: Confidence::High,
                })
            }
            "output" | "text" => {
                let text = val
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or(trimmed)
                    .to_string();
                Some(AdapterEvent::OutputChunk {
                    text,
                    confidence: Confidence::High,
                })
            }
            "progress" | "status" => {
                let text = val
                    .get("text")
                    .or_else(|| val.get("status"))
                    .and_then(|t| t.as_str())
                    .unwrap_or(trimmed)
                    .to_string();
                Some(AdapterEvent::OutputChunk {
                    text: format!("[progress] {}", text),
                    confidence: Confidence::High,
                })
            }
            "approval_requested" => {
                let tool_name = val
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let prompt = val
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or(trimmed)
                    .to_string();
                Some(AdapterEvent::ApprovalRequested { tool_name, prompt })
            }
            "tool_use" | "action" => {
                let tool_name = val
                    .get("name")
                    .or_else(|| val.get("tool"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let prompt = if let Some(input) = val.get("input").or_else(|| val.get("args")) {
                    format!("Run tool '{}' with input: {}", tool_name, input)
                } else {
                    format!("Run tool '{}'", tool_name)
                };
                Some(AdapterEvent::ApprovalRequested { tool_name, prompt })
            }
            "question" | "ask" => {
                let prompt = val
                    .get("prompt")
                    .or_else(|| val.get("question"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(trimmed)
                    .to_string();
                Some(AdapterEvent::QuestionRaised { prompt })
            }
            "rate_limit" => {
                let back_off_secs = val.get("back_off_secs").and_then(|v| v.as_u64());
                Some(AdapterEvent::RateLimitSignal { back_off_secs })
            }
            "quota_exhausted" => {
                let reason = val
                    .get("reason")
                    .or_else(|| val.get("message"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                Some(AdapterEvent::QuotaExhausted { reason })
            }
            "error" => {
                // Check if this error represents quota exhaustion or rate-limiting
                let err_type = val
                    .get("error")
                    .and_then(|e| e.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                let msg = val
                    .get("message")
                    .or_else(|| val.get("error").and_then(|e| e.get("message")))
                    .and_then(|m| m.as_str())
                    .unwrap_or(trimmed);
                let msg_lower = msg.to_ascii_lowercase();

                if err_type == "insufficient_quota"
                    || err_type == "quota_exhausted"
                    || msg_lower.contains("quota exhausted")
                    || msg_lower.contains("insufficient_quota")
                    || msg_lower.contains("credit balance is too low")
                    || msg_lower.contains("billing hard limit")
                {
                    Some(AdapterEvent::QuotaExhausted {
                        reason: Some(msg.to_string()),
                    })
                } else if err_type == "rate_limit_error"
                    || msg_lower.contains("429")
                    || msg_lower.contains("rate limit")
                {
                    let back_off_secs = val
                        .get("back_off_secs")
                        .and_then(|v| v.as_u64())
                        .or(Some(30));
                    Some(AdapterEvent::RateLimitSignal { back_off_secs })
                } else {
                    Some(AdapterEvent::OutputChunk {
                        text: format!("[error] {}", msg),
                        confidence: Confidence::High,
                    })
                }
            }
            "completed" | "result" => {
                let summary = val
                    .get("summary")
                    .or_else(|| val.get("result"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                Some(AdapterEvent::Completed { summary })
            }
            _ => {
                // Unknown JSON type - surface as High-confidence chunk
                Some(AdapterEvent::OutputChunk {
                    text: trimmed.to_string(),
                    confidence: Confidence::High,
                })
            }
        }
    } else {
        // Non-JSON output line - surface as Low-confidence chunk
        Some(AdapterEvent::OutputChunk {
            text: trimmed.to_string(),
            confidence: Confidence::Low,
        })
    }
}

/// Format an `AgentCommand` into Claude Code NDJSON format.
pub fn format_claude_command(cmd: &AgentCommand) -> Option<String> {
    match cmd {
        AgentCommand::Respond { allow, response } => {
            let json_obj = json!({
                "type": "response",
                "allow": allow,
                "response": response,
            });
            Some(format!("{}\n", json_obj))
        }
        AgentCommand::Steer { message } => {
            let json_obj = json!({
                "type": "steer",
                "message": message,
            });
            Some(format!("{}\n", json_obj))
        }
        AgentCommand::Stop { reason } => {
            let json_obj = json!({
                "type": "stop",
                "reason": reason,
            });
            Some(format!("{}\n", json_obj))
        }
        AgentCommand::Snapshot => {
            let json_obj = json!({
                "type": "snapshot",
            });
            Some(format!("{}\n", json_obj))
        }
        AgentCommand::Input { data } => {
            let json_obj = json!({
                "type": "user_input",
                "message": data,
            });
            Some(format!("{}\n", json_obj))
        }
        AgentCommand::Resize { .. }
        | AgentCommand::Pause
        | AgentCommand::Resume
        | AgentCommand::Start { .. }
        | AgentCommand::SwitchAccount { .. } => None,
    }
}

/// Claude Code adapter implementation.
pub struct ClaudeAdapter;

impl ClaudeAdapter {
    /// Provider capabilities for Claude Code.
    /// Switching accounts requires stopping the current process and restarting (session hand-off).
    pub fn capabilities() -> ProviderCapabilities {
        ProviderCapabilities::new(
            AccountSwitchMode::RequiresRestart,
            true, // supports session resume via task & branch
            true, // supports snapshot restore
        )
    }

    /// Spawns Claude Code inside the assigned workspace according to the configuration.
    pub fn spawn(
        ctx: &SessionContext,
        config: ClaudeConfig,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        // 1. Enforce workspace isolation
        if let Some(ref ws) = ctx.workspace_path {
            let p = PathBuf::from(ws);
            if !p.exists() || !p.is_dir() {
                bail!("Workspace directory does not exist: {}", ws);
            }
        }

        // 2. Dispatch by mode
        match config.mode {
            ClaudeMode::Pty => Self::spawn_pty(ctx, config, event_tx),
            ClaudeMode::Structured => Self::spawn_structured(ctx, config, event_tx),
        }
    }

    /// Spawns Claude Code in structured NDJSON mode.
    fn spawn_structured(
        ctx: &SessionContext,
        config: ClaudeConfig,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        let launch_opts =
            crate::agy_launch::AgyLaunchOptions::from_agent_config(ctx.agent_config.as_ref());
        let effective_policy = launch_opts
            .sandbox_policy
            .or_else(|| config.sandbox_policy.clone())
            .unwrap_or_default();

        // Prepare isolated per-account Claude profile BEFORE sandbox path resolution
        // so the profile directory and allowlisted shared links already exist.
        let mut profile_envs: HashMap<String, String> = HashMap::new();
        let mut env_remove: Vec<String> = Vec::new();
        if let Some(ref aid) = ctx.account_id {
            let prepared_profile =
                crate::claude_auth::prepare_claude_profile(aid, ctx.credential_ref.as_deref())?;
            profile_envs = prepared_profile.envs;
            env_remove = prepared_profile.env_remove;
        } else if let Some(ref cred_ref) = ctx.credential_ref {
            if let crate::claude_auth::ResolvedClaudeCredential::ApiKey(key) =
                crate::claude_auth::resolve_credential(Some(cred_ref), "claude")?
            {
                profile_envs.insert("ANTHROPIC_API_KEY".into(), key);
            }
        }

        let prepared_cmd = crate::sandbox::prepare_tokio_command(
            &effective_policy,
            ctx,
            &config.executable,
            &config.args,
        )?;
        let mut cmd = prepared_cmd.command;

        // Environment variables: base config -> strip ambient auth -> isolated profile -> sandbox overrides
        for (k, v) in &config.envs {
            cmd.env(k, v);
        }
        for k in &env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &profile_envs {
            cmd.env(k, v);
        }
        for (k, v) in &prepared_cmd.env_overrides {
            cmd.env(k, v);
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| {
            format!("failed to spawn Claude executable '{}'", config.executable)
        })?;

        let child_pid = child.id();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to take child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to take child stderr"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to take child stdin"))?;

        let stdin = tokio::sync::Mutex::new(stdin);
        let stdin = std::sync::Arc::new(stdin);

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<AgentCommand>(64);
        let (kill_tx, mut kill_rx) = tokio::sync::watch::channel(false);
        let kill_tx_cmd = kill_tx.clone();
        let event_tx_cmd = event_tx.clone();
        let stdin_cmd = stdin.clone();

        // ── Command loop ──────────────────────────────────────────────────────
        let cmd_task = tokio::spawn(async move {
            while let Some(command) = cmd_rx.recv().await {
                match &command {
                    AgentCommand::Pause => {
                        if let Some(pid) = child_pid {
                            match crate::platform::process::pause_process(pid) {
                                Ok(crate::platform::process::ProcessSignalOutcome::Applied) => {
                                    let _ = event_tx_cmd.send(AdapterEvent::Paused).await;
                                }
                                Ok(
                                    crate::platform::process::ProcessSignalOutcome::Unsupported(
                                        msg,
                                    ),
                                ) => {
                                    tracing::warn!("Claude pause (pid={pid}): {msg}");
                                }
                                Ok(crate::platform::process::ProcessSignalOutcome::NotFound) => {
                                    tracing::warn!("Claude pause skipped: process {pid} exited");
                                }
                                Err(e) => tracing::warn!("Claude pause (pid={pid}) failed: {e}"),
                            }
                        } else {
                            tracing::warn!("Claude pause skipped: child pid unavailable");
                        }
                    }
                    AgentCommand::Resume => {
                        if let Some(pid) = child_pid {
                            match crate::platform::process::resume_process(pid) {
                                Ok(crate::platform::process::ProcessSignalOutcome::Applied) => {
                                    let _ = event_tx_cmd.send(AdapterEvent::Resumed).await;
                                }
                                Ok(
                                    crate::platform::process::ProcessSignalOutcome::Unsupported(
                                        msg,
                                    ),
                                ) => {
                                    tracing::warn!("Claude resume (pid={pid}): {msg}");
                                }
                                Ok(crate::platform::process::ProcessSignalOutcome::NotFound) => {
                                    tracing::warn!("Claude resume skipped: process {pid} exited");
                                }
                                Err(e) => tracing::warn!("Claude resume (pid={pid}) failed: {e}"),
                            }
                        } else {
                            tracing::warn!("Claude resume skipped: child pid unavailable");
                        }
                    }
                    AgentCommand::Stop { reason } => {
                        if let Some(ref r) = reason {
                            tracing::debug!("Claude adapter stopping: {r}");
                        }
                        // Write stop command to stdin first
                        if let Some(line) = format_claude_command(&command) {
                            let mut lock = stdin_cmd.lock().await;
                            let _ = lock.write_all(line.as_bytes()).await;
                            let _ = lock.flush().await;
                        }
                        if let Some(pid) = child_pid {
                            let _ = crate::platform::process::terminate_process(pid);
                        }
                        let kill_tx_bg = kill_tx_cmd.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            let _ = kill_tx_bg.send(true);
                        });
                        break;
                    }
                    other => {
                        if let Some(line) = format_claude_command(other) {
                            let mut lock = stdin_cmd.lock().await;
                            let _ = lock.write_all(line.as_bytes()).await;
                            let _ = lock.flush().await;
                        }
                    }
                }
            }
        });

        // ── Stdout & stderr drain signals so exit monitor never drops final output ──
        let (stdout_done_tx, stdout_done_rx) = tokio::sync::oneshot::channel::<()>();
        let (stderr_done_tx, stderr_done_rx) = tokio::sync::oneshot::channel::<()>();

        // ── Stdout reader loop ────────────────────────────────────────────────
        let event_tx_stdout = event_tx.clone();
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            // Emit Ready immediately on successful startup
            let _ = event_tx_stdout.send(AdapterEvent::Ready).await;

            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(event) = parse_claude_event(&line) {
                    if event_tx_stdout.send(event).await.is_err() {
                        break;
                    }
                }
            }
            let _ = stdout_done_tx.send(());
        });

        // ── Stderr reader loop ────────────────────────────────────────────────
        let event_tx_stderr = event_tx.clone();
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let _ = event_tx_stderr
                        .send(AdapterEvent::OutputChunk {
                            text: format!("[stderr] {}", trimmed),
                            confidence: Confidence::High,
                        })
                        .await;
                }
            }
            let _ = stderr_done_tx.send(());
        });

        // ── Child process monitor task ────────────────────────────────────────
        let event_tx_wait = event_tx;
        let monitor_task = tokio::spawn(async move {
            let (status, was_killed) = tokio::select! {
                res = child.wait() => (res, false),
                _ = kill_rx.changed() => {
                    let _ = child.start_kill();
                    (child.wait().await, true)
                }
            };
            let drain_timeout = if was_killed {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(2)
            };
            let _ = tokio::time::timeout(drain_timeout, async {
                let _ = tokio::join!(stdout_done_rx, stderr_done_rx);
            })
            .await;
            match status {
                Ok(s) if s.success() => {
                    let _ = event_tx_wait
                        .send(AdapterEvent::Completed {
                            summary: Some("Claude completed successfully".into()),
                        })
                        .await;
                }
                Ok(s) => {
                    let code = s.code();
                    let _ = event_tx_wait
                        .send(AdapterEvent::Crashed {
                            exit_code: code,
                            reason: Some(format!("Claude process exited with code {:?}", code)),
                        })
                        .await;
                }
                Err(e) => {
                    let _ = event_tx_wait
                        .send(AdapterEvent::Crashed {
                            exit_code: None,
                            reason: Some(format!("Error waiting for Claude process: {e}")),
                        })
                        .await;
                }
            }
        });

        // Drop guard
        let drop_guard = Box::new(ClaudeDropGuard {
            kill_tx,
            cmd_task: cmd_task.abort_handle(),
            stdout_task: stdout_task.abort_handle(),
            stderr_task: stderr_task.abort_handle(),
            monitor_task: monitor_task.abort_handle(),
        });

        Ok(AdapterHandle::with_cmd_tx(drop_guard, cmd_tx))
    }

    /// Spawns Claude Code in PTY fallback mode.
    fn spawn_pty(
        ctx: &SessionContext,
        config: ClaudeConfig,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        let mut pty_config = PtyConfig::new(&config.executable)
            .with_args(config.args)
            .with_pattern(
                r"(?i)(Allow Claude to run|Do you want to run tool|Execute command:)\s*([^\n\r]+)",
                PtyPatternKind::ApprovalRequested {
                    tool_name: Some("tool".into()),
                },
            )?
            .with_pattern(r"(?i)(Claude asks:|\?\s*$)", PtyPatternKind::QuestionRaised)?
            .with_pattern(
                r"(?i)(quota exhausted|insufficient_quota|credit balance is too low|billing hard limit)",
                PtyPatternKind::QuotaExhausted { reason: None },
            )?
            .with_pattern(
                r"(?i)(rate limit exceeded|429 too many requests)",
                PtyPatternKind::RateLimitSignal {
                    back_off_secs: Some(30),
                },
            )?
            .with_pattern(
                r"(?i)(Task completed|Execution finished)",
                PtyPatternKind::Completed {
                    summary: Some("Claude finished in PTY mode".into()),
                },
            )?;

        for (k, v) in config.envs {
            pty_config = pty_config.with_env(k, v);
        }
        if let Some(policy) = config.sandbox_policy {
            pty_config = pty_config.with_sandbox_policy(policy);
        }
        if let Some(ref aid) = ctx.account_id {
            let prepared_profile =
                crate::claude_auth::prepare_claude_profile(aid, ctx.credential_ref.as_deref())?;
            apply_profile_to_pty_config(&mut pty_config, prepared_profile);
        } else if let Some(ref cred_ref) = ctx.credential_ref {
            if let crate::claude_auth::ResolvedClaudeCredential::ApiKey(key) =
                crate::claude_auth::resolve_credential(Some(cred_ref), "claude")?
            {
                pty_config.envs.insert("ANTHROPIC_API_KEY".into(), key);
            }
        }

        GenericPtyAdapter::spawn(ctx, pty_config, event_tx)
    }
}

fn apply_profile_to_pty_config(
    pty_config: &mut PtyConfig,
    prepared_profile: crate::claude_auth::PreparedClaudeProfile,
) {
    for k in &prepared_profile.env_remove {
        pty_config.envs.remove(k);
    }
    pty_config.env_remove.extend(prepared_profile.env_remove);
    pty_config.envs.extend(prepared_profile.envs);
}

struct ClaudeDropGuard {
    kill_tx: tokio::sync::watch::Sender<bool>,
    cmd_task: tokio::task::AbortHandle,
    stdout_task: tokio::task::AbortHandle,
    stderr_task: tokio::task::AbortHandle,
    monitor_task: tokio::task::AbortHandle,
}

impl Drop for ClaudeDropGuard {
    fn drop(&mut self) {
        self.cmd_task.abort();
        self.stdout_task.abort();
        self.stderr_task.abort();
        let _ = self.kill_tx.send(true);
        self.monitor_task.abort();
    }
}

/// Factory for creating Claude Code adapters.
#[derive(Default)]
pub struct ClaudeAdapterFactory {
    config: ClaudeConfig,
}

impl ClaudeAdapterFactory {
    pub fn new(config: ClaudeConfig) -> Self {
        Self { config }
    }
}

impl crate::adapter::AdapterFactory for ClaudeAdapterFactory {
    fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
        ClaudeAdapter::capabilities()
    }

    fn create(
        &mut self,
        ctx: SessionContext,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        ClaudeAdapter::spawn(&ctx, self.config.clone(), event_tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Id;

    #[test]
    fn test_claude_event_parsing_ready() {
        let evt = parse_claude_event(r#"{"type": "ready"}"#).unwrap();
        assert!(matches!(evt, AdapterEvent::Ready));

        let evt2 = parse_claude_event(r#"{"type": "system", "subtype": "init"}"#).unwrap();
        assert!(matches!(evt2, AdapterEvent::Ready));
    }

    #[test]
    fn test_claude_event_parsing_output() {
        let evt = parse_claude_event(r#"{"type": "output", "text": "Analyzing repo..."}"#).unwrap();
        if let AdapterEvent::OutputChunk { text, confidence } = evt {
            assert_eq!(text, "Analyzing repo...");
            assert_eq!(confidence, Confidence::High);
        } else {
            panic!("expected OutputChunk");
        }

        // Assistant with message.content
        let line = r#"{"type": "assistant", "message": {"content": [{"type": "text", "text": "Hello human"}]}}"#;
        let evt2 = parse_claude_event(line).unwrap();
        if let AdapterEvent::OutputChunk { text, confidence } = evt2 {
            assert_eq!(text, "Hello human");
            assert_eq!(confidence, Confidence::High);
        } else {
            panic!("expected OutputChunk");
        }
    }

    #[test]
    fn test_claude_event_parsing_progress() {
        let evt = parse_claude_event(r#"{"type": "progress", "text": "Running tests"}"#).unwrap();
        if let AdapterEvent::OutputChunk { text, confidence } = evt {
            assert!(text.contains("[progress] Running tests"));
            assert_eq!(confidence, Confidence::High);
        } else {
            panic!("expected OutputChunk");
        }
    }

    #[test]
    fn test_claude_event_parsing_question() {
        let evt = parse_claude_event(r#"{"type": "question", "prompt": "Which file?"}"#).unwrap();
        if let AdapterEvent::QuestionRaised { prompt } = evt {
            assert_eq!(prompt, "Which file?");
        } else {
            panic!("expected QuestionRaised");
        }
    }

    #[test]
    fn test_claude_event_parsing_approval() {
        let evt = parse_claude_event(
            r#"{"type": "approval_requested", "tool_name": "Bash", "prompt": "Run git status"}"#,
        )
        .unwrap();
        if let AdapterEvent::ApprovalRequested { tool_name, prompt } = evt {
            assert_eq!(tool_name, "Bash");
            assert_eq!(prompt, "Run git status");
        } else {
            panic!("expected ApprovalRequested");
        }

        // Action/tool_use format
        let evt2 = parse_claude_event(
            r#"{"type": "tool_use", "name": "Edit", "input": {"file": "a.rs"}}"#,
        )
        .unwrap();
        if let AdapterEvent::ApprovalRequested { tool_name, prompt } = evt2 {
            assert_eq!(tool_name, "Edit");
            assert!(prompt.contains("a.rs"));
        } else {
            panic!("expected ApprovalRequested");
        }
    }

    #[test]
    fn test_claude_event_parsing_rate_limit() {
        let evt = parse_claude_event(r#"{"type": "rate_limit", "back_off_secs": 45}"#).unwrap();
        if let AdapterEvent::RateLimitSignal { back_off_secs } = evt {
            assert_eq!(back_off_secs, Some(45));
        } else {
            panic!("expected RateLimitSignal");
        }

        // Error variant with rate limit
        let evt2 = parse_claude_event(
            r#"{"type": "error", "error": {"type": "rate_limit_error"}, "back_off_secs": 30}"#,
        )
        .unwrap();
        assert!(matches!(
            evt2,
            AdapterEvent::RateLimitSignal {
                back_off_secs: Some(30)
            }
        ));
    }

    #[test]
    fn test_claude_event_parsing_completed() {
        let evt =
            parse_claude_event(r#"{"type": "completed", "summary": "Done everything"}"#).unwrap();
        if let AdapterEvent::Completed { summary } = evt {
            assert_eq!(summary, Some("Done everything".into()));
        } else {
            panic!("expected Completed");
        }
    }

    #[test]
    fn test_claude_event_parsing_error() {
        let evt = parse_claude_event(r#"{"type": "error", "message": "Syntax error on line 5"}"#)
            .unwrap();
        if let AdapterEvent::OutputChunk { text, confidence } = evt {
            assert!(text.contains("[error] Syntax error"));
            assert_eq!(confidence, Confidence::High);
        } else {
            panic!("expected OutputChunk");
        }
    }

    #[test]
    fn test_claude_event_parsing_malformed_and_unknown() {
        // Plain text banner
        let evt = parse_claude_event("Welcome to Claude Code CLI").unwrap();
        if let AdapterEvent::OutputChunk { text, confidence } = evt {
            assert_eq!(text, "Welcome to Claude Code CLI");
            assert_eq!(confidence, Confidence::Low);
        } else {
            panic!("expected OutputChunk with Low confidence");
        }

        // Empty line
        assert!(parse_claude_event("   ").is_none());
    }

    #[test]
    fn test_claude_command_formatting() {
        let respond_allow = AgentCommand::Respond {
            allow: true,
            response: Some("looks good".into()),
        };
        let formatted = format_claude_command(&respond_allow).unwrap();
        assert!(formatted.contains("\"type\":\"response\""));
        assert!(formatted.contains("\"allow\":true"));
        assert!(formatted.contains("\"response\":\"looks good\""));

        let respond_deny = AgentCommand::Respond {
            allow: false,
            response: None,
        };
        let formatted2 = format_claude_command(&respond_deny).unwrap();
        assert!(formatted2.contains("\"allow\":false"));

        let steer = AgentCommand::Steer {
            message: "Refactor function x".into(),
        };
        let formatted3 = format_claude_command(&steer).unwrap();
        assert!(formatted3.contains("\"type\":\"steer\""));
        assert!(formatted3.contains("Refactor function x"));
    }

    #[tokio::test]
    async fn test_claude_adapter_spawn_and_lifecycle() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "claude test".into(), "claude-code".into());

        // Use sh to simulate Claude emitting structured NDJSON
        let script = r#"
printf '{"type": "ready"}\n'
printf '{"type": "output", "text": "Claude is working"}\n'
printf '{"type": "completed", "summary": "Finished task"}\n'
"#;
        let config = ClaudeConfig::custom("sh", vec!["-c".to_string(), script.to_string()]);

        let _handle = ClaudeAdapter::spawn(&ctx, config, tx).unwrap();

        let mut got_ready = false;
        let mut got_output = false;
        let mut got_completed = false;

        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                match evt {
                    AdapterEvent::Ready => got_ready = true,
                    AdapterEvent::OutputChunk { text, .. } => {
                        if text.contains("Claude is working") {
                            got_output = true;
                        }
                    }
                    AdapterEvent::Completed { .. } => {
                        got_completed = true;
                        break;
                    }
                    _ => {}
                }
            }
        }

        assert!(got_ready, "should emit Ready");
        assert!(got_output, "should emit OutputChunk");
        assert!(got_completed, "should emit Completed");
    }

    #[tokio::test]
    async fn test_claude_workspace_isolation() {
        let temp_dir = tempfile::tempdir().unwrap();
        let ws_path = temp_dir.path().to_str().unwrap().to_string();

        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "ws isolation".into(), "claude-code".into())
            .with_workspace(&ws_path);

        let script = "pwd";
        let config = ClaudeConfig::custom("sh", vec!["-c".to_string(), script.to_string()]);

        let _handle = ClaudeAdapter::spawn(&ctx, config, tx).unwrap();

        let mut pwd_output = String::new();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                match evt {
                    AdapterEvent::OutputChunk { text, .. } => {
                        pwd_output.push_str(&text);
                    }
                    AdapterEvent::Completed { .. } => {
                        break;
                    }
                    _ => {}
                }
            }
        }

        assert!(
            pwd_output.contains(temp_dir.path().file_name().unwrap().to_str().unwrap()),
            "Claude must execute inside workspace directory"
        );
    }

    #[test]
    fn pty_profile_strips_ambient_keys_from_config_envs() {
        let mut pty_config = PtyConfig::new("claude")
            .with_env("ANTHROPIC_API_KEY", "sk-config-bleed")
            .with_env("ANTHROPIC_AUTH_TOKEN", "auth-bleed")
            .with_env("CLAUDE_CODE_OAUTH_TOKEN", "oauth-bleed")
            .with_env("CLAUDE_CONFIG_DIR", "/tmp/host-claude")
            .with_env("CUSTOM_SAFE_VAR", "keep-me");

        let mut profile_envs = HashMap::new();
        profile_envs.insert("HOME".into(), "/tmp/prof".into());
        profile_envs.insert("CLAUDE_CONFIG_DIR".into(), "/tmp/prof/.claude".into());

        let prepared = crate::claude_auth::PreparedClaudeProfile {
            profile_dir: PathBuf::from("/tmp/prof"),
            claude_config_dir: PathBuf::from("/tmp/prof/.claude"),
            envs: profile_envs,
            env_remove: crate::claude_auth::AMBIENT_AUTH_ENV
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };

        apply_profile_to_pty_config(&mut pty_config, prepared);

        assert!(!pty_config.envs.contains_key("ANTHROPIC_API_KEY"));
        assert!(!pty_config.envs.contains_key("ANTHROPIC_AUTH_TOKEN"));
        assert!(!pty_config.envs.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert_eq!(
            pty_config.envs.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/tmp/prof/.claude")
        );
        assert_eq!(
            pty_config.envs.get("CUSTOM_SAFE_VAR").map(String::as_str),
            Some("keep-me")
        );
    }
}
