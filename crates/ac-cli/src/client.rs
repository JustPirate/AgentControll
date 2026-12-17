//! Client for interacting with the Agent Control daemon over Unix domain socket.

use ac_core::{
    platform::ipc::{split_stream, IpcStream},
    types::{
        Account, AgentEvent, AgentSession, ApiRequest, ApiResponse, Id, Project, SubscriptionFilter,
    },
};
use anyhow::{Context, Result};
use serde_json::json;
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};
use tracing::debug;

/// Resolve the daemon socket path from CLI flag, `AC_SOCKET`, `AC_CONFIG`/`config.toml`,
/// or `Config::default().socket_path`, ignoring empty strings.
pub fn resolve_socket_path(cli_socket: Option<PathBuf>) -> Result<PathBuf> {
    let env_socket = std::env::var("AC_SOCKET").ok();
    let env_config = std::env::var("AC_CONFIG").ok();
    resolve_socket_path_from(cli_socket, env_socket.as_deref(), env_config.as_deref())
}

fn resolve_socket_path_from(
    cli_socket: Option<PathBuf>,
    env_socket: Option<&str>,
    env_config: Option<&str>,
) -> Result<PathBuf> {
    if let Some(p) = cli_socket.filter(|p| !p.as_os_str().is_empty()) {
        return Ok(p);
    }
    if let Some(s) = env_socket.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(s));
    }
    let config_path = env_config
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ac_core::platform::paths::config_dir().join("config.toml"));
    let cfg = ac_core::config::Config::load_if_exists(&config_path)?;
    Ok(cfg.socket_path)
}

