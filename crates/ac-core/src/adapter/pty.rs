//! Generic PTY adapter.
//!
//! Provides process spawning inside a pseudo-terminal (PTY), input/output
//! streaming, pattern-based event extraction (Confidence::Low), process lifecycle
//! detection (crash, exit, exit codes), and pause/resume/stop control.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use portable_pty::{NativePtySystem, PtySize, PtySystem};
use regex::Regex;
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};

use crate::adapter::AdapterHandle;
use crate::types::{
    AccountSwitchMode, AdapterEvent, AgentCommand, Confidence, ProviderCapabilities, SessionContext,
};

/// Kind of event that can be emitted when a regex pattern matches PTY output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyPatternKind {
    Ready,
    ApprovalRequested { tool_name: Option<String> },
    QuestionRaised,
    RateLimitSignal { back_off_secs: Option<u64> },
    QuotaExhausted { reason: Option<String> },
    Completed { summary: Option<String> },
}

/// A regex rule that triggers an `AdapterEvent` when matched against output.
#[derive(Debug, Clone)]
pub struct PtyPatternRule {
    pub pattern: Regex,
    pub kind: PtyPatternKind,
}

impl PtyPatternRule {
    pub fn new(pattern: &str, kind: PtyPatternKind) -> Result<Self> {
        let pattern = Regex::new(pattern).context("compiling regex pattern")?;
        Ok(Self { pattern, kind })
    }
}

/// Configuration for the Generic PTY adapter.
#[derive(Debug, Clone)]
pub struct PtyConfig {
    pub program: String,
    pub args: Vec<String>,
    pub envs: HashMap<String, String>,
    /// Inherited environment variables to remove from the child.
    pub env_remove: Vec<String>,
    pub patterns: Vec<PtyPatternRule>,
    /// Optional fallback host sandbox policy (overridden by `launch.sandbox_policy`).
    pub sandbox_policy: Option<crate::sandbox::SandboxPolicy>,
}

impl Default for PtyConfig {
    fn default() -> Self {
        Self {
            program: crate::platform::process::default_shell(),
            args: vec![],
            envs: HashMap::new(),
            env_remove: vec![],
            patterns: vec![],
            sandbox_policy: None,
        }
    }
}

impl PtyConfig {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: vec![],
            envs: HashMap::new(),
            env_remove: vec![],
            patterns: vec![],
            sandbox_policy: None,
        }
    }

    pub fn with_sandbox_policy(mut self, policy: crate::sandbox::SandboxPolicy) -> Self {
        self.sandbox_policy = Some(policy);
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
        for arg in args {
            self.args.push(arg.into());
        }
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.envs.insert(key.into(), val.into());
        self
    }

    pub fn with_pattern(mut self, pattern: &str, kind: PtyPatternKind) -> Result<Self> {
        self.patterns.push(PtyPatternRule::new(pattern, kind)?);
        Ok(self)
    }
}

/// Terminal queries a TUI may emit and wait on for a reply from the emulator.
/// Only the names are logged, never surrounding output.
const TERMINAL_QUERIES: &[(&[u8], &str)] = &[
    (b"\x1b[6n", "DSR cursor position"),
    (b"\x1b[c", "DA1"),
    (b"\x1b[>c", "DA2"),
    (b"\x1b[?u", "kitty keyboard flags"),
    (b"\x1b]10;?", "OSC 10 fg colour"),
    (b"\x1b]11;?", "OSC 11 bg colour"),
    (b"$p", "DECRQM"),
    (b"\x1b[18t", "XTWINOPS size"),
];

fn detect_terminal_queries(data: &[u8]) -> Vec<&'static str> {
    TERMINAL_QUERIES
        .iter()
        .filter(|(pat, _)| data.windows(pat.len()).any(|w| w == *pat))
        .map(|(_, name)| *name)
        .collect()
}

