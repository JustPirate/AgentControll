//! Desktop Notifications & Webhook Alerts.
//!
//! Subscribes to `AgentEvent` broadcasts independently from `SessionManager`,
//! maps high-priority events (`HumanInterventionRequired`, `SessionCrashed`,
//! `QuotaExhausted`), applies per-(kind, target) cooldown deduplication,
//! triggers OS-native desktop notifications (`notify-send` / `osascript` /
//! `powershell.exe`), and dispatches signed JSON/Slack/Discord webhooks.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Semaphore};
use tracing::{debug, warn};

use crate::types::{AgentEvent, EventKind, Id};

/// High-level alert categories exposed to notification & webhook configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationEventKind {
    HumanInterventionRequired,
    SessionCrashed,
    QuotaExhausted,
}

impl NotificationEventKind {
    pub fn all() -> Vec<Self> {
        vec![
            Self::HumanInterventionRequired,
            Self::SessionCrashed,
            Self::QuotaExhausted,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::HumanInterventionRequired => "Human Intervention Required",
            Self::SessionCrashed => "Session Crashed",
            Self::QuotaExhausted => "Quota Exhausted",
        }
    }
}

impl fmt::Display for NotificationEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HumanInterventionRequired => write!(f, "human_intervention_required"),
            Self::SessionCrashed => write!(f, "session_crashed"),
            Self::QuotaExhausted => write!(f, "quota_exhausted"),
        }
    }
}

/// Outbound webhook payload format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookFormat {
    #[default]
    GenericJson,
    Slack,
    Discord,
}

/// Configuration for one outbound webhook target.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookConfig {
    pub name: String,
    pub url: String,
    pub format: WebhookFormat,
    pub events: Vec<NotificationEventKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub timeout_ms: u64,
    pub enabled: bool,
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("format", &self.format)
            .field("events", &self.events)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .field("timeout_ms", &self.timeout_ms)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            format: WebhookFormat::GenericJson,
            events: NotificationEventKind::all(),
            secret: None,
            timeout_ms: 5000,
            enabled: true,
        }
    }
}

/// Notification & webhook settings stored under `[notifications]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    pub desktop_enabled: bool,
    pub events: Vec<NotificationEventKind>,
    pub cooldown_secs: u64,
    pub webhooks: Vec<WebhookConfig>,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            desktop_enabled: true,
            events: NotificationEventKind::all(),
            cooldown_secs: 10,
            webhooks: Vec::new(),
        }
    }
}

/// Safe, secret-free notification payload derived from an `AgentEvent` or test call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationPayload {
    pub event_kind: NotificationEventKind,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<Id>,
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub details: serde_json::Value,
}

impl NotificationPayload {
    /// Target identifier used for cooldown deduplication (`session_id` -> `account_id` -> `"global"`).
    pub fn cooldown_target(&self) -> String {
        self.session_id
            .as_ref()
            .map(|id| id.0.clone())
            .or_else(|| self.account_id.as_ref().map(|id| id.0.clone()))
            .unwrap_or_else(|| "global".to_string())
    }
}