fn build_daemon_spawn_command(
    candidate: &std::path::Path,
    socket_path: &std::path::Path,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(candidate);
    cmd.arg("--socket")
        .arg(socket_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdin(std::process::Stdio::null());
    ac_core::platform::process::configure_detached_daemon(&mut cmd);
    cmd
}

#[derive(Debug, Clone)]
pub struct DaemonClient {
    pub socket_path: PathBuf,
}

impl DaemonClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn default_client() -> Self {
        let path = resolve_socket_path(None)
            .unwrap_or_else(|_| ac_core::config::Config::default().socket_path);
        Self::new(path)
    }

    /// Check if the daemon is currently reachable.
    pub async fn is_running(&self) -> bool {
        IpcStream::connect(&self.socket_path).await.is_ok()
    }

    /// Ensure the daemon is running, attempting to start it in the background if not.
    pub async fn ensure_daemon_running(&self) -> Result<()> {
        if self.is_running().await {
            return Ok(());
        }

        // Attempt to find agentcontrold
        let daemon_bin_name = format!("agentcontrold{}", std::env::consts::EXE_SUFFIX);
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                candidates.push(parent.join(&daemon_bin_name));
            }
        }
        candidates.push(PathBuf::from(&daemon_bin_name));

        let mut spawned = false;
        for candidate in candidates {
            if candidate.is_file() || candidate.as_os_str() == daemon_bin_name.as_str() {
                debug!("Attempting to spawn daemon: {}", candidate.display());
                let mut cmd = build_daemon_spawn_command(&candidate, &self.socket_path);
                if let Ok(child) = cmd.spawn() {
                    std::mem::forget(child); // Let it run as an independent daemon process
                    spawned = true;
                    break;
                }
            }
        }

        if spawned {
            // Wait up to 3 seconds for the socket to become available
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if self.is_running().await {
                    return Ok(());
                }
            }
        }

        if !self.is_running().await {
            anyhow::bail!(
                "Cannot connect to Agent Control daemon at {}.\nPlease start the daemon using: agentcontrold",
                self.socket_path.display()
            );
        }

        Ok(())
    }

    /// Send a request and wait for a response.
    pub async fn send_command(&self, cmd: &str, params: serde_json::Value) -> Result<ApiResponse> {
        let stream = IpcStream::connect(&self.socket_path)
            .await
            .with_context(|| format!("connecting to daemon at {}", self.socket_path.display()))?;

        let (read_half, mut write_half) = split_stream(stream);
        let req = ApiRequest {
            v: 1,
            id: ulid::Ulid::new().to_string(),
            cmd: cmd.to_owned(),
            params,
        };

        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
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

    /// List all registered accounts.
    pub async fn list_accounts(&self) -> Result<Vec<Account>> {
        let resp = self.send_command("account.list", json!({})).await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to list accounts: {msg}");
        }
        let result = resp.result.unwrap_or(json!({}));
        let accounts: Vec<Account> =
            serde_json::from_value(result["accounts"].clone()).unwrap_or_default();
        Ok(accounts)
    }

    /// Register a new account.
    pub async fn register_account(
        &self,
        label: &str,
        provider: &str,
        agent_types: &[&str],
        credential_ref: &str,
        concurrency_cap: u8,
        tags: &[&str],
    ) -> Result<Id> {
        let resp = self
            .send_command(
                "account.register",
                json!({
                    "label": label,
                    "provider": provider,
                    "agent_types": agent_types,
                    "credential_ref": credential_ref,
                    "concurrency_cap": concurrency_cap,
                    "tags": tags,
                }),
            )
            .await?;

        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to register account: {msg}");
        }

        let aid = resp
            .result
            .and_then(|r| r["account_id"].as_str().map(Id::from))
            .context("Missing account_id in response")?;
        Ok(aid)
    }

    /// Remove an account by exact ID. Returns cleanup errors (empty on full success).
    pub async fn remove_account(&self, account_id: &Id) -> Result<Vec<String>> {
        let resp = self
            .send_command("account.remove", json!({ "account_id": account_id }))
            .await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("{msg}");
        }
        Ok(resp
            .result
            .and_then(|r| serde_json::from_value(r["cleanup_errors"].clone()).ok())
            .unwrap_or_default())
    }

    /// List all sessions.
    pub async fn list_sessions(&self) -> Result<Vec<AgentSession>> {
        let resp = self.send_command("session.list", json!({})).await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to list sessions: {msg}");
        }
        let result = resp.result.unwrap_or(json!({}));
        let sessions: Vec<AgentSession> =
            serde_json::from_value(result["sessions"].clone()).unwrap_or_default();
        Ok(sessions)
    }

    /// Get session details by ID.
    pub async fn get_session(&self, session_id: &Id) -> Result<Option<AgentSession>> {
        let resp = self
            .send_command("session.get", json!({ "session_id": session_id }))
            .await?;
        if !resp.ok {
            if let Some(ref err) = resp.error {
                if err.code == "NotFound" {
                    return Ok(None);
                }
            }
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to get session: {msg}");
        }
        let result = resp.result.context("Missing result in session.get")?;
        let session: AgentSession = serde_json::from_value(result)?;
        Ok(Some(session))
    }

    /// Create and immediately start a session.
    pub async fn create_and_start_session(
        &self,
        task_description: &str,
        agent_type: &str,
        project_id: Option<Id>,
        account_id: Option<Id>,
    ) -> Result<Id> {
        let resp = self
            .send_command(
                "session.create_and_start",
                json!({
                    "task_description": task_description,
                    "agent_type": agent_type,
                    "project_id": project_id,
                    "account_id": account_id,
                }),
            )
            .await?;

        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("{msg}");
        }

        let sid = resp
            .result
            .and_then(|r| r["session_id"].as_str().map(Id::from))
            .context("Missing session_id in create_and_start response")?;
        Ok(sid)
    }

    /// Pause a running session.
    pub async fn pause_session(&self, session_id: &Id) -> Result<()> {
        let resp = self
            .send_command("session.pause", json!({ "session_id": session_id }))
            .await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to pause session: {msg}");
        }
        Ok(())
    }

    /// Resume a paused session (or restart a stopped/crashed session).
    pub async fn resume_session(&self, session_id: &Id) -> Result<()> {
        let resp = self
            .send_command("session.resume", json!({ "session_id": session_id }))
            .await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to resume session: {msg}");
        }
        Ok(())
    }

    /// Discover conversations across host storage and account profiles.
    pub async fn list_conversations(
        &self,
    ) -> Result<Vec<ac_core::agy_discovery::DiscoveredConversation>> {
        let resp = self.send_command("conversation.list", json!({})).await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to list conversations: {msg}");
        }
        let list = resp
            .result
            .and_then(|r| r.get("conversations").cloned())
            .unwrap_or_else(|| json!([]));
        let convs = serde_json::from_value(list)?;
        Ok(convs)
    }

    /// Stop a session.
    pub async fn stop_session(&self, session_id: &Id, reason: Option<&str>) -> Result<()> {
        let resp = self
            .send_command(
                "session.stop",
                json!({ "session_id": session_id, "reason": reason }),
            )
            .await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to stop session: {msg}");
        }
        Ok(())
    }

    /// Remove/delete a session.
    pub async fn remove_session(&self, session_id: &Id) -> Result<()> {
        let resp = self
            .send_command("session.remove", json!({ "session_id": session_id }))
            .await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to remove session: {msg}");
        }
        Ok(())
    }

    /// Steer a running session by injecting a human instruction.
    pub async fn steer_session(&self, session_id: &Id, message: &str) -> Result<()> {
        let resp = self
            .send_command(
                "session.steer",
                json!({ "session_id": session_id, "message": message }),
            )
            .await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to steer session: {msg}");
        }
        Ok(())
    }

    /// Switch account for a session (using controlled hand-off).
    pub async fn switch_account(&self, session_id: &Id, target_account_id: &Id) -> Result<Id> {
        let resp = self
            .send_command(
                "session.switch_account",
                json!({
                    "session_id": session_id,
                    "target_account_id": target_account_id,
                }),
            )
            .await?;

        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("{msg}");
        }

        let sid = resp
            .result
            .and_then(|r| {
                r["active_session_id"]
                    .as_str()
                    .or_else(|| r["successor_session_id"].as_str())
                    .or_else(|| r["session_id"].as_str())
                    .map(Id::from)
            })
            .context("Missing successor session ID in switch_account response")?;
        Ok(sid)
    }

    /// List all registered projects.
    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        let resp = self.send_command("project.list", json!({})).await?;
        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to list projects: {msg}");
        }
        let result = resp.result.unwrap_or(json!({}));
        let projects: Vec<Project> =
            serde_json::from_value(result["projects"].clone()).unwrap_or_default();
        Ok(projects)
    }

    /// Register a new project.
    pub async fn register_project(
        &self,
        name: &str,
        repo_path: &str,
        default_agent_type: Option<&str>,
        default_account_tags: &[&str],
        workspace_policy: &str,
    ) -> Result<Id> {
        let resp = self
            .send_command(
                "project.register",
                json!({
                    "name": name,
                    "repo_path": repo_path,
                    "default_agent_type": default_agent_type,
                    "default_account_tags": default_account_tags,
                    "workspace_policy": workspace_policy,
                }),
            )
            .await?;

        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to register project: {msg}");
        }

        let pid = resp
            .result
            .and_then(|r| r["project_id"].as_str().map(Id::from))
            .context("Missing project_id in response")?;
        Ok(pid)
    }

    /// Query historical events for a session.
    pub async fn query_events(
        &self,
        session_id: &Id,
        limit: Option<u64>,
    ) -> Result<Vec<AgentEvent>> {
        let resp = self
            .send_command(
                "events.query",
                json!({ "session_id": session_id, "limit": limit }),
            )
            .await?;

        if !resp.ok {
            let msg = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to query events: {msg}");
        }

        let result = resp.result.unwrap_or(json!({}));
        let events: Vec<AgentEvent> =
            serde_json::from_value(result["events"].clone()).unwrap_or_default();
        Ok(events)
    }

    /// Subscribe to live events, optionally filtered by session ID.
    pub async fn subscribe_events(
        &self,
        session_id: Option<Id>,
    ) -> Result<mpsc::Receiver<AgentEvent>> {
        let stream = IpcStream::connect(&self.socket_path)
            .await
            .with_context(|| format!("connecting to daemon at {}", self.socket_path.display()))?;

        let (read_half, mut write_half) = split_stream(stream);
        let filter = SubscriptionFilter {
            session_id,
            ..Default::default()
        };

        let req = ApiRequest {
            v: 1,
            id: "sub-live".to_owned(),
            cmd: "events.subscribe".to_owned(),
            params: json!({ "filter": filter }),
        };

        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        write_half.write_all(line.as_bytes()).await?;

        let reader = BufReader::new(read_half);
        let mut lines = reader.lines();

        // Read and validate the initial ApiResponse acknowledgement line.
        let ack_line = loop {
            match lines.next_line().await? {
                Some(l) if l.trim().is_empty() => continue,
                Some(l) => break l,
                None => anyhow::bail!("Daemon closed connection before acknowledging subscription"),
            }
        };
        let ack: ApiResponse = serde_json::from_str(&ack_line)
            .context("Failed to parse subscription acknowledgement")?;
        if !ack.ok {
            let msg = ack
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "Unknown error".into());
            anyhow::bail!("Failed to subscribe to events: {msg}");
        }

        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let _write_half = write_half;
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                    let event_opt = val
                        .get("event")
                        .and_then(|ev| serde_json::from_value::<AgentEvent>(ev.clone()).ok())
                        .or_else(|| serde_json::from_value::<AgentEvent>(val).ok());
                    if let Some(event) = event_opt {
                        if tx.send(event).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ac_core::{
        platform::ipc::IpcListener,
        types::{ApiResponse, EventKind},
    };
    use tempfile::tempdir;

    #[tokio::test]
    async fn subscribe_events_skips_ack_and_unwraps_event_envelope() {
        let tmp = tempdir().unwrap();
        let sock = tmp.path().join("sub_test.sock");
        let mut listener = IpcListener::bind(&sock).unwrap();

        let expected_event = AgentEvent::new(
            EventKind::SessionCreated,
            Some(Id::from("01TESTSESSION")),
            json!({"task": "hello"}),
            "system",
        );
        let event_clone = expected_event.clone();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let (read_half, mut write_half) = split_stream(stream);
            let mut reader = BufReader::new(read_half).lines();
            let req_line = reader.next_line().await.unwrap().unwrap();
            let req: ApiRequest = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req.cmd, "events.subscribe");

            // Initial ack line + blank line + wrapped event line
            let ack = serde_json::to_string(&ApiResponse::ok(&req.id, json!({}))).unwrap();
            let wrapped = serde_json::to_string(&json!({
                "v": 1,
                "event": event_clone,
            }))
            .unwrap();
            write_half
                .write_all(format!("{ack}\n\n{wrapped}\n").as_bytes())
                .await
                .unwrap();
        });

        let client = DaemonClient::new(sock);
        let mut rx = client
            .subscribe_events(None)
            .await
            .expect("subscribe_events must succeed on ok ack");

        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("channel must receive unwrapped event");
        assert_eq!(received.id, expected_event.id);
        assert_eq!(received.kind, EventKind::SessionCreated);
        assert_eq!(received.session_id, Some(Id::from("01TESTSESSION")));

        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn subscribe_events_returns_error_when_ack_not_ok() {
        let tmp = tempdir().unwrap();
        let sock = tmp.path().join("sub_err.sock");
        let mut listener = IpcListener::bind(&sock).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let (read_half, mut write_half) = split_stream(stream);
            let mut reader = BufReader::new(read_half).lines();
            let req_line = reader.next_line().await.unwrap().unwrap();
            let req: ApiRequest = serde_json::from_str(&req_line).unwrap();

            let err_ack =
                serde_json::to_string(&ApiResponse::err(&req.id, "PermissionDenied", "denied"))
                    .unwrap();
            write_half
                .write_all(format!("{err_ack}\n").as_bytes())
                .await
                .unwrap();
        });

        let client = DaemonClient::new(sock);
        let err = client
            .subscribe_events(None)
            .await
            .expect_err("ok:false ack must fail subscribe_events");
        let msg = format!("{err:#}");
        assert!(msg.contains("denied"), "unexpected error: {msg}");

        server_task.await.unwrap();
    }

    #[test]
    fn build_daemon_spawn_command_passes_custom_socket() {
        let cmd = build_daemon_spawn_command(
            std::path::Path::new("/usr/local/bin/agentcontrold"),
            std::path::Path::new("/tmp/custom.sock"),
        );
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(args, vec!["--socket", "/tmp/custom.sock"]);
    }

    #[test]
    fn resolve_socket_path_ignores_empty_ac_socket_and_uses_config() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, "socket_path = \"/tmp/from-config.sock\"\n").unwrap();

        let resolved =
            resolve_socket_path_from(None, Some(""), Some(cfg_path.to_str().unwrap())).unwrap();
        assert_eq!(resolved, PathBuf::from("/tmp/from-config.sock"));

        let explicit = resolve_socket_path_from(
            Some(PathBuf::from("/tmp/from-cli.sock")),
            Some(""),
            Some(cfg_path.to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(explicit, PathBuf::from("/tmp/from-cli.sock"));
    }
}