/// Decode a PTY read as UTF-8 without corrupting characters that straddle two
/// reads. An incomplete trailing sequence (at most 3 bytes) is carried into the
/// next read instead of becoming U+FFFD; genuinely invalid bytes are still
/// replaced. Everything else is emitted immediately, exactly as before.
pub(crate) fn decode_utf8_stream(carry: &mut Vec<u8>, data: &[u8]) -> String {
    carry.extend_from_slice(data);
    let mut out = String::with_capacity(carry.len());
    let mut rest: &[u8] = carry;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                rest = &[];
                break;
            }
            Err(e) => {
                let (valid, after) = rest.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                match e.error_len() {
                    Some(bad) => {
                        out.push(char::REPLACEMENT_CHARACTER);
                        rest = &after[bad..];
                    }
                    None => {
                        rest = after;
                        break;
                    }
                }
            }
        }
    }
    let tail = rest.to_vec();
    *carry = tail;
    out
}

/// Writes input to the PTY, logging only sizes, timing and failures.
fn write_pty(w: &Arc<Mutex<Box<dyn Write + Send>>>, bytes: &[u8], pid: Option<u32>) {
    let started = std::time::Instant::now();
    let res = match w.lock() {
        Ok(mut lock) => lock.write_all(bytes).and_then(|_| lock.flush()),
        Err(_) => Err(std::io::Error::other("PTY writer lock poisoned")),
    };
    match res {
        Ok(()) => debug!(
            "PTY stdin (pid={:?}): wrote {} byte(s) in {:?}{}",
            pid,
            bytes.len(),
            started.elapsed(),
            if bytes.ends_with(b"\r") || bytes.ends_with(b"\n") {
                " [ends with newline/CR]"
            } else {
                ""
            }
        ),
        Err(e) => warn!(
            "PTY stdin (pid={:?}): write of {} byte(s) failed: {e}",
            pid,
            bytes.len()
        ),
    }
}

/// Active Generic PTY adapter instance.
pub struct GenericPtyAdapter;

impl GenericPtyAdapter {
    /// Provider capabilities for Generic PTY.
    /// Changing accounts requires restarting the underlying CLI process.
    pub fn capabilities() -> ProviderCapabilities {
        ProviderCapabilities::new(
            AccountSwitchMode::RequiresRestart,
            false, // CLI process cannot resume session
            false, // CLI process cannot restore snapshot
        )
    }