/// Map a core `AgentEvent` to a `NotificationPayload`, if it represents an alertable condition.
pub fn map_agent_event(event: &AgentEvent) -> Option<NotificationPayload> {
    let account_id = event
        .payload
        .get("account_id")
        .and_then(|v| v.as_str())
        .map(Id::from);

    match event.kind {
        EventKind::ApprovalRequested if event.triggered_by != "policy" => {
            let tool = event
                .payload
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            let prompt = event
                .payload
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or("Action requires human approval");
            let sid_label = event
                .session_id
                .as_ref()
                .map(|s| s.0.as_str())
                .unwrap_or("unknown");
            Some(NotificationPayload {
                event_kind: NotificationEventKind::HumanInterventionRequired,
                title: format!("Approval Required ({tool})"),
                body: format!("Session {sid_label}: {prompt}"),
                session_id: event.session_id.clone(),
                account_id,
                event_id: Some(event.id.clone()),
                timestamp: event.timestamp,
                details: serde_json::json!({
                    "kind": "approval_requested",
                    "tool_name": tool,
                    "prompt": prompt,
                }),
            })
        }
        EventKind::AgentQuestion => {
            let prompt = event
                .payload
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or("Agent raised a question");
            let sid_label = event
                .session_id
                .as_ref()
                .map(|s| s.0.as_str())
                .unwrap_or("unknown");
            Some(NotificationPayload {
                event_kind: NotificationEventKind::HumanInterventionRequired,
                title: "Agent Question".to_string(),
                body: format!("Session {sid_label}: {prompt}"),
                session_id: event.session_id.clone(),
                account_id,
                event_id: Some(event.id.clone()),
                timestamp: event.timestamp,
                details: serde_json::json!({
                    "kind": "agent_question",
                    "prompt": prompt,
                }),
            })
        }
        EventKind::SessionCrashed => {
            let exit_code = event.payload.get("exit_code").and_then(|v| v.as_i64());
            let reason = event
                .payload
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("Process exited unexpectedly");
            let sid_label = event
                .session_id
                .as_ref()
                .map(|s| s.0.as_str())
                .unwrap_or("unknown");
            Some(NotificationPayload {
                event_kind: NotificationEventKind::SessionCrashed,
                title: format!("Session Crashed ({sid_label})"),
                body: reason.to_string(),
                session_id: event.session_id.clone(),
                account_id,
                event_id: Some(event.id.clone()),
                timestamp: event.timestamp,
                details: serde_json::json!({
                    "kind": "session_crashed",
                    "exit_code": exit_code,
                    "reason": reason,
                }),
            })
        }
        EventKind::AccountExhausted => {
            let reason = event
                .payload
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("Account quota exhausted");
            let target_label = account_id
                .as_ref()
                .map(|a| a.0.as_str())
                .or_else(|| event.session_id.as_ref().map(|s| s.0.as_str()))
                .unwrap_or("unknown");
            Some(NotificationPayload {
                event_kind: NotificationEventKind::QuotaExhausted,
                title: format!("Quota Exhausted ({target_label})"),
                body: reason.to_string(),
                session_id: event.session_id.clone(),
                account_id,
                event_id: Some(event.id.clone()),
                timestamp: event.timestamp,
                details: serde_json::json!({
                    "kind": "account_exhausted",
                    "reason": reason,
                }),
            })
        }
        _ => None,
    }
}

/// Abstract desktop notification sink so tests can swap in a deterministic mock.
pub trait DesktopNotifier: Send + Sync {
    fn notify<'a>(
        &'a self,
        title: &'a str,
        body: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

/// OS-native desktop notifier (`notify-send` on Linux, `osascript` on macOS, Toast on Windows).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsDesktopNotifier;

impl DesktopNotifier for OsDesktopNotifier {
    fn notify<'a>(
        &'a self,
        title: &'a str,
        body: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { send_os_desktop_notification(title, body).await })
    }
}

async fn send_os_desktop_notification(title: &str, body: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let fut = tokio::process::Command::new("notify-send")
            .arg("--app-name=AgentControll")
            .arg("--")
            .arg(title)
            .arg(body)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output();
        let output = tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .context("notify-send timed out")?
            .context("executing notify-send")?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("notify-send failed ({}): {}", output.status, err.trim());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let script = "on run argv\n  display notification (item 2 of argv) with title (item 1 of argv)\nend run";
        let fut = tokio::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .arg("--")
            .arg(title)
            .arg(body)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output();
        let output = tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .context("osascript timed out")?
            .context("executing osascript")?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("osascript failed ({}): {}", output.status, err.trim());
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let ps_script = concat!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;",
            "[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;",
            "$xml = New-Object Windows.Data.Xml.Dom.XmlDocument;",
            "$t = [System.Security.SecurityElement]::Escape($env:AC_NOTIFY_TITLE);",
            "$b = [System.Security.SecurityElement]::Escape($env:AC_NOTIFY_BODY);",
            "$xml.LoadXml(\"<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>\");",
            "$toast = [Windows.UI.Notifications.ToastNotification]::new($xml);",
            "[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('AgentControll').Show($toast);"
        );
        let fut = tokio::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
            .env("AC_NOTIFY_TITLE", title)
            .env("AC_NOTIFY_BODY", body)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output();
        let output = tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .context("powershell toast timed out")?
            .context("executing powershell toast")?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "powershell toast failed ({}): {}",
                output.status,
                err.trim()
            );
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (title, body);
        Ok(())
    }
}

