use super::{CheckResult, Doctor};
use crate::platform::ipc::{ipc_endpoint_probe_exists, split_stream, IpcStream};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub async fn check_daemon(doctor: &Doctor, checks: &mut Vec<CheckResult>) {
    let socket_path = doctor.socket_path();

    if !ipc_endpoint_probe_exists(&socket_path) {
        checks.push(CheckResult::info(
            "daemon.status",
            "AgentControll daemon",
            format!(
                "Daemon is not currently running (endpoint not found at {})",
                socket_path.display()
            ),
        ));
        return;
    }

    // Attempt quick status probe with 500ms timeout
    let probe_result = tokio::time::timeout(Duration::from_millis(500), async {
        let stream = IpcStream::connect(&socket_path).await?;
        let (reader, mut writer) = split_stream(stream);
        let mut reader = BufReader::new(reader);

        let req = serde_json::json!({
            "v": 1,
            "id": "doctor-1",
            "cmd": "daemon.status",
            "params": {}
        });
        writer.write_all(req.to_string().as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;

        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let res: serde_json::Value = serde_json::from_str(&line)?;
        Ok::<serde_json::Value, anyhow::Error>(res)
    })
    .await;

    match probe_result {
        Ok(Ok(val)) => {
            if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                let err_code = val
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("UnknownError");
                let err_msg = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("daemon.status returned ok=false");
                checks.push(CheckResult::warn(
                    "daemon.status",
                    "AgentControll daemon",
                    format!(
                        "Daemon at {} returned error ({err_code}): {err_msg}",
                        socket_path.display()
                    ),
                    "Check daemon logs or restart agentcontrold.",
                ));
                return;
            }

            let result_obj = val.get("result").unwrap_or(&val);
            let version = result_obj.get("version").and_then(|v| v.as_str());
            let pid = result_obj.get("pid").and_then(|p| p.as_u64());
            let status = result_obj
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("running");

            let mut parts = Vec::new();
            if let Some(ver) = version {
                parts.push(format!("v{ver}"));
            }
            if let Some(p) = pid {
                parts.push(format!("pid {p}"));
            }
            if let Some(sessions) = result_obj.get("sessions").and_then(|s| s.as_u64()) {
                parts.push(format!("{sessions} active session(s)"));
            }
            if let Some(uptime) = result_obj.get("uptime_seconds").and_then(|u| u.as_u64()) {
                parts.push(format!("uptime {uptime}s"));
            }

            let summary = if parts.is_empty() {
                format!("Daemon {status}")
            } else {
                format!("Daemon {status} ({})", parts.join(", "))
            };

            checks.push(CheckResult::pass(
                "daemon.status",
                "AgentControll daemon",
                summary,
            ));
        }
        Ok(Err(e)) => {
            checks.push(CheckResult::warn(
                "daemon.status",
                "AgentControll daemon",
                format!("Socket exists at {} but daemon did not respond: {e}", socket_path.display()),
                "A stale socket may exist from an earlier daemon instance. The next launch will clean it up automatically.",
            ));
        }
        Err(_) => {
            checks.push(CheckResult::warn(
                "daemon.status",
                "AgentControll daemon",
                format!(
                    "Socket exists at {} but connection timed out",
                    socket_path.display()
                ),
                "Verify if a daemon process is hanging or if socket is stale.",
            ));
        }
    }
}