    /// Spawns a process in a PTY and returns an `AdapterHandle`.
    pub fn spawn(
        ctx: &SessionContext,
        config: PtyConfig,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        // Enforce workspace isolation
        if let Some(ref ws) = ctx.workspace_path {
            let p = PathBuf::from(ws);
            if !p.exists() || !p.is_dir() {
                bail!(
                    "Workspace path does not exist or is not a directory: {}",
                    ws
                );
            }
        }

        let pty_system = NativePtySystem::default();
        let (rows, cols) = {
            let mut r = None;
            let mut c = None;
            if let Some(ref cfg) = ctx.agent_config {
                r = cfg
                    .get("initial_rows")
                    .or_else(|| cfg.get("pty_rows"))
                    .or_else(|| cfg.get("rows"))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u16);
                c = cfg
                    .get("initial_cols")
                    .or_else(|| cfg.get("pty_cols"))
                    .or_else(|| cfg.get("cols"))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u16);
            }
            (r.unwrap_or(24).max(1), c.unwrap_or(80).max(1))
        };
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("allocating PTY")?;

        let launch_opts =
            crate::agy_launch::AgyLaunchOptions::from_agent_config(ctx.agent_config.as_ref());
        let effective_policy = launch_opts
            .sandbox_policy
            .or_else(|| config.sandbox_policy.clone())
            .unwrap_or_default();

        let prepared = crate::sandbox::prepare_pty_command(
            &effective_policy,
            ctx,
            &config.program,
            &config.args,
        )?;
        let mut cmd = prepared.command;

        // Environment variables (strip ambient exclusions first, then apply explicit overrides)
        for k in &config.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &config.envs {
            cmd.env(k, v);
        }
        for (k, v) in &prepared.env_overrides {
            cmd.env(k, v);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .context("spawning PTY child process")?;
        drop(pair.slave); // Crucial: close slave in parent so master gets EOF on child exit

        let child_pid = child.process_id();
        let child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>> =
            Arc::new(Mutex::new(child));
        let child_cmd = child.clone();
        let child_guard = child.clone();
        debug!(
            "PTY spawned {} (pid={:?}, {} arg(s), cwd={:?}, 80x24, env overrides={:?})",
            config.program,
            child_pid,
            config.args.len(),
            ctx.workspace_path,
            config.envs.keys().collect::<Vec<_>>()
        );
        let reader = pair
            .master
            .try_clone_reader()
            .context("cloning PTY reader")?;
        let writer = pair.master.take_writer().context("taking PTY writer")?;
        let writer = Arc::new(Mutex::new(writer));
        let master: Arc<Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>> =
            Arc::new(Mutex::new(Some(pair.master)));

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<AgentCommand>(64);
        let event_tx_cmd = event_tx.clone();
        let writer_cmd = writer.clone();
        let master_cmd = master.clone();
        #[cfg(windows)]
        let master_for_guard = master.clone();

        // ── Command loop ──────────────────────────────────────────────────────
        let cmd_task = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    AgentCommand::Input { data } => {
                        let w = writer_cmd.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            write_pty(&w, data.as_bytes(), child_pid)
                        })
                        .await;
                    }
                    AgentCommand::Resize { rows, cols } => {
                        let m = master_cmd.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(lock) = m.lock() {
                                if let Some(ref pty_master) = *lock {
                                    let res = pty_master.resize(portable_pty::PtySize {
                                        rows,
                                        cols,
                                        pixel_width: 0,
                                        pixel_height: 0,
                                    });
                                    debug!(
                                        "PTY resize (pid={:?}) to {}x{}: {:?}",
                                        child_pid,
                                        cols,
                                        rows,
                                        res.err()
                                    );
                                }
                            }
                        })
                        .await;
                    }
                    AgentCommand::Respond { allow, response } => {
                        let text = if let Some(r) = response {
                            format!("{}\r\n", r)
                        } else if allow {
                            "y\r\n".to_string()
                        } else {
                            "n\r\n".to_string()
                        };
                        let w = writer_cmd.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            write_pty(&w, text.as_bytes(), child_pid)
                        })
                        .await;
                    }
                    AgentCommand::Steer { message } => {
                        let text = format!("{}\r\n", message);
                        let w = writer_cmd.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            write_pty(&w, text.as_bytes(), child_pid)
                        })
                        .await;
                    }
                    AgentCommand::Pause => {
                        if let Some(pid) = child_pid {
                            match crate::platform::process::pause_process(pid) {
                                Ok(
                                    crate::platform::process::ProcessSignalOutcome::Unsupported(
                                        msg,
                                    ),
                                ) => {
                                    warn!("PTY pause (pid={pid}): {msg}");
                                }
                                Err(e) => warn!("PTY pause (pid={pid}) failed: {e}"),
                                Ok(_) => {}
                            }
                        }
                        let _ = event_tx_cmd.send(AdapterEvent::Paused).await;
                    }
                    AgentCommand::Resume => {
                        if let Some(pid) = child_pid {
                            match crate::platform::process::resume_process(pid) {
                                Ok(
                                    crate::platform::process::ProcessSignalOutcome::Unsupported(
                                        msg,
                                    ),
                                ) => {
                                    warn!("PTY resume (pid={pid}): {msg}");
                                }
                                Err(e) => warn!("PTY resume (pid={pid}) failed: {e}"),
                                Ok(_) => {}
                            }
                        }
                        let _ = event_tx_cmd.send(AdapterEvent::Resumed).await;
                    }
                    AgentCommand::Stop { reason } => {
                        if let Some(ref r) = reason {
                            tracing::info!("PTY adapter stopping: {r}");
                        }
                        if let Some(pid) = child_pid {
                            let _ = crate::platform::process::terminate_process(pid);
                        }
                        let c = child_cmd.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Ok(mut guard) = c.lock() {
                                    let _ = guard.kill();
                                }
                            })
                            .await;
                        });
                        break;
                    }
                    AgentCommand::Snapshot => {
                        let _ = event_tx_cmd
                            .send(AdapterEvent::SnapshotProduced {
                                summary: "PTY session snapshot".into(),
                            })
                            .await;
                    }
                    AgentCommand::Start { .. } => {}
                    AgentCommand::SwitchAccount { .. } => {}
                }
            }
        });

        // ── Reader & lifecycle thread ─────────────────────────────────────────
        let patterns = config.patterns;
        let event_tx_reader = event_tx;
        let mut reader = reader;
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let dropped_for_guard = dropped_chunks.clone();
        #[cfg(windows)]
        let writer_dsr = writer.clone();
        let child_reader = child.clone();

        let reader_thread = std::thread::spawn(move || {
            // Emitted initially on successful launch
            let _ = event_tx_reader.blocking_send(AdapterEvent::Ready);

            // 8 KB buffer — large enough for typical AGY output bursts so we
            // do fewer send() calls per frame, vastly reducing the odds of the
            // channel filling up and causing back-pressure.
            let mut buf = [0u8; 8192];
            let mut line_buffer = String::new();
            let mut matched_offsets: Vec<usize> = vec![0; patterns.len()];
            let mut utf8_carry: Vec<u8> = Vec::new();
            let mut total_bytes: u64 = 0;
            let mut total_chunks: u64 = 0;
            let mut last_report = std::time::Instant::now();
            #[cfg(windows)]
            let mut conpty_dsr_replied = false;

            debug!("PTY reader thread started (pid={:?})", child_pid);

            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        // EOF reached
                        debug!(
                            "PTY reader EOF after {} bytes in {} chunks ({} dropped)",
                            total_bytes,
                            total_chunks,
                            dropped_chunks.load(Ordering::Relaxed)
                        );
                        break;
                    }
                    Ok(n) => {
                        total_bytes += n as u64;
                        total_chunks += 1;
                        trace!(
                            "PTY stdout (pid={:?}): chunk #{} of {} byte(s)",
                            child_pid,
                            total_chunks,
                            n
                        );
                        if last_report.elapsed() >= Duration::from_secs(2) {
                            debug!(
                                "PTY stdout (pid={:?}): {} bytes / {} chunks so far, {} dropped",
                                child_pid,
                                total_bytes,
                                total_chunks,
                                dropped_chunks.load(Ordering::Relaxed)
                            );
                            last_report = std::time::Instant::now();
                        }
                        let queries = detect_terminal_queries(&buf[..n]);
                        if !queries.is_empty() {
                            debug!(
                                "PTY stdout (pid={:?}): child sent terminal queries {:?}",
                                child_pid, queries
                            );
                        }
                        #[cfg(windows)]
                        if !conpty_dsr_replied && buf[..n].windows(4).any(|w| w == b"\x1b[6n") {
                            conpty_dsr_replied = true;
                            write_pty(&writer_dsr, b"\x1b[1;1R", child_pid);
                        }
                        let chunk = decode_utf8_stream(&mut utf8_carry, &buf[..n]);
                        if chunk.is_empty() {
                            continue;
                        }

                        // Non-blocking send: if the channel is full, drop
                        // the chunk rather than blocking this thread.
                        // Blocking here causes the PTY OS buffer to fill,
                        // which makes the child process (AGY) block on
                        // write(), appearing "stuck at Generating...".
                        match event_tx_reader.try_send(AdapterEvent::OutputChunk {
                            text: chunk.clone(),
                            confidence: Confidence::Low,
                        }) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                let n_dropped = dropped_chunks.fetch_add(1, Ordering::Relaxed) + 1;
                                if n_dropped == 1 || n_dropped.is_multiple_of(50) {
                                    warn!(
                                        "PTY output channel full — dropped {} chunk(s); \
                                         consumer may be too slow",
                                        n_dropped
                                    );
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                debug!("PTY event channel closed, reader exiting");
                                break;
                            }
                        }

                        line_buffer.push_str(&chunk);

                        // Pattern matching (scan from each rule's last match end so a single
                        // occurrence never re-fires on subsequent unrelated PTY chunks)
                        for (idx, rule) in patterns.iter().enumerate() {
                            let start = matched_offsets[idx].min(line_buffer.len());
                            let search_slice = if line_buffer.is_char_boundary(start) {
                                &line_buffer[start..]
                            } else {
                                ""
                            };
                            if let Some(captures) = rule.pattern.captures(search_slice) {
                                if let Some(m) = captures.get(0) {
                                    matched_offsets[idx] = start + m.end();
                                }
                                match &rule.kind {
                                    PtyPatternKind::Ready => {
                                        let _ = event_tx_reader.blocking_send(AdapterEvent::Ready);
                                    }
                                    PtyPatternKind::ApprovalRequested { tool_name } => {
                                        let tname =
                                            tool_name.clone().unwrap_or_else(|| "command".into());
                                        let prompt = captures
                                            .get(0)
                                            .map(|m| m.as_str().to_string())
                                            .unwrap_or_default();
                                        let _ = event_tx_reader.blocking_send(
                                            AdapterEvent::ApprovalRequested {
                                                tool_name: tname,
                                                prompt,
                                            },
                                        );
                                    }
                                    PtyPatternKind::QuestionRaised => {
                                        let prompt = captures
                                            .get(0)
                                            .map(|m| m.as_str().to_string())
                                            .unwrap_or_default();
                                        let _ = event_tx_reader
                                            .blocking_send(AdapterEvent::QuestionRaised { prompt });
                                    }
                                    PtyPatternKind::RateLimitSignal { back_off_secs } => {
                                        let _ = event_tx_reader.blocking_send(
                                            AdapterEvent::RateLimitSignal {
                                                back_off_secs: *back_off_secs,
                                            },
                                        );
                                    }
                                    PtyPatternKind::QuotaExhausted { reason } => {
                                        let matched =
                                            captures.get(0).map(|m| m.as_str().to_string());
                                        let _ = event_tx_reader.blocking_send(
                                            AdapterEvent::QuotaExhausted {
                                                reason: reason.clone().or(matched),
                                            },
                                        );
                                    }
                                    PtyPatternKind::Completed { summary } => {
                                        let _ = event_tx_reader.blocking_send(
                                            AdapterEvent::Completed {
                                                summary: summary.clone(),
                                            },
                                        );
                                    }
                                }
                            }
                        }

                        // Cap buffer to avoid unbounded growth
                        if line_buffer.len() > 16384 {
                            // Cut on a char boundary: AGY output is full of multi-byte
                            // glyphs, and splitting mid-char panics the reader thread.
                            let mut cut = line_buffer.len() - 8192;
                            while !line_buffer.is_char_boundary(cut) {
                                cut += 1;
                            }
                            let keep = line_buffer.split_off(cut);
                            line_buffer = keep;
                            for off in &mut matched_offsets {
                                *off = off.saturating_sub(cut);
                            }
                        }
                    }
                    Err(e) => {
                        debug!("PTY reader read error or EOF: {e}");
                        break;
                    }
                }
            }

            // Detect process exit status without holding the mutex across blocking wait
            trace!("PTY reader: waiting for child process exit");
            let wait_res = loop {
                let poll = {
                    let mut guard = child_reader.lock().unwrap_or_else(|e| e.into_inner());
                    guard.try_wait()
                };
                match poll {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) => break Err(e),
                }
            };
            match wait_res {
                Ok(status) if status.success() => {
                    let _ = event_tx_reader.blocking_send(AdapterEvent::Completed {
                        summary: Some("PTY process exited normally".into()),
                    });
                }
                Ok(status) => {
                    let code = status.exit_code();
                    let _ = event_tx_reader.blocking_send(AdapterEvent::Crashed {
                        exit_code: Some(code as i32),
                        reason: Some(format!("PTY process exited with status {}", code)),
                    });
                }
                Err(e) => {
                    let _ = event_tx_reader.blocking_send(AdapterEvent::Crashed {
                        exit_code: None,
                        reason: Some(format!("PTY process wait error: {e}")),
                    });
                }
            }
        });

        #[cfg(windows)]
        let watcher_stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        let _exit_watcher = {
            let stop = watcher_stop.clone();
            let child_w = child.clone();
            let master_w = master.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let exited = {
                        let mut guard = child_w.lock().unwrap_or_else(|e| e.into_inner());
                        matches!(guard.try_wait(), Ok(Some(_)) | Err(_))
                    };
                    if exited {
                        // Give ConPTY a brief moment to flush remaining output before closing master.
                        std::thread::sleep(Duration::from_millis(80));
                        let taken = master_w.lock().ok().and_then(|mut m| m.take());
                        drop(taken);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            })
        };

        // Drop guard that kills child and terminates threads
        let drop_guard = Box::new(PtyDropGuard {
            child: child_guard,
            cmd_task_abort: cmd_task.abort_handle(),
            _reader_join: Some(reader_thread),
            _dropped_chunks: dropped_for_guard,
            #[cfg(windows)]
            watcher_stop,
            #[cfg(windows)]
            master: master_for_guard,
        });

        Ok(AdapterHandle::with_cmd_tx(drop_guard, cmd_tx))
    }
}