/// Result summary from dispatching one notification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchReport {
    pub matched: bool,
    pub deduplicated: bool,
    pub desktop_sent: bool,
    pub webhooks_sent: usize,
    pub webhooks_failed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Format webhook body JSON according to `WebhookFormat`.
pub fn format_webhook_body(
    format: WebhookFormat,
    payload: &NotificationPayload,
) -> serde_json::Value {
    match format {
        WebhookFormat::GenericJson => serde_json::to_value(payload).unwrap_or_else(|_| {
            serde_json::json!({
                "event_kind": payload.event_kind,
                "title": payload.title,
                "body": payload.body,
            })
        }),
        WebhookFormat::Slack => serde_json::json!({
            "text": format!("*[AgentControll]* {}\n{}", payload.title, payload.body),
        }),
        WebhookFormat::Discord => serde_json::json!({
            "content": format!("**[AgentControll]** {}\n{}", payload.title, payload.body),
        }),
    }
}

/// Compute RFC 2104 HMAC-SHA256 digest using `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;

    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let result = outer.finalize();

    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Format `X-AgentControll-Signature` header value (`sha256=<lowercase hex>`).
pub fn sign_webhook_payload(secret: &str, body: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), body);
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256=");
    for b in mac {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    hex
}

/// Background dispatcher subscribing to `AgentEvent` broadcasts and routing alerts
/// to desktop notifiers and configured webhooks.
pub struct NotificationDispatcher {
    config: NotificationConfig,
    notifier: Arc<dyn DesktopNotifier>,
    http: reqwest::Client,
    cooldowns: Mutex<HashMap<(NotificationEventKind, String), Instant>>,
}

impl NotificationDispatcher {
    pub fn new(config: NotificationConfig) -> Self {
        Self::with_notifier(config, Arc::new(OsDesktopNotifier))
    }