struct PtyDropGuard {
    child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
    cmd_task_abort: tokio::task::AbortHandle,
    _reader_join: Option<std::thread::JoinHandle<()>>,
    _dropped_chunks: Arc<AtomicU64>,
    #[cfg(windows)]
    watcher_stop: Arc<AtomicBool>,
    #[cfg(windows)]
    master: Arc<Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>>,
}

impl Drop for PtyDropGuard {
    fn drop(&mut self) {
        let dropped = self._dropped_chunks.load(Ordering::Relaxed);
        if dropped > 0 {
            warn!(
                "PTY adapter teardown: {} output chunk(s) were dropped due to back-pressure",
                dropped
            );
        }
        #[cfg(windows)]
        self.watcher_stop.store(true, Ordering::Relaxed);
        self.cmd_task_abort.abort();
        if let Ok(mut guard) = self.child.lock() {
            let _ = guard.kill();
        }
        #[cfg(windows)]
        {
            let taken = self.master.lock().ok().and_then(|mut m| m.take());
            drop(taken);
        }
    }
}

/// Factory for creating Generic PTY adapters.
pub struct GenericPtyAdapterFactory {
    config: PtyConfig,
}

impl GenericPtyAdapterFactory {
    pub fn new(config: PtyConfig) -> Self {
        Self { config }
    }
}