    pub fn with_notifier(config: NotificationConfig, notifier: Arc<dyn DesktopNotifier>) -> Self {
        let http = reqwest::Client::builder()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            notifier,
            http,
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    /// Run the background notification subscriber loop until the broadcast channel closes.
    /// High-frequency non-notifiable events (e.g. `AgentOutputReceived`) are discarded synchronously
    /// before spawning, and active notification deliveries are bounded.
    pub async fn run(self: Arc<Self>, mut rx: broadcast::Receiver<AgentEvent>) {
        const MAX_CONCURRENT_DELIVERIES: usize = 8;
        debug!("NotificationDispatcher started");
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES));
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let Some(payload) = self.prepare_notifiable_payload(&event) else {
                        continue;
                    };
                    if !self.config.events.is_empty()
                        && !self.config.events.contains(&payload.event_kind)
                    {
                        continue;
                    }
                    let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                        break;
                    };
                    let dispatcher = Arc::clone(&self);
                    tokio::spawn(async move {
                        let _permit = permit;
                        if !dispatcher.is_in_cooldown(&payload) {
                            let _ = dispatcher.deliver_payload(&payload, true).await;
                        }
                    });
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("NotificationDispatcher lagged by {n} events");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    debug!("NotificationDispatcher channel closed, exiting");
                    break;
                }
            }
        }
    }

    fn prepare_notifiable_payload(&self, event: &AgentEvent) -> Option<NotificationPayload> {
        map_agent_event(event)
    }

    /// Map, filter, deduplicate, and deliver a single `AgentEvent`.
    pub async fn dispatch_event(&self, event: &AgentEvent) -> DispatchReport {
        let Some(payload) = self.prepare_notifiable_payload(event) else {
            return DispatchReport::default();
        };

        if !self.config.events.is_empty() && !self.config.events.contains(&payload.event_kind) {
            return DispatchReport {
                matched: true,
                ..Default::default()
            };
        }

        if self.is_in_cooldown(&payload) {
            return DispatchReport {
                matched: true,
                deduplicated: true,
                ..Default::default()
            };
        }

        self.deliver_payload(&payload, true).await
    }

    /// Send an explicit test notification (`notification.test` / `ac notify test`),
    /// bypassing cooldown deduplication and delivering to desktop (if enabled) and
    /// all enabled webhooks.
    pub async fn send_test(&self, title: Option<&str>, body: Option<&str>) -> DispatchReport {
        let payload = NotificationPayload {
            event_kind: NotificationEventKind::HumanInterventionRequired,
            title: title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AgentControll Test Notification")
                .to_string(),
            body: body
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Test alert from AgentControll notification dispatcher.")
                .to_string(),
            session_id: None,
            account_id: None,
            event_id: None,
            timestamp: Utc::now(),
            details: serde_json::json!({ "kind": "notification_test" }),
        };

        self.deliver_payload(&payload, false).await
    }

    fn is_in_cooldown(&self, payload: &NotificationPayload) -> bool {
        if self.config.cooldown_secs == 0 {
            return false;
        }
        let window = Duration::from_secs(self.config.cooldown_secs);
        let now = Instant::now();
        let key = (payload.event_kind, payload.cooldown_target());

        let mut guard = crate::lock_or_recover(&self.cooldowns, "NotificationDispatcher cooldowns");
        if guard.len() > 1024 {
            guard.retain(|_, ts| now.saturating_duration_since(*ts) < window);
        }
        if let Some(prev) = guard.get(&key) {
            if now.saturating_duration_since(*prev) < window {
                return true;
            }
        }
        guard.insert(key, now);
        false
    }

    async fn deliver_payload(
        &self,
        payload: &NotificationPayload,
        filter_webhook_events: bool,
    ) -> DispatchReport {
        let mut report = DispatchReport {
            matched: true,
            ..Default::default()
        };

        if self.config.desktop_enabled {
            match self.notifier.notify(&payload.title, &payload.body).await {
                Ok(()) => report.desktop_sent = true,
                Err(e) => {
                    warn!("Desktop notification failed: {e}");
                    report.errors.push(format!("desktop: {e}"));
                }
            }
        }

        for webhook in &self.config.webhooks {
            if !webhook.enabled || webhook.url.trim().is_empty() {
                continue;
            }
            if filter_webhook_events
                && !webhook.events.is_empty()
                && !webhook.events.contains(&payload.event_kind)
            {
                continue;
            }

            match self.send_webhook(webhook, payload).await {
                Ok(()) => report.webhooks_sent += 1,
                Err(e) => {
                    let name = if webhook.name.trim().is_empty() {
                        webhook.url.as_str()
                    } else {
                        webhook.name.as_str()
                    };
                    warn!("Webhook '{name}' delivery failed: {e}");
                    report.webhooks_failed += 1;
                    report.errors.push(format!("webhook '{name}': {e}"));
                }
            }
        }

        report
    }

    async fn send_webhook(
        &self,
        webhook: &WebhookConfig,
        payload: &NotificationPayload,
    ) -> Result<()> {
        let body_val = format_webhook_body(webhook.format, payload);
        let body_bytes = serde_json::to_vec(&body_val)?;
        let timeout = Duration::from_millis(webhook.timeout_ms.max(100));

        let mut req = self
            .http
            .post(webhook.url.trim())
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                concat!("AgentControll/", env!("CARGO_PKG_VERSION")),
            );

        if let Some(ref secret) = webhook.secret {
            if !secret.is_empty() {
                let sig = sign_webhook_payload(secret, &body_bytes);
                req = req.header("X-AgentControll-Signature", sig);
            }
        }

        let resp = req.body(body_bytes).send().await?;
        let status = resp.status();
        if !status.is_success() {
            anyhow::bail!("HTTP {}", status);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4231_hmac_sha256_vector_1_and_2() {
        // Test Case 1: key = 0x0b * 20, data = "Hi There"
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        let hex1: String = mac1.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(
            hex1,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let sig = sign_webhook_payload("Jefe", b"what do ya want for nothing?");
        assert_eq!(
            sig,
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn event_mapping_filters_policy_and_maps_expected_kinds() {
        let sid = Id::from("sess-1");
        let aid = Id::from("acct-1");

        // Policy-triggered ApprovalRequested is ignored
        let policy_ev = AgentEvent::new(
            EventKind::ApprovalRequested,
            Some(sid.clone()),
            serde_json::json!({"tool_name": "read_file", "prompt": "Read?"}),
            "policy",
        );
        assert!(map_agent_event(&policy_ev).is_none());

        // Human/adapter ApprovalRequested -> HumanInterventionRequired
        let human_ev = AgentEvent::new(
            EventKind::ApprovalRequested,
            Some(sid.clone()),
            serde_json::json!({"tool_name": "Bash", "prompt": "Run rm?"}),
            "interaction_hub",
        );
        let mapped = map_agent_event(&human_ev).unwrap();
        assert_eq!(
            mapped.event_kind,
            NotificationEventKind::HumanInterventionRequired
        );

        // AgentQuestion -> HumanInterventionRequired
        let q_ev = AgentEvent::new(
            EventKind::AgentQuestion,
            Some(sid.clone()),
            serde_json::json!({"prompt": "Which branch?"}),
            "interaction_hub",
        );
        assert_eq!(
            map_agent_event(&q_ev).unwrap().event_kind,
            NotificationEventKind::HumanInterventionRequired
        );

        // SessionCrashed -> SessionCrashed
        let crash_ev = AgentEvent::new(
            EventKind::SessionCrashed,
            Some(sid.clone()),
            serde_json::json!({"exit_code": 1, "reason": "boom"}),
            "adapter",
        );
        assert_eq!(
            map_agent_event(&crash_ev).unwrap().event_kind,
            NotificationEventKind::SessionCrashed
        );

        // AccountExhausted -> QuotaExhausted
        let quota_ev = AgentEvent::new(
            EventKind::AccountExhausted,
            Some(sid),
            serde_json::json!({"account_id": aid, "reason": "credit balance is too low"}),
            "adapter",
        );
        let mapped_q = map_agent_event(&quota_ev).unwrap();
        assert_eq!(mapped_q.event_kind, NotificationEventKind::QuotaExhausted);
        assert_eq!(mapped_q.account_id, Some(Id::from("acct-1")));
    }

    #[test]
    fn webhook_config_debug_redacts_secret() {
        let cfg = WebhookConfig {
            name: "ops".into(),
            url: "https://example.com/hook".into(),
            secret: Some("super-secret-hmac-key".into()),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-hmac-key"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn notification_cooldown_recovers_after_poison() {
        let dispatcher = NotificationDispatcher::new(NotificationConfig {
            cooldown_secs: 60,
            ..Default::default()
        });
        let crash_ev = AgentEvent::new(
            EventKind::SessionCrashed,
            Some(Id::from("sess-1")),
            serde_json::json!({"exit_code": 1, "reason": "boom"}),
            "adapter",
        );
        let payload = map_agent_event(&crash_ev).unwrap();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = dispatcher.cooldowns.lock().unwrap();
            panic!("simulated cooldown lock panic");
        }));
        assert!(!dispatcher.is_in_cooldown(&payload));
        assert!(dispatcher.is_in_cooldown(&payload));
    }

    #[tokio::test]
    async fn run_skips_non_notifiable_burst_events_and_delivers_alerts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingNotifier(Arc<AtomicUsize>);
        impl DesktopNotifier for CountingNotifier {
            fn notify<'a>(
                &'a self,
                _title: &'a str,
                _body: &'a str,
            ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        let delivered = Arc::new(AtomicUsize::new(0));
        let dispatcher = Arc::new(NotificationDispatcher::with_notifier(
            NotificationConfig {
                cooldown_secs: 0,
                desktop_enabled: true,
                ..Default::default()
            },
            Arc::new(CountingNotifier(Arc::clone(&delivered))),
        ));
        let (tx, rx) = broadcast::channel::<AgentEvent>(1024);
        let run_handle = tokio::spawn(Arc::clone(&dispatcher).run(rx));

        for _ in 0..200 {
            let _ = tx.send(AgentEvent::new(
                EventKind::AgentOutputReceived,
                Some(Id::from("s-burst")),
                serde_json::json!({"text": "line"}),
                "adapter",
            ));
        }
        let _ = tx.send(AgentEvent::new(
            EventKind::SessionCrashed,
            Some(Id::from("s-burst")),
            serde_json::json!({"exit_code": 1}),
            "adapter",
        ));
        drop(tx);
        run_handle.await.unwrap();
        // Spawned delivery task completes right after run exits
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
    }
}