impl crate::adapter::AdapterFactory for GenericPtyAdapterFactory {
    fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
        GenericPtyAdapter::capabilities()
    }

    fn create(
        &mut self,
        ctx: SessionContext,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> Result<AdapterHandle> {
        GenericPtyAdapter::spawn(&ctx, self.config.clone(), event_tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Id;

    #[test]
    fn utf8_split_across_reads_is_not_corrupted() {
        let text = "▄▀█ ⣾ ▸ ok";
        let bytes = text.as_bytes();
        for split in 0..=bytes.len() {
            let mut carry = Vec::new();
            let mut out = decode_utf8_stream(&mut carry, &bytes[..split]);
            out.push_str(&decode_utf8_stream(&mut carry, &bytes[split..]));
            assert_eq!(out, text, "split at {split}");
            assert!(carry.is_empty());
        }
        let mut carry = Vec::new();
        assert_eq!(decode_utf8_stream(&mut carry, b"a\xffb"), "a\u{FFFD}b");
    }

    #[tokio::test]
    async fn test_pty_process_startup_and_output() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "test task".into(), "generic-pty".into());

        let config = PtyConfig::new("echo").with_arg("hello from pty");
        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut got_ready = false;
        let mut got_output = false;
        let mut got_completed = false;

        let start = std::time::Instant::now();
        let timeout = if cfg!(windows) {
            Duration::from_secs(8)
        } else {
            Duration::from_secs(3)
        };
        while start.elapsed() < timeout {
            if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                match evt {
                    AdapterEvent::Ready => got_ready = true,
                    AdapterEvent::OutputChunk { text, confidence } => {
                        if text.contains("hello from pty") {
                            got_output = true;
                            assert_eq!(confidence, Confidence::Low);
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

        assert!(got_ready, "should receive Ready");
        assert!(got_output, "should receive OutputChunk");
        assert!(got_completed, "should receive Completed");
    }

    /// Regression: trimming the pattern buffer mid-UTF-8 char panicked the
    /// reader thread, freezing AGY output at "Generating...".
    #[tokio::test]
    async fn test_pty_reader_survives_multibyte_output_past_buffer_cap() {
        let (tx, mut rx) = mpsc::channel(65536);
        let ctx = SessionContext::new(Id::new(), "utf8 test".into(), "generic-pty".into());
        // 1 ASCII byte shifts the 3-byte glyphs off any fixed cut offset.
        let script = "printf x; i=0; while [ $i -lt 8000 ]; do printf '⣾'; i=$((i+1)); done; echo; echo AFTER_CAP_MARKER";
        let config = PtyConfig::new("sh").with_args(["-c", script]);
        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut out = String::new();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(30) && !out.contains("AFTER_CAP_MARKER") {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Some(AdapterEvent::OutputChunk { text, .. })) => out.push_str(&text),
                Ok(None) => break,
                _ => {}
            }
        }
        assert!(
            out.contains("AFTER_CAP_MARKER"),
            "reader stopped after {} bytes",
            out.len()
        );
    }

    #[tokio::test]
    async fn test_pty_crash_detection() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "crash test".into(), "generic-pty".into());

        let config = PtyConfig::new("sh").with_args(["-c", "exit 42"]);
        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut got_crashed = false;
        let start = std::time::Instant::now();
        let timeout = if cfg!(windows) {
            Duration::from_secs(8)
        } else {
            Duration::from_secs(3)
        };
        while start.elapsed() < timeout {
            if let Ok(Some(AdapterEvent::Crashed { exit_code, .. })) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                assert_eq!(exit_code, Some(42));
                got_crashed = true;
                break;
            }
        }
        assert!(got_crashed, "should receive Crashed event with status 42");
    }

    #[tokio::test]
    async fn test_pty_workspace_binding() {
        let temp_dir = tempfile::tempdir().unwrap();
        let ws_path = temp_dir.path().to_str().unwrap().to_string();

        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "ws test".into(), "generic-pty".into())
            .with_workspace(&ws_path);

        let config = PtyConfig::new("pwd");
        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut output_pwd = String::new();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                match evt {
                    AdapterEvent::OutputChunk { text, .. } => {
                        output_pwd.push_str(&text);
                    }
                    AdapterEvent::Completed { .. } => break,
                    _ => {}
                }
            }
        }
        assert!(
            output_pwd.contains(temp_dir.path().file_name().unwrap().to_str().unwrap()),
            "output ({output_pwd}) should contain workspace dir"
        );
    }

    #[tokio::test]
    async fn test_pty_workspace_nonexistent_fails() {
        let (tx, _rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "ws fail".into(), "generic-pty".into())
            .with_workspace("/nonexistent/directory/that/does/not/exist");

        let config = PtyConfig::new("ls");
        let res = GenericPtyAdapter::spawn(&ctx, config, tx);
        assert!(res.is_err(), "nonexistent workspace must fail spawn");
    }

    #[tokio::test]
    async fn test_pty_pattern_matching_approval_and_input() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "approval test".into(), "generic-pty".into());

        // A script that prints a prompt, reads response, then prints confirmed
        let config = PtyConfig::new("sh")
            .with_args([
                "-c",
                "printf 'Do you want to run bash? '; read ans; echo \"answer was $ans\"",
            ])
            .with_pattern(
                r"Do you want to run (\w+)\?",
                PtyPatternKind::ApprovalRequested {
                    tool_name: Some("bash".into()),
                },
            )
            .unwrap();

        let mut handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut got_approval_req = false;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(AdapterEvent::ApprovalRequested { tool_name, prompt })) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                assert_eq!(tool_name, "bash");
                assert!(prompt.contains("Do you want to run"));
                got_approval_req = true;
                // Send response
                handle
                    .send_command(AgentCommand::Respond {
                        allow: true,
                        response: Some("yes_sure".into()),
                    })
                    .unwrap();
                break;
            }
        }
        assert!(got_approval_req, "should match approval request pattern");

        // Now verify output contains the answer
        let mut got_answer = false;
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(AdapterEvent::OutputChunk { text, .. })) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                if text.contains("answer was yes_sure") {
                    got_answer = true;
                    break;
                }
            }
        }
        assert!(got_answer, "should receive response in output");
    }

    #[tokio::test]
    async fn test_pty_graceful_shutdown() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "shutdown test".into(), "generic-pty".into());

        // Process that sleeps for 60 seconds unless killed
        let config = PtyConfig::new("sleep").with_arg("60");
        let mut handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        // Wait for ready
        let first = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(matches!(first, Ok(Some(AdapterEvent::Ready))));

        // Issue Stop command
        handle
            .send_command(AgentCommand::Stop {
                reason: Some("graceful test stop".into()),
            })
            .unwrap();

        // Process should exit
        let mut exited = false;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                if matches!(
                    evt,
                    AdapterEvent::Completed { .. } | AdapterEvent::Crashed { .. }
                ) {
                    exited = true;
                    break;
                }
            }
        }
        assert!(exited, "process should terminate upon Stop command");
    }

    #[tokio::test]
    async fn test_pty_pause_and_resume() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "pause resume test".into(), "generic-pty".into());

        let config = PtyConfig::new("sh").with_args(["-c", "sleep 10"]);
        let mut handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let _ = rx.recv().await; // Ready

        handle.send_command(AgentCommand::Pause).unwrap();
        let paused_evt = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(matches!(paused_evt, Ok(Some(AdapterEvent::Paused))));

        handle.send_command(AgentCommand::Resume).unwrap();
        let resumed_evt = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(matches!(resumed_evt, Ok(Some(AdapterEvent::Resumed))));

        handle.stop();
    }

    #[tokio::test]
    async fn test_pty_stderr_capture() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "stderr test".into(), "generic-pty".into());

        let config = PtyConfig::new("sh").with_args(["-c", "echo 'error message on stderr' >&2"]);
        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut got_stderr = false;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(AdapterEvent::OutputChunk { text, .. })) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                if text.contains("error message on stderr") {
                    got_stderr = true;
                    break;
                }
            }
        }
        assert!(got_stderr, "stderr output should be captured by PTY");
    }

    #[tokio::test]
    async fn test_pty_pattern_question_and_rate_limit() {
        let (tx, mut rx) = mpsc::channel(32);
        let ctx = SessionContext::new(Id::new(), "pattern test".into(), "generic-pty".into());

        let config = PtyConfig::new("sh")
            .with_args([
                "-c",
                "echo 'Please choose target branch?'; sleep 0.05; echo 'Rate limit exceeded 429'",
            ])
            .with_pattern(
                r"Please choose target branch\?",
                PtyPatternKind::QuestionRaised,
            )
            .unwrap()
            .with_pattern(
                r"Rate limit exceeded",
                PtyPatternKind::RateLimitSignal {
                    back_off_secs: Some(30),
                },
            )
            .unwrap();

        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut got_question = false;
        let mut got_rate_limit = false;

        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                match evt {
                    AdapterEvent::QuestionRaised { prompt } => {
                        if prompt.contains("Please choose target branch") {
                            got_question = true;
                        }
                    }
                    AdapterEvent::RateLimitSignal {
                        back_off_secs: Some(30),
                    } => {
                        got_rate_limit = true;
                    }
                    _ => {}
                }
                if got_question && got_rate_limit {
                    break;
                }
            }
        }

        assert!(got_question, "should match question pattern");
        assert!(got_rate_limit, "should match rate limit pattern");
    }

    #[tokio::test]
    async fn test_pty_initial_dimensions_from_agent_config() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut ctx = SessionContext::new(Id::new(), "size test".into(), "generic-pty".into());
        ctx.agent_config = Some(serde_json::json!({
            "initial_rows": 42,
            "initial_cols": 133,
        }));

        let config = PtyConfig::new("stty").with_arg("size");
        let _handle = GenericPtyAdapter::spawn(&ctx, config, tx).unwrap();

        let mut output = String::new();
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(AdapterEvent::OutputChunk { text, .. })) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                output.push_str(&text);
                if output.contains("42 133") {
                    break;
                }
            }
        }
        assert!(
            output.contains("42 133"),
            "PTY should be spawned with 42 rows and 133 cols, got output: {:?}",
            output
        );
    }
}
