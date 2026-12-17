//! Session Manager — creates, supervises and transitions `AgentSession`s.
//!
//! The manager is the only component that calls `state_machine::apply`.
//! It never changes state directly; it always emits the resulting event.

use anyhow::{bail, Result};
use serde_json::json;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tracing::{debug, info, trace, warn};

use crate::{
    account_manager::{AccountManager, AccountManagerHandle},
    adapter::AdapterHandle,
    event_store::EventStore,
    interaction_hub::{InteractionHubHandle, InteractionSubmissionResult},
    project_registry::{ProjectRegistry, ProjectRegistryHandle},
    session::state_machine,
    types::{
        AccountSwitchMode, AdapterEvent, AgentCommand, AgentEvent, AgentSession, EventKind, Id,
        Interaction, PolicyDecision, SessionSnapshot, SessionState,
    },
};

/// Commands the session manager processes from the API.
#[derive(Debug)]
pub enum SessionCmd {
    Create {
        task_description: String,
        agent_type: String,
        /// Phase 2: optional project to bind this session to.
        project_id: Option<Id>,
        /// Phase 2: explicit account override; if None, auto-select.
        account_id: Option<Id>,
        /// Per-session launch options (permission mode, model, working directory).
        launch: Option<crate::agy_launch::AgyLaunchOptions>,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    },
    Start {
        session_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    Pause {
        session_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    Resume {
        session_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    Stop {
        session_id: Id,
        reason: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Remove/delete a session permanently.
    Remove {
        session_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    List {
        reply: tokio::sync::oneshot::Sender<Vec<AgentSession>>,
    },
    Get {
        session_id: Id,
        reply: tokio::sync::oneshot::Sender<Option<AgentSession>>,
    },
    /// Phase 3: Human replies to or resolves an interaction.
    RespondInteraction {
        interaction_id: Id,
        decision: Option<PolicyDecision>,
        response: Option<String>,
        actor: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<Interaction>>,
    },
    /// Phase 3: Human dismisses an interaction without a decision.
    DismissInteraction {
        interaction_id: Id,
        actor: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<Interaction>>,
    },
    /// Inject a human steering instruction into a session.
    Steer {
        session_id: Id,
        message: String,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Direct PTY input sent to session.
    Input {
        session_id: Id,
        data: String,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Resize PTY terminal dimensions.
    Resize {
        session_id: Id,
        rows: u16,
        cols: u16,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Query historical events from the event store.
    QueryEvents {
        session_id: Option<Id>,
        limit: Option<u64>,
        reply: tokio::sync::oneshot::Sender<Result<Vec<AgentEvent>>>,
    },
    QueryLatestEvents {
        session_id: Option<Id>,
        limit: u64,
        reply: tokio::sync::oneshot::Sender<Result<Vec<AgentEvent>>>,
    },
    /// Query historical events starting from a specific sequence number (Phase 7 replay).
    QueryEventsSince {
        since_seq: u64,
        session_id: Option<Id>,
        limit: Option<u64>,
        reply: tokio::sync::oneshot::Sender<Result<Vec<AgentEvent>>>,
    },
    /// Phase 6: Explicitly select an account for an Idle session.
    SelectAccount {
        session_id: Id,
        account_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<()>>,
    },
    /// Phase 6: Switch account for a session (Idle rebind or running hand-off/dynamic).
    SwitchAccount {
        session_id: Id,
        target_account_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    },
    /// Phase 6: Capture a session snapshot.
    Snapshot {
        session_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<SessionSnapshot>>,
    },
    /// Phase 6: Controlled hand-off to another account.
    HandOff {
        session_id: Id,
        target_account_id: Option<Id>,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    },
    /// Gracefully stop all non-terminal sessions and exit `SessionManager::run`.
    Shutdown {
        reply: tokio::sync::oneshot::Sender<()>,
    },
}

/// A running adapter task.
struct LiveAdapter {
    handle: AdapterHandle,
}

enum PendingStartKind {
    Start {
        is_restart: bool,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
    HandOff {
        predecessor_id: Id,
        target_account_id: Id,
        old_account_id: Option<Id>,
        snapshot_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    },
}

struct PendingStart {
    agent_type: String,
    timeout_abort: tokio::task::AbortHandle,
    kind: PendingStartKind,
}

/// The session manager — owns all session state and the event store.
pub struct SessionManager {
    sessions: HashMap<String, AgentSession>,
    adapters: HashMap<String, LiveAdapter>,
    pending_starts: HashMap<String, PendingStart>,
    store: EventStore,
    cmd_rx: mpsc::Receiver<SessionCmd>,
    adapter_event_tx: mpsc::Sender<(Id, AdapterEvent)>,
    adapter_event_rx: mpsc::Receiver<(Id, AdapterEvent)>,
    /// Broadcast channel for publishing events to the API / TUI.
    event_tx: tokio::sync::broadcast::Sender<AgentEvent>,
    #[allow(dead_code)]
    max_restarts: u32,
    /// Factory for creating adapters (pluggable for tests).
    adapter_factory: Box<dyn crate::adapter::AdapterFactory + Send>,
    /// Phase 2: optional account manager handle (None when running without Phase 2).
    account_mgr: Option<AccountManagerHandle>,
    /// Phase 2: optional project registry handle (None when running without Phase 2).
    project_registry: Option<ProjectRegistryHandle>,
    /// Phase 3: optional interaction hub.
    interaction_hub: Option<InteractionHubHandle>,
}

impl SessionManager {
    pub fn new(
        store: EventStore,
        cmd_rx: mpsc::Receiver<SessionCmd>,
        event_tx: tokio::sync::broadcast::Sender<AgentEvent>,
        max_restarts: u32,
        adapter_factory: Box<dyn crate::adapter::AdapterFactory + Send>,
    ) -> Self {
        let (adapter_event_tx, adapter_event_rx) = mpsc::channel(256);
        Self {
            sessions: HashMap::new(),
            adapters: HashMap::new(),
            pending_starts: HashMap::new(),
            store,
            cmd_rx,
            adapter_event_tx,
            adapter_event_rx,
            event_tx,
            max_restarts,
            adapter_factory,
            account_mgr: None,
            project_registry: None,
            interaction_hub: None,
        }
    }

    /// Attach a Phase 2 Account Manager.
    pub fn with_account_manager(mut self, mgr: AccountManager) -> Self {
        self.account_mgr = Some(AccountManagerHandle::new(mgr));
        self
    }

    /// Attach a Phase 2 Account Manager handle (shared with IPC server).
    pub fn with_account_manager_handle(mut self, handle: AccountManagerHandle) -> Self {
        self.account_mgr = Some(handle);
        self
    }

    /// Attach a Phase 2 Project Registry.
    pub fn with_project_registry(mut self, reg: ProjectRegistry) -> Self {
        self.project_registry = Some(ProjectRegistryHandle::new(reg));
        self
    }

    /// Attach a Phase 2 Project Registry handle (shared with IPC server).
    pub fn with_project_registry_handle(mut self, handle: ProjectRegistryHandle) -> Self {
        self.project_registry = Some(handle);
        self
    }

    /// Attach a Phase 3 Interaction Hub.
    pub fn with_interaction_hub(mut self, hub: InteractionHubHandle) -> Self {
        self.interaction_hub = Some(hub);
        self
    }

    /// Replay events from the store to rebuild in-memory state without mutating the store.
    pub fn replay_read_only(&mut self) -> Result<()> {
        let events = self.store.query(0, None, None)?;
        info!("Replay: reconstructing state from {} events", events.len());
        for event in &events {
            self.apply_event_to_state(event);
        }
        Ok(())
    }

    /// Replay events from the store to rebuild in-memory state (recovery).
    pub fn recover_from_store(&mut self) -> Result<()> {
        self.replay_read_only()?;
        // Sessions that were active at shutdown have no live adapter → mark Crashed.
        let orphaned: Vec<Id> = self
            .sessions
            .values()
            .filter(|s| {
                matches!(
                    s.state,
                    SessionState::Starting
                        | SessionState::Working
                        | SessionState::WaitingForHuman
                        | SessionState::Paused
                        | SessionState::RateLimited
                        | SessionState::Stopping
                        | SessionState::Restarting
                )
            })
            .map(|s| s.id.clone())
            .collect();

        for sid in orphaned {
            warn!(
                "Recovery: session {} was orphaned at shutdown → Crashed",
                sid
            );
            if let Err(e) = self.do_transition(&sid, SessionState::Crashed, "system") {
                warn!("Recovery: failed to mark session {} Crashed: {}", sid, e);
            }
        }

        self.reconcile_account_loads();
        info!(
            "Recovery complete. {} sessions loaded.",
            self.sessions.len()
        );
        Ok(())
    }

    /// Reconcile account active session counts with live non-terminal sessions.
    pub fn reconcile_account_loads(&self) {
        if let Some(h) = &self.account_mgr {
            let mut counts: HashMap<Id, u8> = HashMap::new();
            for s in self.sessions.values() {
                if !s.state.is_terminal() && s.state != SessionState::Crashed {
                    if let Some(aid) = &s.account_id {
                        let entry = counts.entry(aid.clone()).or_insert(0);
                        *entry = entry.saturating_add(1);
                    }
                }
            }
            let _ = h.lock().reconcile_active_counts(&counts);
        }
    }

    /// Return references to all in-memory sessions (for inspection & testing).
    pub fn sessions(&self) -> Vec<&AgentSession> {
        self.sessions.values().collect()
    }

    /// Apply a single event to in-memory state (used during recovery replay).
    fn apply_event_to_state(&mut self, event: &AgentEvent) {
        match &event.kind {
            EventKind::SessionCreated => {
                let Some(id) = event.session_id.clone() else {
                    warn!(
                        "Recovery: ignoring SessionCreated event #{} with missing session_id",
                        event.seq
                    );
                    return;
                };
                let task = event.payload["task_description"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                let agent_type = event.payload["agent_type"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_owned();
                let mut session = AgentSession::new(id.clone(), task, agent_type);
                session.created_at = event.timestamp;
                session.updated_at = event.timestamp;
                // Restore Phase 2 & 6 fields if present in payload
                session.project_id = event.payload["project_id"].as_str().map(Id::from);
                session.account_id = event.payload["account_id"].as_str().map(Id::from);
                session.workspace_id = event.payload["workspace_id"].as_str().map(Id::from);
                session.predecessor_id = event.payload["predecessor_id"].as_str().map(Id::from);
                session.successor_id = event.payload["successor_id"].as_str().map(Id::from);
                session.context_snapshot_id =
                    event.payload["context_snapshot_id"].as_str().map(Id::from);
                session.launch = serde_json::from_value(event.payload["launch"].clone()).ok();
                self.sessions.insert(id.0, session);
            }
            EventKind::StateChanged => {
                if let Some(sid) = &event.session_id {
                    if let Some(to_str) = event.payload["to"].as_str() {
                        if let Ok(to) = serde_json::from_value::<SessionState>(
                            serde_json::Value::String(to_str.to_owned()),
                        ) {
                            if let Some(session) = self.sessions.get_mut(&sid.0) {
                                state_machine::apply_at(session, to, event.timestamp);
                            }
                        }
                    }
                }
            }
            EventKind::AccountSelected => {
                if let Some(sid) = &event.session_id {
                    if let Some(aid) = event.payload["account_id"].as_str() {
                        if let Some(session) = self.sessions.get_mut(&sid.0) {
                            session.account_id = Some(Id::from(aid));
                            session.updated_at = event.timestamp;
                        }
                    }
                }
            }
            EventKind::AccountSwitchCompleted => {
                if let Some(sid) = &event.session_id {
                    let aid_opt = event.payload["new_account_id"]
                        .as_str()
                        .or_else(|| event.payload["account_id"].as_str());
                    if let Some(aid) = aid_opt {
                        if let Some(session) = self.sessions.get_mut(&sid.0) {
                            session.account_id = Some(Id::from(aid));
                            session.updated_at = event.timestamp;
                        }
                    }
                }
            }
            EventKind::SessionSnapshotCreated => {
                if let Some(sid) = &event.session_id {
                    if let Some(snap_id) = event.payload["snapshot_id"].as_str() {
                        if let Some(session) = self.sessions.get_mut(&sid.0) {
                            session.context_snapshot_id = Some(Id::from(snap_id));
                            session.updated_at = event.timestamp;
                        }
                    }
                }
            }
            EventKind::SessionHandedOff => {
                if let Some(sid) = &event.session_id {
                    if let Some(succ) = event.payload["successor_id"].as_str() {
                        if let Some(session) = self.sessions.get_mut(&sid.0) {
                            session.successor_id = Some(Id::from(succ));
                            session.updated_at = event.timestamp;
                        }
                    }
                }
            }
            EventKind::SessionRemoved => {
                if let Some(sid) = &event.session_id {
                    self.sessions.remove(&sid.0);
                }
            }
            _ => {} // Other events don't affect in-memory session state
        }
    }

    /// Main run loop — processes commands and adapter events.
    pub async fn run(mut self) {
        info!("Session manager started");
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(SessionCmd::Shutdown { reply }) => {
                            self.cmd_shutdown().await;
                            let _ = reply.send(());
                            break;
                        }
                        Some(cmd) => self.handle_cmd(cmd).await,
                        None => {
                            info!("Session manager command channel closed, shutting down");
                            self.cmd_shutdown().await;
                            break;
                        }
                    }
                }
                Some((session_id, event)) = self.adapter_event_rx.recv() => {
                    self.handle_adapter_event(session_id, event).await;
                }
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: SessionCmd) {
        match cmd {
            SessionCmd::Create {
                task_description,
                agent_type,
                project_id,
                account_id,
                launch,
                reply,
            } => {
                let result =
                    self.cmd_create(task_description, agent_type, project_id, account_id, launch);
                let _ = reply.send(result);
            }
            SessionCmd::Start { session_id, reply } => {
                self.cmd_start(session_id, Some(reply));
            }
            SessionCmd::Pause { session_id, reply } => {
                let result = self.cmd_pause(session_id);
                let _ = reply.send(result);
            }
            SessionCmd::Resume { session_id, reply } => {
                self.cmd_resume(session_id, Some(reply));
            }
            SessionCmd::Stop {
                session_id,
                reason,
                reply,
            } => {
                let result = self.cmd_stop(session_id, reason).await;
                let _ = reply.send(result);
            }
            SessionCmd::Remove { session_id, reply } => {
                let result = self.cmd_remove(session_id).await;
                let _ = reply.send(result);
            }
            SessionCmd::List { reply } => {
                let mut sessions: Vec<AgentSession> = self.sessions.values().cloned().collect();
                sessions.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
                let _ = reply.send(sessions);
            }
            SessionCmd::Get { session_id, reply } => {
                let session = self.sessions.get(&session_id.0).cloned();
                let _ = reply.send(session);
            }
            SessionCmd::RespondInteraction {
                interaction_id,
                decision,
                response,
                actor,
                reply,
            } => {
                let result = self
                    .cmd_respond_interaction(interaction_id, decision, response, actor)
                    .await;
                let _ = reply.send(result);
            }
            SessionCmd::DismissInteraction {
                interaction_id,
                actor,
                reply,
            } => {
                let result = self.cmd_dismiss_interaction(interaction_id, actor).await;
                let _ = reply.send(result);
            }
            SessionCmd::Steer {
                session_id,
                message,
                reply,
            } => {
                let result = self.cmd_steer(session_id, message);
                let _ = reply.send(result);
            }
            SessionCmd::Input {
                session_id,
                data,
                reply,
            } => {
                let result = self.cmd_input(session_id, data);
                let _ = reply.send(result);
            }
            SessionCmd::Resize {
                session_id,
                rows,
                cols,
                reply,
            } => {
                let result = self.cmd_resize(session_id, rows, cols);
                let _ = reply.send(result);
            }
            SessionCmd::QueryEvents {
                session_id,
                limit,
                reply,
            } => {
                let result = self.cmd_query_events(session_id, limit);
                let _ = reply.send(result);
            }
            SessionCmd::QueryLatestEvents {
                session_id,
                limit,
                reply,
            } => {
                let result = self.store.query_latest(session_id.as_ref(), limit);
                let _ = reply.send(result);
            }
            SessionCmd::QueryEventsSince {
                since_seq,
                session_id,
                limit,
                reply,
            } => {
                let result = self.store.query(since_seq, session_id.as_ref(), limit);
                let _ = reply.send(result);
            }
            SessionCmd::SelectAccount {
                session_id,
                account_id,
                reply,
            } => {
                let result = self.cmd_select_account(session_id, account_id);
                let _ = reply.send(result);
            }
            SessionCmd::SwitchAccount {
                session_id,
                target_account_id,
                reply,
            } => {
                self.cmd_switch_account(session_id, target_account_id, reply)
                    .await;
            }
            SessionCmd::Snapshot { session_id, reply } => {
                let result = self.cmd_snapshot(session_id);
                let _ = reply.send(result);
            }
            SessionCmd::HandOff {
                session_id,
                target_account_id,
                reply,
            } => {
                self.cmd_handoff(session_id, target_account_id, reply).await;
            }
            SessionCmd::Shutdown { reply } => {
                self.cmd_shutdown().await;
                let _ = reply.send(());
            }
        }
    }

    async fn cmd_shutdown(&mut self) {
        let active_ids: Vec<Id> = self
            .sessions
            .values()
            .filter(|s| !s.state.is_terminal())
            .map(|s| s.id.clone())
            .collect();
        if !active_ids.is_empty() {
            info!(
                "Daemon shutdown: stopping {} non-terminal session(s)",
                active_ids.len()
            );
        }
        for sid in active_ids {
            if let Err(e) = self
                .cmd_stop(sid.clone(), Some("daemon shutdown".into()))
                .await
            {
                warn!("Daemon shutdown: error stopping session {}: {}", sid, e);
            }
        }
        self.reconcile_account_loads();
    }

    // ── Command implementations ────────────────────────────────────────────

    fn cmd_create(
        &mut self,
        task_description: String,
        agent_type: String,
        project_id: Option<Id>,
        explicit_account_id: Option<Id>,
        launch: Option<crate::agy_launch::AgyLaunchOptions>,
    ) -> Result<Id> {
        let mut launch = launch;
        if let Some(ref mut l) = launch {
            if let Some(ref sa) = l.source_account_id {
                if let Some(h) = &self.account_mgr {
                    let resolved = h.lock().resolve_account(&sa.0)?.id.clone();
                    l.source_account_id = Some(resolved);
                }
            }
            l.validate()
                .map_err(|e| anyhow::anyhow!("ValidationError: {e}"))?;
        }
        // ── Phase 2: resolve account ──────────────────────────────────────
        let resolved_account_id: Option<Id> = if let Some(aid) = explicit_account_id {
            // Explicit override: validate it exists, supports agent_type, and is available
            let actual_id = if let Some(h) = &self.account_mgr {
                let mgr = h.lock();
                let acct = mgr.validate_and_select_explicit(&aid, &agent_type)?;
                tracing::info!(
                    "Session creation: explicit account selected: label={}, id={}",
                    acct.label,
                    acct.id.0
                );
                acct.id.clone()
            } else {
                tracing::info!(
                    "Session creation: explicit account (no account mgr): {}",
                    aid.0
                );
                aid.clone()
            };
            Some(actual_id)
        } else if let Some(h) = &self.account_mgr {
            // Auto-select: use project's default tags if a project is specified
            let required_tags: Vec<String> = if let Some(pid) = &project_id {
                if let Some(reg_h) = &self.project_registry {
                    reg_h
                        .lock()
                        .get(pid)
                        .map(|p| p.default_account_tags.clone())
                        .unwrap_or_default()
                } else {
                    vec![]
                }
            } else {
                vec![]
            };
            // Expire cooldowns before selection (best-effort)
            let selected_id = h.lock().select(&agent_type, &required_tags)?;
            tracing::info!(
                "Session creation: auto-selected account id: {}",
                selected_id.0
            );
            Some(selected_id)
        } else {
            tracing::warn!("Session creation: no account manager, account_id will be None");
            None
        };

        // ── Phase 2: resolve workspace ────────────────────────────────────
        let id = Id::new();
        let resolved_workspace_id: Option<Id> = if let Some(pid) = &project_id {
            if let Some(reg_h) = &self.project_registry {
                let mut reg = reg_h.lock();
                if reg.get(pid).is_none() {
                    bail!("Project not found: {}", pid);
                }
                Some(reg.resolve_workspace(pid, &id)?)
            } else {
                None
            }
        } else {
            None
        };

        // ── Build session ─────────────────────────────────────────────────
        let mut session =
            AgentSession::new(id.clone(), task_description.clone(), agent_type.clone());
        session.project_id = project_id.clone();
        session.account_id = resolved_account_id.clone();
        session.workspace_id = resolved_workspace_id.clone();
        session.launch = launch.clone();
        self.sessions.insert(id.0.clone(), session);

        // ── Increment account load ────────────────────────────────────────
        if let Some(aid) = &resolved_account_id {
            if let Some(h) = &self.account_mgr {
                let _ = h.lock().increment_sessions(aid);
            }
        }

        self.emit(AgentEvent::new(
            EventKind::SessionCreated,
            Some(id.clone()),
            json!({
                "task_description": task_description,
                "agent_type": agent_type,
                "project_id": project_id,
                "account_id": resolved_account_id,
                "workspace_id": resolved_workspace_id,
                "launch": launch,
            }),
            "human",
        ))?;

        if let Some(aid) = &resolved_account_id {
            self.emit(AgentEvent::new(
                EventKind::AccountSelected,
                Some(id.clone()),
                json!({
                    "session_id": id,
                    "account_id": aid,
                    "previous_account_id": serde_json::Value::Null,
                }),
                "human",
            ))?;
        }

        info!(
            "Session created: {} (project={:?}, account={:?})",
            id, project_id, resolved_account_id
        );
        Ok(id)
    }

    fn cmd_start(
        &mut self,
        session_id: Id,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    ) {
        let check = (|| -> Result<()> {
            let session = self.get_session_or_err(&session_id)?;
            if session.state != SessionState::Idle {
                bail!(
                    "Session {} is not Idle (state={})",
                    session_id,
                    session.state
                );
            }
            Ok(())
        })();
        if let Err(e) = check {
            if let Some(tx) = reply {
                let _ = tx.send(Err(e));
            }
            return;
        }
        self.spawn_adapter(session_id, false, reply);
    }

    fn spawn_adapter(
        &mut self,
        session_id: Id,
        is_restart: bool,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    ) {
        let setup = (|| -> Result<crate::types::SessionContext> {
            // Clean up any stale adapter handle if present
            if let Some(mut live) = self.adapters.remove(&session_id.0) {
                live.handle.stop();
            }

            // Auto-select account for agy/antigravity or claude/claude-code if not yet selected
            {
                let session = self.sessions.get_mut(&session_id.0).unwrap();
                if session.account_id.is_none()
                    && matches!(
                        session.agent_type.as_str(),
                        "agy" | "antigravity" | "claude" | "claude-code"
                    )
                {
                    if let Some(h) = &self.account_mgr {
                        if let Ok(aid) = h.lock().select(&session.agent_type, &[]) {
                            session.account_id = Some(aid);
                        }
                    }
                }
            }

            let session = self.sessions.get(&session_id.0).unwrap();

            // Validate conversation exists if conversation_id is specified
            if let Some(l) = session.launch.as_ref() {
                if let Some(cid) = l.conversation_id.as_ref() {
                    if crate::agy_discovery::find_conversation_file_for(
                        cid,
                        session.account_id.as_ref(),
                        l.source_account_id.as_ref(),
                        None,
                        None,
                    )
                    .is_none()
                    {
                        bail!(
                            "Cannot resume conversation '{cid}': conversation file is missing or corrupted"
                        );
                    }
                }
            }

            let task = session.task_description.clone();
            let agent_type = session.agent_type.clone();
            let workspace_path = if let Some(wid) = &session.workspace_id {
                if let Some(reg_h) = &self.project_registry {
                    reg_h.lock().get_workspace(wid).map(|w| w.path.clone())
                } else {
                    None
                }
            } else {
                None
            };
            // A project workspace wins; otherwise the directory chosen at launch.
            let launch = session.launch.clone();
            let workspace_path =
                workspace_path.or_else(|| launch.as_ref().and_then(|l| l.working_dir.clone()));

            // Enforce workspace directory validation for agy sessions and conversation resumes
            if matches!(agent_type.as_str(), "agy" | "antigravity")
                || session
                    .launch
                    .as_ref()
                    .and_then(|l| l.conversation_id.as_ref())
                    .is_some()
            {
                if let Some(ref ws) = workspace_path {
                    let p = std::path::Path::new(ws);
                    if !p.exists() || !p.is_dir() {
                        bail!("Workspace path does not exist or is not a directory: {ws}");
                    }
                }
            }

            let credential_ref = if let Some(aid) = &session.account_id {
                if let Some(h) = &self.account_mgr {
                    let cref = h.lock().get(aid).map(|a| a.credential_ref.clone());
                    tracing::info!(
                        "Session start: account_id={}, credential_ref={:?}",
                        aid,
                        cref
                    );
                    cref
                } else {
                    tracing::warn!("Session start: account_id={} but no account manager", aid);
                    None
                }
            } else {
                tracing::warn!("Session start: no account_id");
                None
            };
            let account_id = session.account_id.clone();

            let ctx = crate::types::SessionContext {
                session_id: session_id.clone(),
                task_description: task,
                agent_type: agent_type.clone(),
                workspace_path,
                credential_ref,
                account_id,
                context_snapshot: None,
                agent_config: launch.and_then(|l| serde_json::to_value(l).ok()),
            };

            // Run adapter preflight check before mutating session state
            self.adapter_factory.preflight(&ctx)?;

            if is_restart {
                self.emit(AgentEvent::new(
                    EventKind::SessionRestartAttempted,
                    Some(session_id.clone()),
                    json!({}),
                    "human",
                ))?;
            } else {
                self.emit(AgentEvent::new(
                    EventKind::SessionStartRequested,
                    Some(session_id.clone()),
                    json!({}),
                    "human",
                ))?;
            }

            self.do_transition(&session_id, SessionState::Starting, "human")?;
            self.reconcile_account_loads();
            Ok(ctx)
        })();

        let ctx = match setup {
            Ok(ctx) => ctx,
            Err(e) => {
                if let Some(tx) = reply {
                    let _ = tx.send(Err(e));
                }
                return;
            }
        };

        self.launch_adapter_async(
            session_id,
            ctx,
            PendingStartKind::Start { is_restart, reply },
        );
    }

    fn launch_adapter_async(
        &mut self,
        session_id: Id,
        ctx: crate::types::SessionContext,
        kind: PendingStartKind,
    ) {
        let agent_type = ctx.agent_type.clone();
        let (adapter_event_tx, adapter_event_rx) = mpsc::channel(512);
        let handle = match self.adapter_factory.create(ctx, adapter_event_tx) {
            Ok(h) => h,
            Err(e) => {
                let _ = self.do_transition(&session_id, SessionState::Failed, "system");
                self.reconcile_account_loads();
                Self::finish_pending_err(kind, &session_id, e, &mut self.store, &self.event_tx);
                return;
            }
        };

        self.adapters
            .insert(session_id.0.clone(), LiveAdapter { handle });

        let session_id_clone = session_id.clone();
        let forward_tx = self.adapter_event_tx.clone();
        tokio::spawn(async move {
            let mut rx = adapter_event_rx;
            let mut saw_ready_or_terminal = false;
            while let Some(evt) = rx.recv().await {
                if matches!(
                    evt,
                    AdapterEvent::Ready
                        | AdapterEvent::StartFailed { .. }
                        | AdapterEvent::Crashed { .. }
                        | AdapterEvent::Completed { .. }
                ) {
                    saw_ready_or_terminal = true;
                }
                if forward_tx
                    .send((session_id_clone.clone(), evt))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            if !saw_ready_or_terminal {
                let _ = forward_tx
                    .send((
                        session_id_clone,
                        AdapterEvent::StartFailed {
                            reason: "Adapter exited before signaling Ready".to_string(),
                        },
                    ))
                    .await;
            }
        });

        let timeout_tx = self.adapter_event_tx.clone();
        let timeout_sid = session_id.clone();
        let timeout_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let _ = timeout_tx
                .send((
                    timeout_sid,
                    AdapterEvent::StartFailed {
                        reason: "Adapter start timed out".to_string(),
                    },
                ))
                .await;
        });

        if let Some(prev) = self.pending_starts.insert(
            session_id.0,
            PendingStart {
                agent_type,
                timeout_abort: timeout_task.abort_handle(),
                kind,
            },
        ) {
            prev.timeout_abort.abort();
        }
    }

    fn finish_pending_err(
        kind: PendingStartKind,
        session_id: &Id,
        err: anyhow::Error,
        store: &mut EventStore,
        event_tx: &tokio::sync::broadcast::Sender<AgentEvent>,
    ) {
        match kind {
            PendingStartKind::Start { reply, .. } => {
                if let Some(tx) = reply {
                    let _ = tx.send(Err(err));
                }
            }
            PendingStartKind::HandOff { reply, .. } => {
                let reason = err.to_string();
                let mut ev1 = AgentEvent::new(
                    EventKind::SessionHandOffFailed,
                    Some(session_id.clone()),
                    json!({ "reason": reason }),
                    "system",
                );
                if store.append(&mut ev1).is_ok() {
                    let _ = event_tx.send(ev1);
                }
                let mut ev2 = AgentEvent::new(
                    EventKind::AccountSwitchFailed,
                    Some(session_id.clone()),
                    json!({ "reason": reason }),
                    "system",
                );
                if store.append(&mut ev2).is_ok() {
                    let _ = event_tx.send(ev2);
                }
                let _ = reply.send(Err(anyhow::anyhow!(
                    "HandOffFailed: Adapter start failed for successor session {}: {}",
                    session_id,
                    reason
                )));
            }
        }
    }

    fn cmd_pause(&mut self, session_id: Id) -> Result<()> {
        {
            let session = self.get_session_or_err(&session_id)?;
            if !matches!(
                session.state,
                SessionState::Working | SessionState::WaitingForHuman
            ) {
                bail!(
                    "Session {} cannot be paused from state {}",
                    session_id,
                    session.state
                );
            }
        }
        self.do_transition(&session_id, SessionState::Paused, "human")?;
        if let Some(live) = self.adapters.get_mut(&session_id.0) {
            let _ = live.handle.send_command(AgentCommand::Pause);
        }
        self.emit(AgentEvent::new(
            EventKind::SessionPaused,
            Some(session_id.clone()),
            json!({}),
            "human",
        ))?;
        debug!("Session paused: {}", session_id);
        Ok(())
    }

    fn cmd_resume(
        &mut self,
        session_id: Id,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    ) {
        let state = match self.get_session_or_err(&session_id) {
            Ok(session) => session.state.clone(),
            Err(e) => {
                if let Some(tx) = reply {
                    let _ = tx.send(Err(e));
                }
                return;
            }
        };
        match state {
            SessionState::Idle => self.cmd_start(session_id, reply),
            SessionState::Paused => {
                let res = (|| -> Result<()> {
                    self.do_transition(&session_id, SessionState::Working, "human")?;
                    if let Some(live) = self.adapters.get_mut(&session_id.0) {
                        let _ = live.handle.send_command(AgentCommand::Resume);
                    }
                    self.emit(AgentEvent::new(
                        EventKind::SessionResumed,
                        Some(session_id.clone()),
                        json!({}),
                        "human",
                    ))?;
                    debug!("Session resumed: {}", session_id);
                    Ok(())
                })();
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            SessionState::Stopped | SessionState::Crashed => {
                self.spawn_adapter(session_id, true, reply);
            }
            _ => {
                if let Some(tx) = reply {
                    let _ = tx.send(Err(anyhow::anyhow!(
                        "Session {} cannot be resumed from state {}",
                        session_id,
                        state
                    )));
                }
            }
        }
    }

    async fn cmd_stop(&mut self, session_id: Id, reason: Option<String>) -> Result<()> {
        if let Some(pending) = self.pending_starts.remove(&session_id.0) {
            pending.timeout_abort.abort();
            Self::finish_pending_err(
                pending.kind,
                &session_id,
                anyhow::anyhow!("Session {} stopped before startup completed", session_id),
                &mut self.store,
                &self.event_tx,
            );
        }
        {
            let session = self.get_session_or_err(&session_id)?;
            if session.state.is_terminal() {
                bail!(
                    "Session {} is already in terminal state {}",
                    session_id,
                    session.state
                );
            }
        }

        self.emit(AgentEvent::new(
            EventKind::SessionStopRequested,
            Some(session_id.clone()),
            json!({ "reason": reason }),
            "human",
        ))?;

        // If session hasn't started yet or is already Stopping, skip Stopping transition
        let skip_stopping = self
            .sessions
            .get(&session_id.0)
            .map(|s| matches!(s.state, SessionState::Idle | SessionState::Stopping))
            .unwrap_or(false);

        if !skip_stopping {
            self.do_transition(&session_id, SessionState::Stopping, "human")?;
        }

        // Terminate adapter if running
        if let Some(mut live) = self.adapters.remove(&session_id.0) {
            live.handle.stop();
        }

        self.do_transition(&session_id, SessionState::Stopped, "system")?;
        self.emit(AgentEvent::new(
            EventKind::SessionStopped,
            Some(session_id.clone()),
            json!({ "reason": reason }),
            "system",
        ))?;

        // Phase 2: decrement account load and reclaim workspace
        let (account_id, workspace_id) = self
            .sessions
            .get(&session_id.0)
            .map(|s| (s.account_id.clone(), s.workspace_id.clone()))
            .unwrap_or((None, None));
        if let Some(aid) = account_id {
            if let Some(h) = &self.account_mgr {
                let _ = h.lock().decrement_sessions(&aid);
            }
            sync_agy_profile_for_account(&self.account_mgr, &aid).await;
        }
        if let Some(wid) = workspace_id {
            if let Some(reg_h) = &self.project_registry {
                let _ = reg_h.lock().reclaim_workspace(&wid);
            }
        }

        // Phase 3: expire pending interactions for this session
        self.expire_session_interactions_and_emit(&session_id)?;

        info!("Session stopped: {}", session_id);
        Ok(())
    }

    fn expire_session_interactions_and_emit(&mut self, session_id: &Id) -> Result<()> {
        if let Some(hub) = &self.interaction_hub {
            let expired = {
                let mut h = hub.lock();
                h.expire_session_interactions(session_id)?
            };
            for item in expired {
                self.emit(AgentEvent::new(
                    EventKind::InteractionExpired,
                    Some(session_id.clone()),
                    json!({ "interaction_id": item.id }),
                    "system",
                ))?;
            }
        }
        Ok(())
    }

    async fn cmd_remove(&mut self, session_id: Id) -> Result<()> {
        let (is_terminal, workspace_id, successor_id) = {
            let session = self.get_session_or_err(&session_id)?;
            (
                session.state.is_terminal(),
                session.workspace_id.clone(),
                session.successor_id.clone(),
            )
        };

        if !is_terminal {
            if let Err(e) = self
                .cmd_stop(session_id.clone(), Some("session removed".to_string()))
                .await
            {
                warn!(
                    "cmd_remove: error stopping session {} before removal: {}",
                    session_id, e
                );
            }
        }

        // Ensure live adapter is cleaned up
        if let Some(mut live) = self.adapters.remove(&session_id.0) {
            live.handle.stop();
        }

        // Reclaim non-handed-off workspace even if session was already terminal (e.g., Failed)
        if successor_id.is_none() {
            if let Some(wid) = workspace_id {
                if let Some(reg_h) = &self.project_registry {
                    let _ = reg_h.lock().reclaim_workspace(&wid);
                }
            }
        }

        // Expire / dismiss any pending interactions if any remain
        let _ = self.expire_session_interactions_and_emit(&session_id);

        // Remove from in-memory sessions map
        self.sessions.remove(&session_id.0);

        // Emit SessionRemoved event
        self.emit(AgentEvent::new(
            EventKind::SessionRemoved,
            Some(session_id.clone()),
            json!({ "session_id": session_id }),
            "human",
        ))?;

        self.reconcile_account_loads();

        info!("Session removed: {}", session_id);
        Ok(())
    }

    fn cmd_steer(&mut self, session_id: Id, message: String) -> Result<()> {
        {
            let session = self.get_session_or_err(&session_id)?;
            if session.state != SessionState::Working
                && session.state != SessionState::WaitingForHuman
            {
                bail!(
                    "Session {} is in state {}, must be Working or WaitingForHuman to steer",
                    session_id,
                    session.state
                );
            }
        }

        if let Some(live) = self.adapters.get_mut(&session_id.0) {
            live.handle.send_command(AgentCommand::Steer {
                message: message.clone(),
            })?;
        }

        self.emit(AgentEvent::new(
            EventKind::AgentSteeringReceived,
            Some(session_id.clone()),
            json!({ "message": message }),
            "human",
        ))?;

        info!("Session {} steered with message: {}", session_id, message);
        Ok(())
    }

    fn cmd_input(&mut self, session_id: Id, data: String) -> Result<()> {
        if let Some(live) = self.adapters.get_mut(&session_id.0) {
            debug!(
                "cmd_input: forwarding {} bytes to session {}",
                data.len(),
                session_id
            );
            live.handle.send_command(AgentCommand::Input { data })?;
        } else {
            warn!(
                "cmd_input: no live adapter for session {}; {} input byte(s) dropped",
                session_id,
                data.len()
            );
        }
        Ok(())
    }

    fn cmd_resize(&mut self, session_id: Id, rows: u16, cols: u16) -> Result<()> {
        if let Some(live) = self.adapters.get_mut(&session_id.0) {
            live.handle
                .send_command(AgentCommand::Resize { rows, cols })?;
        }
        Ok(())
    }

    fn cmd_query_events(
        &self,
        session_id: Option<Id>,
        limit: Option<u64>,
    ) -> Result<Vec<AgentEvent>> {
        self.store.query(0, session_id.as_ref(), limit)
    }

    // ── Phase 6: Multi-Account Selection, Switching & Hand-Off ───────────────

    fn cmd_select_account(&mut self, session_id: Id, account_id: Id) -> Result<()> {
        let agent_type = {
            let session = self.get_session_or_err(&session_id)?;
            if session.state != SessionState::Idle {
                bail!(
                    "InvalidState: session {} is in state {}, account can only be selected directly before start (use switch_account for running sessions)",
                    session_id,
                    session.state
                );
            }
            session.agent_type.clone()
        };

        let previous_account_id = {
            let session = self.sessions.get(&session_id.0).unwrap();
            session.account_id.clone()
        };

        let actual_account_id = if let Some(h) = &self.account_mgr {
            let mgr = h.lock();
            let acct = mgr.validate_and_select_explicit(&account_id, &agent_type)?;
            acct.id.clone()
        } else {
            account_id.clone()
        };

        // Decrement previous account if any
        if let Some(old_aid) = &previous_account_id {
            if let Some(h) = &self.account_mgr {
                let _ = h.lock().decrement_sessions(old_aid);
            }
        }

        // Increment new account
        if let Some(h) = &self.account_mgr {
            let _ = h.lock().increment_sessions(&actual_account_id);
        }

        if let Some(session) = self.sessions.get_mut(&session_id.0) {
            session.account_id = Some(actual_account_id.clone());
            session.updated_at = chrono::Utc::now();
        }

        self.emit(AgentEvent::new(
            EventKind::AccountSelected,
            Some(session_id.clone()),
            json!({
                "session_id": session_id,
                "account_id": actual_account_id,
                "previous_account_id": previous_account_id,
            }),
            "human",
        ))?;

        info!("Session {} account selected: {}", session_id, account_id);
        Ok(())
    }

    fn create_snapshot_for_session(
        &self,
        session_id: &Id,
        workspace_path: Option<String>,
    ) -> Result<SessionSnapshot> {
        let session = self.get_session_or_err(session_id)?;
        let mut snapshot = SessionSnapshot::new(
            session.id.clone(),
            session.agent_type.clone(),
            session.task_description.clone(),
            session.state.clone(),
            self.store.max_seq().unwrap_or(0),
        );
        snapshot.project_id = session.project_id.clone();
        snapshot.workspace_id = session.workspace_id.clone();
        snapshot.workspace_path = workspace_path;
        snapshot.summary = Some(format!(
            "Snapshot of session {} ({}) in state {}",
            session.id, session.agent_type, session.state
        ));
        Ok(snapshot)
    }

    fn cmd_snapshot(&mut self, session_id: Id) -> Result<SessionSnapshot> {
        let workspace_path = {
            let session = self.get_session_or_err(&session_id)?;
            if let Some(wid) = &session.workspace_id {
                if let Some(reg_h) = &self.project_registry {
                    reg_h.lock().get_workspace(wid).map(|w| w.path.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };

        let snapshot = self.create_snapshot_for_session(&session_id, workspace_path)?;

        if let Some(s) = self.sessions.get_mut(&session_id.0) {
            s.context_snapshot_id = Some(snapshot.id.clone());
        }

        self.emit(AgentEvent::new(
            EventKind::SessionSnapshotCreated,
            Some(session_id.clone()),
            json!({
                "snapshot_id": snapshot.id,
                "version": snapshot.version,
                "summary": snapshot.summary,
            }),
            "system",
        ))?;

        info!("Session {} snapshot captured: {}", session_id, snapshot.id);
        Ok(snapshot)
    }

    async fn cmd_switch_account(
        &mut self,
        session_id: Id,
        target_account_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    ) {
        type AccountSwitchSetup = Option<(AccountSwitchMode, Id, Option<Id>, String)>;
        let setup = (|| -> Result<AccountSwitchSetup> {
            let (state, agent_type, current_account_id) = {
                let session = self.get_session_or_err(&session_id)?;
                if session.state.is_terminal() {
                    bail!(
                        "InvalidState: Session {} is in terminal state {}",
                        session_id,
                        session.state
                    );
                }
                (
                    session.state.clone(),
                    session.agent_type.clone(),
                    session.account_id.clone(),
                )
            };

            // Path A: If session is Idle, rebind account before launch
            if state == SessionState::Idle {
                self.cmd_select_account(session_id.clone(), target_account_id.clone())?;
                return Ok(None);
            }

            if !is_handoff_eligible(&state) {
                bail!(
                    "InvalidState: Session {} in state {} is not eligible for account switching",
                    session_id,
                    state
                );
            }

            // Path B: Running session
            let caps = self.adapter_factory.capabilities(&agent_type);
            if caps.switch_mode == AccountSwitchMode::Unsupported {
                let _ = self.emit(AgentEvent::new(
                    EventKind::AccountSwitchFailed,
                    Some(session_id.clone()),
                    json!({
                        "target_account_id": target_account_id,
                        "reason": "unsupported_capability",
                    }),
                    "system",
                ));
                bail!(
                    "UnsupportedCapability: Provider for agent_type '{}' does not support account switching",
                    agent_type
                );
            }

            // Validate target account before emitting request
            let (target_cred, resolved_target_id) =
                if let Some(mgr_handle) = self.account_mgr.clone() {
                    let res = {
                        let mgr = mgr_handle.lock();
                        mgr.validate_and_select_explicit(&target_account_id, &agent_type)
                            .map(|a| (a.credential_ref.clone(), a.id.clone()))
                    };
                    match res {
                        Ok(res) => res,
                        Err(e) => {
                            let _ = self.emit(AgentEvent::new(
                                EventKind::AccountSwitchFailed,
                                Some(session_id.clone()),
                                json!({
                                    "target_account_id": target_account_id,
                                    "reason": e.to_string(),
                                }),
                                "system",
                            ));
                            return Err(e);
                        }
                    }
                } else {
                    bail!("AccountNotFound: Account manager not available");
                };
            let target_account_id = resolved_target_id;

            self.emit(AgentEvent::new(
                EventKind::AccountSwitchRequested,
                Some(session_id.clone()),
                json!({
                    "target_account_id": target_account_id,
                    "current_account_id": current_account_id,
                    "switch_mode": caps.switch_mode,
                }),
                "human",
            ))?;

            Ok(Some((
                caps.switch_mode,
                target_account_id,
                current_account_id,
                target_cred,
            )))
        })();

        let Some((switch_mode, target_account_id, current_account_id, target_cred)) = (match setup {
            Ok(Some(v)) => Some(v),
            Ok(None) => {
                let _ = reply.send(Ok(session_id));
                return;
            }
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        }) else {
            return;
        };

        match switch_mode {
            AccountSwitchMode::Dynamic => {
                let res = (|| -> Result<Id> {
                    self.emit(AgentEvent::new(
                        EventKind::AccountSwitchStarted,
                        Some(session_id.clone()),
                        json!({
                            "target_account_id": target_account_id,
                            "mode": "dynamic",
                        }),
                        "system",
                    ))?;

                    // Notify live adapter
                    if let Some(live) = self.adapters.get_mut(&session_id.0) {
                        let _ = live.handle.send_command(AgentCommand::SwitchAccount {
                            credential_ref: target_cred,
                        });
                    }

                    // Update counters
                    if let Some(old_aid) = &current_account_id {
                        if let Some(mgr) = &self.account_mgr {
                            let _ = mgr.lock().decrement_sessions(old_aid);
                        }
                    }
                    if let Some(mgr) = &self.account_mgr {
                        let _ = mgr.lock().increment_sessions(&target_account_id);
                    }

                    if let Some(session) = self.sessions.get_mut(&session_id.0) {
                        session.account_id = Some(target_account_id.clone());
                        session.updated_at = chrono::Utc::now();
                    }

                    self.emit(AgentEvent::new(
                        EventKind::AccountSwitchCompleted,
                        Some(session_id.clone()),
                        json!({
                            "old_account_id": current_account_id,
                            "new_account_id": target_account_id,
                            "mode": "dynamic",
                        }),
                        "system",
                    ))?;

                    self.emit(AgentEvent::new(
                        EventKind::AccountSelected,
                        Some(session_id.clone()),
                        json!({
                            "session_id": session_id,
                            "account_id": target_account_id,
                            "previous_account_id": current_account_id,
                        }),
                        "system",
                    ))?;

                    Ok(session_id)
                })();
                let _ = reply.send(res);
            }
            AccountSwitchMode::RequiresRestart => {
                self.cmd_handoff_internal(session_id, target_account_id, reply)
                    .await;
            }
            AccountSwitchMode::Unsupported => unreachable!(),
        }
    }

    async fn cmd_handoff(
        &mut self,
        session_id: Id,
        target_account_id: Option<Id>,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    ) {
        let resolved = (|| -> Result<Id> {
            let (agent_type, current_account_id, project_id) = {
                let session = self.get_session_or_err(&session_id)?;
                if session.state != SessionState::Idle && !is_handoff_eligible(&session.state) {
                    bail!(
                        "InvalidState: Session {} in state {} is not eligible for hand-off",
                        session_id,
                        session.state
                    );
                }
                (
                    session.agent_type.clone(),
                    session.account_id.clone(),
                    session.project_id.clone(),
                )
            };

            if let Some(tid) = target_account_id {
                Ok(tid)
            } else if let Some(mgr_handle) = self.account_mgr.clone() {
                // Auto-select an account compatible with agent_type excluding current_account_id
                let tags = if let Some(pid) = &project_id {
                    if let Some(reg) = &self.project_registry {
                        reg.lock()
                            .get(pid)
                            .map(|p| p.default_account_tags.clone())
                            .unwrap_or_default()
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                };

                let mgr = mgr_handle.lock();
                let candidate = mgr
                    .list(None, &tags)
                    .into_iter()
                    .filter(|a| a.can_accept_session())
                    .filter(|a| a.supports_agent_type(&agent_type))
                    .filter(|a| Some(&a.id) != current_account_id.as_ref())
                    .min_by(|a, b| {
                        a.active_session_count
                            .cmp(&b.active_session_count)
                            .then_with(|| a.label.cmp(&b.label))
                            .then_with(|| a.id.0.cmp(&b.id.0))
                    });

                match candidate {
                    Some(a) => Ok(a.id.clone()),
                    None => bail!(
                        "NoAccountAvailable: No alternative active account available for hand-off"
                    ),
                }
            } else {
                bail!("AccountNotFound: Account manager not available");
            }
        })();

        match resolved {
            Ok(tid) => self.cmd_switch_account(session_id, tid, reply).await,
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }

    async fn cmd_handoff_internal(
        &mut self,
        predecessor_id: Id,
        target_account_id: Id,
        reply: tokio::sync::oneshot::Sender<Result<Id>>,
    ) {
        let setup = (|| -> Result<(Id, crate::types::SessionContext, Option<Id>, Id)> {
            // 1. Validate predecessor
            let (
                task_description,
                agent_type,
                project_id,
                old_account_id,
                workspace_id,
                workspace_path,
                launch,
            ) = {
                let session = self.get_session_or_err(&predecessor_id)?;
                if !is_handoff_eligible(&session.state) {
                    bail!(
                        "InvalidState: Session {} in state {} is not eligible for hand-off",
                        predecessor_id,
                        session.state
                    );
                }
                let ws_path = if let Some(wid) = &session.workspace_id {
                    if let Some(reg) = &self.project_registry {
                        reg.lock().get_workspace(wid).map(|w| w.path.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                (
                    session.task_description.clone(),
                    session.agent_type.clone(),
                    session.project_id.clone(),
                    session.account_id.clone(),
                    session.workspace_id.clone(),
                    ws_path.or_else(|| session.launch.as_ref().and_then(|l| l.working_dir.clone())),
                    session.launch.clone(),
                )
            };

            // 2. Validate target account
            let (target_credential_ref, resolved_target_id) = if let Some(mgr_handle) =
                self.account_mgr.clone()
            {
                let res = {
                    let mgr = mgr_handle.lock();
                    mgr.validate_and_select_explicit(&target_account_id, &agent_type)
                        .map(|a| (a.credential_ref.clone(), a.id.clone()))
                };
                match res {
                    Ok(res) => res,
                    Err(e) => {
                        let _ = self.emit(AgentEvent::new(
                                EventKind::SessionHandOffFailed,
                                Some(predecessor_id.clone()),
                                json!({ "target_account_id": target_account_id, "reason": e.to_string() }),
                                "system",
                            ));
                        return Err(e);
                    }
                }
            } else {
                bail!("AccountNotFound: Account manager not available");
            };
            let target_account_id = resolved_target_id;

            let mut successor_launch = launch.clone();
            if let (Some(ref mut l), Some(ref old_aid)) = (&mut successor_launch, &old_account_id) {
                if l.conversation_id.is_some() && old_aid != &target_account_id {
                    l.source_account_id = Some(old_aid.clone());
                }
            }

            // 2b. Preflight the successor before stopping the predecessor
            let mut probe_ctx = crate::types::SessionContext::new(
                Id::new(),
                task_description.clone(),
                agent_type.clone(),
            )
            .with_account(target_account_id.clone(), target_credential_ref.clone());
            probe_ctx.workspace_path = workspace_path.clone();
            probe_ctx.agent_config = successor_launch
                .as_ref()
                .and_then(|l| serde_json::to_value(l).ok());
            if let Err(e) = self.adapter_factory.preflight(&probe_ctx) {
                let reason = if e.downcast_ref::<crate::agy_auth::AgyAuthError>().is_some() {
                    "target account credential check failed".to_string()
                } else {
                    e.to_string()
                };
                let _ = self.emit(AgentEvent::new(
                    EventKind::SessionHandOffFailed,
                    Some(predecessor_id.clone()),
                    json!({ "target_account_id": target_account_id, "reason": reason }),
                    "system",
                ));
                let _ = self.emit(AgentEvent::new(
                    EventKind::AccountSwitchFailed,
                    Some(predecessor_id.clone()),
                    json!({ "target_account_id": target_account_id, "reason": reason }),
                    "system",
                ));
                return Err(e);
            }

            // 3. Emit HandOffStarted & AccountSwitchStarted
            self.emit(AgentEvent::new(
                EventKind::AccountSwitchStarted,
                Some(predecessor_id.clone()),
                json!({
                    "target_account_id": target_account_id,
                    "predecessor_id": predecessor_id,
                }),
                "system",
            ))?;

            self.emit(AgentEvent::new(
                EventKind::SessionHandOffStarted,
                Some(predecessor_id.clone()),
                json!({
                    "target_account_id": target_account_id,
                    "predecessor_id": predecessor_id,
                }),
                "system",
            ))?;

            // 4. Capture snapshot
            let snapshot =
                match self.create_snapshot_for_session(&predecessor_id, workspace_path.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = self.emit(AgentEvent::new(
                            EventKind::SessionHandOffFailed,
                            Some(predecessor_id.clone()),
                            json!({ "reason": format!("SnapshotFailed: {e}") }),
                            "system",
                        ));
                        let _ = self.emit(AgentEvent::new(
                            EventKind::AccountSwitchFailed,
                            Some(predecessor_id.clone()),
                            json!({ "reason": format!("SnapshotFailed: {e}") }),
                            "system",
                        ));
                        bail!("SnapshotFailed: {e}");
                    }
                };

            self.emit(AgentEvent::new(
                EventKind::SessionSnapshotCreated,
                Some(predecessor_id.clone()),
                json!({
                    "snapshot_id": snapshot.id,
                    "version": snapshot.version,
                    "summary": snapshot.summary,
                }),
                "system",
            ))?;

            let successor_id = Id::new();

            // 5. Safely stop predecessor process & expire pending interactions
            if let Some(mut live) = self.adapters.remove(&predecessor_id.0) {
                live.handle.stop();
            }
            self.expire_session_interactions_and_emit(&predecessor_id)?;

            // Transition predecessor -> Stopping -> HandedOff
            self.do_transition(&predecessor_id, SessionState::Stopping, "system")?;
            self.do_transition(&predecessor_id, SessionState::HandedOff, "system")?;

            if let Some(s) = self.sessions.get_mut(&predecessor_id.0) {
                s.successor_id = Some(successor_id.clone());
                s.context_snapshot_id = Some(snapshot.id.clone());
            }

            // Decrement predecessor account load
            if let Some(aid) = &old_account_id {
                if let Some(mgr) = &self.account_mgr {
                    let _ = mgr.lock().decrement_sessions(aid);
                }
            }

            self.emit(AgentEvent::new(
                EventKind::SessionHandedOff,
                Some(predecessor_id.clone()),
                json!({
                    "predecessor_id": predecessor_id,
                    "successor_id": successor_id,
                    "target_account_id": target_account_id,
                }),
                "system",
            ))?;

            // 6. Create successor session (Idle)
            let mut successor = AgentSession::new(
                successor_id.clone(),
                task_description.clone(),
                agent_type.clone(),
            );
            successor.project_id = project_id.clone();
            successor.account_id = Some(target_account_id.clone());
            successor.workspace_id = workspace_id.clone();
            successor.predecessor_id = Some(predecessor_id.clone());
            successor.context_snapshot_id = Some(snapshot.id.clone());
            successor.launch = successor_launch.clone();
            self.sessions.insert(successor_id.0.clone(), successor);

            // Increment target account load
            if let Some(mgr) = &self.account_mgr {
                let _ = mgr.lock().increment_sessions(&target_account_id);
            }

            self.emit(AgentEvent::new(
                EventKind::SessionCreated,
                Some(successor_id.clone()),
                json!({
                    "task_description": task_description,
                    "agent_type": agent_type,
                    "project_id": project_id,
                    "account_id": target_account_id,
                    "workspace_id": workspace_id,
                    "predecessor_id": predecessor_id,
                    "context_snapshot_id": snapshot.id,
                    "launch": successor_launch,
                }),
                "system",
            ))?;

            self.emit(AgentEvent::new(
                EventKind::AccountSelected,
                Some(successor_id.clone()),
                json!({
                    "session_id": successor_id,
                    "account_id": target_account_id,
                    "previous_account_id": old_account_id,
                }),
                "system",
            ))?;

            // 7. Start successor session
            self.emit(AgentEvent::new(
                EventKind::SessionStartRequested,
                Some(successor_id.clone()),
                json!({}),
                "system",
            ))?;

            self.do_transition(&successor_id, SessionState::Starting, "system")?;

            let ctx = crate::types::SessionContext {
                session_id: successor_id.clone(),
                task_description,
                agent_type,
                workspace_path,
                credential_ref: Some(target_credential_ref),
                account_id: Some(target_account_id.clone()),
                context_snapshot: Some(snapshot.to_context_string()),
                agent_config: successor_launch.and_then(|l| serde_json::to_value(l).ok()),
            };

            Ok((successor_id, ctx, old_account_id, snapshot.id))
        })();

        let (successor_id, ctx, old_account_id, snapshot_id) = match setup {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };

        if let Some(ref aid) = old_account_id {
            sync_agy_profile_for_account(&self.account_mgr, aid).await;
        }

        self.launch_adapter_async(
            successor_id,
            ctx,
            PendingStartKind::HandOff {
                predecessor_id,
                target_account_id,
                old_account_id,
                snapshot_id,
                reply,
            },
        );
    }

    // ── Phase 3: Interaction & Adapter event handlers ────────────────────────

    async fn handle_adapter_event(&mut self, session_id: Id, event: AdapterEvent) {
        match &event {
            AdapterEvent::OutputChunk { text, .. } => {
                trace!(
                    "SessionManager: OutputChunk from {} ({} bytes)",
                    session_id,
                    text.len()
                );
            }
            other => {
                debug!(
                    "SessionManager: event from session {}: {:?}",
                    session_id, other
                );
            }
        }
        match event {
            AdapterEvent::Ready => {
                if let Some(pending) = self.pending_starts.remove(&session_id.0) {
                    pending.timeout_abort.abort();
                    let agent_type = pending.agent_type;
                    let res = (|| -> Result<()> {
                        self.emit(AgentEvent::new(
                            EventKind::SessionReady,
                            Some(session_id.clone()),
                            json!({}),
                            format!("adapter:{}", agent_type),
                        ))?;
                        self.do_transition(
                            &session_id,
                            SessionState::Working,
                            format!("adapter:{}", agent_type),
                        )?;
                        match &pending.kind {
                            PendingStartKind::Start {
                                is_restart: true, ..
                            } => {
                                self.emit(AgentEvent::new(
                                    EventKind::SessionRestartSucceeded,
                                    Some(session_id.clone()),
                                    json!({}),
                                    format!("adapter:{}", agent_type),
                                ))?;
                                self.emit(AgentEvent::new(
                                    EventKind::SessionResumed,
                                    Some(session_id.clone()),
                                    json!({}),
                                    "human",
                                ))?;
                            }
                            PendingStartKind::Start {
                                is_restart: false, ..
                            }
                            | PendingStartKind::HandOff { .. } => {
                                self.emit(AgentEvent::new(
                                    EventKind::SessionStarted,
                                    Some(session_id.clone()),
                                    json!({}),
                                    format!("adapter:{}", agent_type),
                                ))?;
                            }
                        }
                        self.reconcile_account_loads();
                        Ok(())
                    })();

                    match (res, pending.kind) {
                        (Ok(()), PendingStartKind::Start { is_restart, reply }) => {
                            info!(
                                "Session {}: {}",
                                if is_restart { "restarted" } else { "started" },
                                session_id
                            );
                            if let Some(tx) = reply {
                                let _ = tx.send(Ok(()));
                            }
                        }
                        (
                            Ok(()),
                            PendingStartKind::HandOff {
                                predecessor_id,
                                target_account_id,
                                old_account_id,
                                snapshot_id,
                                reply,
                            },
                        ) => {
                            let _ = self.emit(AgentEvent::new(
                                EventKind::SessionHandOffCompleted,
                                Some(predecessor_id.clone()),
                                json!({
                                    "predecessor_session_id": predecessor_id,
                                    "successor_session_id": session_id,
                                    "target_account_id": target_account_id,
                                    "snapshot_id": snapshot_id,
                                }),
                                "system",
                            ));
                            let _ = self.emit(AgentEvent::new(
                                EventKind::AccountSwitchCompleted,
                                Some(predecessor_id.clone()),
                                json!({
                                    "old_session_id": predecessor_id,
                                    "new_session_id": session_id,
                                    "old_account_id": old_account_id,
                                    "new_account_id": target_account_id,
                                }),
                                "system",
                            ));
                            info!(
                                "Session hand-off complete: {} -> {}",
                                predecessor_id, session_id
                            );
                            let _ = reply.send(Ok(session_id));
                        }
                        (Err(e), kind) => {
                            Self::finish_pending_err(
                                kind,
                                &session_id,
                                e,
                                &mut self.store,
                                &self.event_tx,
                            );
                        }
                    }
                }
            }
            AdapterEvent::OutputChunk {
                text,
                confidence: _,
            } => {
                let _ = self.emit(AgentEvent::new(
                    EventKind::AgentOutputReceived,
                    Some(session_id),
                    json!({ "text": text }),
                    "adapter",
                ));
            }
            AdapterEvent::ApprovalRequested { tool_name, prompt } => {
                self.handle_approval_requested(session_id, tool_name, prompt)
                    .await;
            }
            AdapterEvent::QuestionRaised { prompt } => {
                self.handle_question_raised(session_id, prompt).await;
            }
            AdapterEvent::RateLimitSignal { back_off_secs } => {
                let _ = self.emit(AgentEvent::new(
                    EventKind::AccountRateLimited,
                    Some(session_id),
                    json!({ "back_off_secs": back_off_secs }),
                    "adapter",
                ));
            }
            AdapterEvent::QuotaExhausted { reason } => {
                let account_id = self
                    .sessions
                    .get(&session_id.0)
                    .and_then(|s| s.account_id.clone());
                if let Some(ref aid) = account_id {
                    if let Some(h) = &self.account_mgr {
                        if let Err(e) = h.lock().mark_exhausted(aid) {
                            warn!("Failed to mark account {} exhausted: {}", aid, e);
                        }
                    }
                }
                let _ = self.emit(AgentEvent::new(
                    EventKind::AccountExhausted,
                    Some(session_id),
                    json!({
                        "account_id": account_id,
                        "reason": reason,
                    }),
                    "adapter",
                ));
            }
            AdapterEvent::Paused => {}
            AdapterEvent::Resumed => {}
            AdapterEvent::Completed { summary } => {
                let _ = self.cmd_stop(session_id, summary).await;
            }
            AdapterEvent::Crashed { exit_code, reason } => {
                if let Some(pending) = self.pending_starts.remove(&session_id.0) {
                    pending.timeout_abort.abort();
                    Self::finish_pending_err(
                        pending.kind,
                        &session_id,
                        anyhow::anyhow!(
                            "Adapter crashed during startup: {}",
                            reason.as_deref().unwrap_or("unknown")
                        ),
                        &mut self.store,
                        &self.event_tx,
                    );
                }
                if let Some(mut live) = self.adapters.remove(&session_id.0) {
                    live.handle.stop();
                }
                let _ = self.emit(AgentEvent::new(
                    EventKind::SessionCrashed,
                    Some(session_id.clone()),
                    json!({ "exit_code": exit_code, "reason": reason }),
                    "adapter",
                ));
                let _ = self.do_transition(&session_id, SessionState::Crashed, "adapter");
                let _ = self.expire_session_interactions_and_emit(&session_id);
                let (wid, has_succ) = self
                    .sessions
                    .get(&session_id.0)
                    .map(|s| (s.workspace_id.clone(), s.successor_id.is_some()))
                    .unwrap_or((None, false));
                if !has_succ {
                    if let Some(wid) = wid {
                        if let Some(reg_h) = &self.project_registry {
                            let _ = reg_h.lock().reclaim_workspace(&wid);
                        }
                    }
                }
                self.reconcile_account_loads();
            }
            AdapterEvent::SnapshotProduced { summary } => {
                let _ = self.emit(AgentEvent::new(
                    EventKind::SnapshotCreated,
                    Some(session_id),
                    json!({ "summary": summary }),
                    "adapter",
                ));
            }
            AdapterEvent::StartFailed { reason } => {
                if let Some(pending) = self.pending_starts.remove(&session_id.0) {
                    pending.timeout_abort.abort();
                    if let Some(mut live) = self.adapters.remove(&session_id.0) {
                        live.handle.stop();
                    }
                    let _ = self.do_transition(&session_id, SessionState::Failed, "system");
                    self.reconcile_account_loads();
                    Self::finish_pending_err(
                        pending.kind,
                        &session_id,
                        anyhow::anyhow!(
                            "Adapter start failed for session {}: {}",
                            session_id,
                            reason
                        ),
                        &mut self.store,
                        &self.event_tx,
                    );
                } else {
                    warn!(
                        "StartFailed after start for session {}: {}",
                        session_id, reason
                    );
                }
            }
        }
    }

    async fn handle_approval_requested(
        &mut self,
        session_id: Id,
        tool_name: String,
        prompt: String,
    ) {
        let (project_id, agent_type) = if let Some(s) = self.sessions.get(&session_id.0) {
            (s.project_id.clone(), s.agent_type.clone())
        } else {
            return;
        };

        if let Some(hub) = &self.interaction_hub {
            let submission = {
                let mut h = hub.lock();
                h.submit_approval_request(
                    session_id.clone(),
                    tool_name.clone(),
                    None,
                    prompt.clone(),
                    Some(&agent_type),
                    project_id.as_ref(),
                )
            };

            match submission {
                Ok(InteractionSubmissionResult::AutoResolved {
                    interaction,
                    decision,
                    command,
                }) => {
                    let kind = match decision {
                        PolicyDecision::Allow => EventKind::ApprovalAutoApproved,
                        PolicyDecision::Deny => EventKind::ApprovalDenied,
                        PolicyDecision::RequireHuman => EventKind::ApprovalRequested,
                    };
                    let _ = self.emit(AgentEvent::new(
                        kind,
                        Some(session_id.clone()),
                        json!({
                            "interaction_id": interaction.id,
                            "tool_name": tool_name,
                            "decision": decision,
                            "policy_id": interaction.policy_id,
                        }),
                        "policy",
                    ));

                    if let Some(live) = self.adapters.get_mut(&session_id.0) {
                        let _ = live.handle.send_command(command);
                    }
                }
                Ok(InteractionSubmissionResult::Escalated { interaction }) => {
                    let _ = self.emit(AgentEvent::new(
                        EventKind::ApprovalRequested,
                        Some(session_id.clone()),
                        json!({
                            "interaction_id": interaction.id,
                            "tool_name": tool_name,
                            "prompt": prompt,
                        }),
                        "interaction_hub",
                    ));
                    let _ = self.do_transition(
                        &session_id,
                        SessionState::WaitingForHuman,
                        "interaction_hub",
                    );
                }
                Err(e) => {
                    warn!("Error processing approval request: {e}");
                }
            }
        } else {
            let _ = self.emit(AgentEvent::new(
                EventKind::ApprovalRequested,
                Some(session_id.clone()),
                json!({ "tool_name": tool_name, "prompt": prompt }),
                "adapter",
            ));
            let _ = self.do_transition(&session_id, SessionState::WaitingForHuman, "system");
        }
    }

    async fn handle_question_raised(&mut self, session_id: Id, prompt: String) {
        if let Some(hub) = &self.interaction_hub {
            let submission = {
                let mut h = hub.lock();
                h.submit_question(session_id.clone(), prompt.clone())
            };

            if let Ok(InteractionSubmissionResult::Escalated { interaction }) = submission {
                let _ = self.emit(AgentEvent::new(
                    EventKind::AgentQuestion,
                    Some(session_id.clone()),
                    json!({
                        "interaction_id": interaction.id,
                        "prompt": prompt,
                    }),
                    "interaction_hub",
                ));
                let _ = self.do_transition(
                    &session_id,
                    SessionState::WaitingForHuman,
                    "interaction_hub",
                );
            }
        } else {
            let _ = self.emit(AgentEvent::new(
                EventKind::AgentQuestion,
                Some(session_id.clone()),
                json!({ "prompt": prompt }),
                "adapter",
            ));
            let _ = self.do_transition(&session_id, SessionState::WaitingForHuman, "system");
        }
    }

    async fn cmd_respond_interaction(
        &mut self,
        interaction_id: Id,
        decision: Option<PolicyDecision>,
        response: Option<String>,
        actor: Option<String>,
    ) -> Result<Interaction> {
        let hub = self
            .interaction_hub
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Interaction hub not available"))?;

        let resolution = {
            let mut h = hub.lock();
            h.reply(&interaction_id, decision, response.clone(), actor.clone())?
        };

        let session_id = resolution.interaction.session_id.clone();
        let actor_str = actor.unwrap_or_else(|| "human".into());

        let event_kind = match resolution.interaction.kind {
            crate::types::InteractionKind::ApprovalRequest => EventKind::ApprovalHumanDecision,
            crate::types::InteractionKind::Question => EventKind::InteractionHumanResolved,
        };

        self.emit(AgentEvent::new(
            event_kind,
            Some(session_id.clone()),
            json!({
                "interaction_id": interaction_id,
                "decision": resolution.interaction.decision,
                "response": response,
            }),
            &actor_str,
        ))?;

        // Send command to adapter if one was produced
        if let Some(cmd) = resolution.command {
            if let Some(live) = self.adapters.get_mut(&session_id.0) {
                let _ = live.handle.send_command(cmd);
            }
        }

        // Check if this session has any remaining pending interactions
        let has_pending = {
            let h = hub.lock();
            !h.list_pending(Some(&session_id)).is_empty()
        };

        if !has_pending {
            if let Some(session) = self.sessions.get(&session_id.0) {
                if session.state == SessionState::WaitingForHuman {
                    self.do_transition(&session_id, SessionState::Working, actor_str)?;
                }
            }
        }

        Ok(resolution.interaction)
    }

    async fn cmd_dismiss_interaction(
        &mut self,
        interaction_id: Id,
        actor: Option<String>,
    ) -> Result<Interaction> {
        let hub = self
            .interaction_hub
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Interaction hub not available"))?;

        let actor_str = actor.unwrap_or_else(|| "human".into());
        let dismissed = {
            let mut h = hub.lock();
            h.dismiss(&interaction_id, Some(actor_str.clone()))?
        };

        let session_id = dismissed.session_id.clone();

        self.emit(AgentEvent::new(
            EventKind::InteractionDismissed,
            Some(session_id.clone()),
            json!({
                "interaction_id": interaction_id,
            }),
            &actor_str,
        ))?;

        let has_pending = {
            let h = hub.lock();
            !h.list_pending(Some(&session_id)).is_empty()
        };

        if !has_pending {
            if let Some(session) = self.sessions.get(&session_id.0) {
                if session.state == SessionState::WaitingForHuman {
                    self.do_transition(&session_id, SessionState::Working, actor_str)?;
                }
            }
        }

        Ok(dismissed)
    }

    // ── Helpers ───────────────────────────────────────────────────────────

    fn get_session_or_err(&self, id: &Id) -> Result<&AgentSession> {
        self.sessions
            .get(&id.0)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))
    }

    /// Apply a state machine transition, emit StateChanged or TransitionRejected.
    fn do_transition(
        &mut self,
        session_id: &Id,
        to: SessionState,
        triggered_by: impl Into<String> + Clone,
    ) -> Result<()> {
        let session = self
            .sessions
            .get_mut(&session_id.0)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", session_id))?;

        let result = state_machine::apply(session, to.clone());

        match result {
            state_machine::TransitionResult::Changed { from, to: new_to } => {
                self.emit(AgentEvent::new(
                    EventKind::StateChanged,
                    Some(session_id.clone()),
                    json!({
                        "from": from,
                        "to": new_to,
                    }),
                    triggered_by,
                ))?;
                Ok(())
            }
            state_machine::TransitionResult::Rejected { current, attempted } => {
                self.emit(AgentEvent::new(
                    EventKind::TransitionRejected,
                    Some(session_id.clone()),
                    json!({
                        "current": current,
                        "attempted": attempted,
                    }),
                    triggered_by,
                ))?;
                bail!(
                    "Invalid transition for session {}: {:?} → {:?}",
                    session_id,
                    current,
                    attempted
                );
            }
        }
    }

    /// Inject known `project_id` / `account_id` session metadata onto session-scoped events so
    /// `SubscriptionFilter` matches mid-session events (`AgentOutputReceived`, `StateChanged`, etc.).
    fn enrich_event_with_session(sessions: &HashMap<String, AgentSession>, event: &mut AgentEvent) {
        let Some(ref sid) = event.session_id else {
            return;
        };
        let Some(session) = sessions.get(&sid.0) else {
            return;
        };
        let Some(map) = event.payload.as_object_mut() else {
            return;
        };
        if !map.contains_key("project_id") {
            if let Some(ref pid) = session.project_id {
                map.insert(
                    "project_id".into(),
                    serde_json::Value::String(pid.0.clone()),
                );
            }
        }
        if !map.contains_key("account_id") {
            if let Some(ref aid) = session.account_id {
                map.insert(
                    "account_id".into(),
                    serde_json::Value::String(aid.0.clone()),
                );
            }
        }
    }

    /// Append event to the store and broadcast it.
    fn emit(&mut self, mut event: AgentEvent) -> Result<()> {
        Self::enrich_event_with_session(&self.sessions, &mut event);
        self.store.append(&mut event)?;
        let _ = self.event_tx.send(event); // ok if no subscribers
        Ok(())
    }
}

// ── Handle ────────────────────────────────────────────────────────────────────

/// Cheap cloneable handle to talk to the session manager task.
#[derive(Clone)]
pub struct SessionManagerHandle {
    tx: mpsc::Sender<SessionCmd>,
}

impl SessionManagerHandle {
    pub fn new(tx: mpsc::Sender<SessionCmd>) -> Self {
        Self { tx }
    }

    async fn send_and_wait<T>(
        &self,
        build: impl FnOnce(tokio::sync::oneshot::Sender<T>) -> SessionCmd,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .await
            .map_err(|_| anyhow::anyhow!("Session manager is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("Session manager dropped the reply"))
    }

    pub async fn create(&self, task: String, agent_type: String) -> Result<Id> {
        self.send_and_wait(|reply| SessionCmd::Create {
            task_description: task,
            agent_type,
            project_id: None,
            account_id: None,
            launch: None,
            reply,
        })
        .await?
    }

    /// Phase 2: create a session with optional project and/or account binding.
    pub async fn create_with_context(
        &self,
        task: String,
        agent_type: String,
        project_id: Option<Id>,
        account_id: Option<Id>,
    ) -> Result<Id> {
        self.create_with_launch(task, agent_type, project_id, account_id, None)
            .await
    }

    /// Create a session with explicit per-session launch options.
    pub async fn create_with_launch(
        &self,
        task: String,
        agent_type: String,
        project_id: Option<Id>,
        account_id: Option<Id>,
        launch: Option<crate::agy_launch::AgyLaunchOptions>,
    ) -> Result<Id> {
        self.send_and_wait(|reply| SessionCmd::Create {
            task_description: task,
            agent_type,
            project_id,
            account_id,
            launch,
            reply,
        })
        .await?
    }

    pub async fn start(&self, session_id: Id) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Start { session_id, reply })
            .await?
    }

    pub async fn pause(&self, session_id: Id) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Pause { session_id, reply })
            .await?
    }

    pub async fn resume(&self, session_id: Id) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Resume { session_id, reply })
            .await?
    }

    pub async fn stop(&self, session_id: Id, reason: Option<String>) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Stop {
            session_id,
            reason,
            reply,
        })
        .await?
    }

    pub async fn remove(&self, session_id: Id) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Remove { session_id, reply })
            .await?
    }

    pub async fn list(&self) -> Result<Vec<AgentSession>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::List { reply: reply_tx })
            .await
            .map_err(|_| anyhow::anyhow!("Session manager is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("Session manager dropped reply"))
    }

    pub async fn get(&self, session_id: Id) -> Result<Option<AgentSession>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SessionCmd::Get {
                session_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Session manager is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("Session manager dropped reply"))
    }

    /// Phase 3: Respond to or resolve an interaction.
    pub async fn respond_interaction(
        &self,
        interaction_id: Id,
        decision: Option<PolicyDecision>,
        response: Option<String>,
        actor: Option<String>,
    ) -> Result<Interaction> {
        self.send_and_wait(|reply| SessionCmd::RespondInteraction {
            interaction_id,
            decision,
            response,
            actor,
            reply,
        })
        .await?
    }

    /// Phase 3: Dismiss an interaction without a decision.
    pub async fn dismiss_interaction(
        &self,
        interaction_id: Id,
        actor: Option<String>,
    ) -> Result<Interaction> {
        self.send_and_wait(|reply| SessionCmd::DismissInteraction {
            interaction_id,
            actor,
            reply,
        })
        .await?
    }

    /// Steer a running session by injecting a human instruction.
    pub async fn steer(&self, session_id: Id, message: String) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Steer {
            session_id,
            message,
            reply,
        })
        .await?
    }

    /// Direct PTY input sent to session stdin.
    pub async fn input(&self, session_id: Id, data: String) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Input {
            session_id,
            data,
            reply,
        })
        .await?
    }

    /// Resize PTY terminal dimensions.
    pub async fn resize(&self, session_id: Id, rows: u16, cols: u16) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Resize {
            session_id,
            rows,
            cols,
            reply,
        })
        .await?
    }

    /// Query historical events from the store.
    pub async fn query_events(
        &self,
        session_id: Option<Id>,
        limit: Option<u64>,
    ) -> Result<Vec<AgentEvent>> {
        self.send_and_wait(|reply| SessionCmd::QueryEvents {
            session_id,
            limit,
            reply,
        })
        .await?
    }

    pub async fn query_latest_events(
        &self,
        session_id: Option<Id>,
        limit: u64,
    ) -> Result<Vec<AgentEvent>> {
        self.send_and_wait(|reply| SessionCmd::QueryLatestEvents {
            session_id,
            limit,
            reply,
        })
        .await?
    }

    /// Query historical events starting from a specific sequence number (Phase 7 replay).
    pub async fn query_events_since(
        &self,
        since_seq: u64,
        session_id: Option<Id>,
        limit: Option<u64>,
    ) -> Result<Vec<AgentEvent>> {
        self.send_and_wait(|reply| SessionCmd::QueryEventsSince {
            since_seq,
            session_id,
            limit,
            reply,
        })
        .await?
    }

    /// Phase 6: Explicitly select an account for an Idle session.
    pub async fn select_account(&self, session_id: Id, account_id: Id) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::SelectAccount {
            session_id,
            account_id,
            reply,
        })
        .await?
    }

    /// Phase 6: Switch account for a session (Idle rebind or running hand-off/dynamic).
    pub async fn switch_account(&self, session_id: Id, target_account_id: Id) -> Result<Id> {
        self.send_and_wait(|reply| SessionCmd::SwitchAccount {
            session_id,
            target_account_id,
            reply,
        })
        .await?
    }

    /// Phase 6: Capture a session snapshot.
    pub async fn snapshot(&self, session_id: Id) -> Result<SessionSnapshot> {
        self.send_and_wait(|reply| SessionCmd::Snapshot { session_id, reply })
            .await?
    }

    /// Phase 6: Controlled hand-off to another account.
    pub async fn handoff(&self, session_id: Id, target_account_id: Option<Id>) -> Result<Id> {
        self.send_and_wait(|reply| SessionCmd::HandOff {
            session_id,
            target_account_id,
            reply,
        })
        .await?
    }

    /// Gracefully stop all active sessions and shut down the session manager loop.
    pub async fn shutdown(&self) -> Result<()> {
        self.send_and_wait(|reply| SessionCmd::Shutdown { reply })
            .await
    }
}

fn is_handoff_eligible(state: &SessionState) -> bool {
    matches!(
        state,
        SessionState::Working
            | SessionState::WaitingForHuman
            | SessionState::Paused
            | SessionState::RateLimited
            | SessionState::Starting
    )
}

async fn sync_agy_profile_for_account(account_mgr: &Option<AccountManagerHandle>, aid: &Id) {
    let Some(h) = account_mgr else {
        return;
    };
    let cred_ref = {
        let mgr = h.lock();
        mgr.get(aid)
            .filter(|a| a.provider == crate::agy_auth::PROVIDER)
            .map(|a| a.credential_ref.clone())
    };
    if let Some(cref) = cred_ref {
        let aid_clone = aid.clone();
        match tokio::task::spawn_blocking(move || {
            crate::agy_auth::sync_profile_back(&aid_clone, &cref)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                warn!(
                    "Antigravity credential sync for account {} failed: {}",
                    aid,
                    e.to_string().replace('\n', " ")
                );
            }
            Err(e) => {
                warn!(
                    "Antigravity credential sync task panicked for {}: {}",
                    aid, e
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterFactory, AdapterHandle};
    use crate::types::{ProviderCapabilities, SessionContext};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct RecordingAdapterFactory {
        commands: Arc<Mutex<Vec<AgentCommand>>>,
    }

    impl AdapterFactory for RecordingAdapterFactory {
        fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
            ProviderCapabilities::new(AccountSwitchMode::RequiresRestart, true, true)
        }

        fn create(
            &mut self,
            _ctx: SessionContext,
            event_tx: mpsc::Sender<AdapterEvent>,
        ) -> Result<AdapterHandle> {
            let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
            let recorded = Arc::clone(&self.commands);
            let task = tokio::spawn(async move {
                let _ = event_tx.send(AdapterEvent::Ready).await;
                while let Some(cmd) = cmd_rx.recv().await {
                    recorded.lock().unwrap().push(cmd);
                }
            });
            Ok(AdapterHandle::with_cmd_tx(
                Box::new(task.abort_handle()),
                cmd_tx,
            ))
        }
    }

    #[tokio::test]
    async fn cmd_pause_and_resume_deliver_commands_to_live_adapter() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = RecordingAdapterFactory {
            commands: Arc::clone(&recorded),
        };
        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _event_rx) = tokio::sync::broadcast::channel(64);
        let manager = SessionManager::new(store, cmd_rx, event_tx, 3, Box::new(factory));
        let handle = SessionManagerHandle::new(cmd_tx);
        tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create("pause test".into(), "mock".into())
            .await
            .unwrap();
        handle.start(sid.clone()).await.unwrap();
        handle.pause(sid.clone()).await.unwrap();
        handle.resume(sid.clone()).await.unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        let cmds = recorded.lock().unwrap().clone();
        assert!(
            cmds.iter().any(|c| matches!(c, AgentCommand::Pause)),
            "expected AgentCommand::Pause in {:?}",
            cmds
        );
        assert!(
            cmds.iter().any(|c| matches!(c, AgentCommand::Resume)),
            "expected AgentCommand::Resume in {:?}",
            cmds
        );
    }

    #[test]
    fn replay_read_only_reconstructs_active_sessions_without_mutating_db() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.db");
        let sid = Id::from("sess-live-1");

        {
            let mut store = EventStore::open(&db_path).unwrap();
            let mut created = AgentEvent::new(
                EventKind::SessionCreated,
                Some(sid.clone()),
                json!({"task_description": "run", "agent_type": "mock"}),
                "human",
            );
            store.append(&mut created).unwrap();
            let mut starting = AgentEvent::new(
                EventKind::StateChanged,
                Some(sid.clone()),
                json!({"from": SessionState::Idle, "to": SessionState::Starting}),
                "system",
            );
            store.append(&mut starting).unwrap();
            let mut started = AgentEvent::new(
                EventKind::StateChanged,
                Some(sid.clone()),
                json!({"from": SessionState::Starting, "to": SessionState::Working}),
                "system",
            );
            store.append(&mut started).unwrap();
        }

        let ro_store = EventStore::open_read_only(&db_path).unwrap();
        assert_eq!(ro_store.max_seq().unwrap(), 3);
        let (event_tx, _) = tokio::sync::broadcast::channel(16);
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let mut mgr = SessionManager::new(
            ro_store,
            cmd_rx,
            event_tx,
            3,
            Box::new(crate::adapter::CompositeAdapterFactory::new()),
        );
        mgr.replay_read_only().unwrap();

        let sessions = mgr.sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].state, SessionState::Working);

        // Verify no bogus Crashed event was written to events.db
        let check_store = EventStore::open_read_only(&db_path).unwrap();
        assert_eq!(check_store.max_seq().unwrap(), 3);
    }

    struct SlowReadyAdapterFactory;

    impl AdapterFactory for SlowReadyAdapterFactory {
        fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
            ProviderCapabilities::new(AccountSwitchMode::Unsupported, false, false)
        }

        fn create(
            &mut self,
            _ctx: SessionContext,
            event_tx: mpsc::Sender<AdapterEvent>,
        ) -> Result<AdapterHandle> {
            let (cmd_tx, _cmd_rx) = mpsc::channel(8);
            let task = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                let _ = event_tx.send(AdapterEvent::Ready).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            Ok(AdapterHandle::with_cmd_tx(
                Box::new(task.abort_handle()),
                cmd_tx,
            ))
        }
    }

    #[tokio::test]
    async fn slow_adapter_start_does_not_block_other_control_plane_commands() {
        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _event_rx) = tokio::sync::broadcast::channel(64);
        let manager = SessionManager::new(
            store,
            cmd_rx,
            event_tx,
            3,
            Box::new(SlowReadyAdapterFactory),
        );
        let handle = SessionManagerHandle::new(cmd_tx);
        tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create("slow start".into(), "mock".into())
            .await
            .unwrap();

        let h_start = handle.clone();
        let sid_start = sid.clone();
        let start_task = tokio::spawn(async move { h_start.start(sid_start).await });

        tokio::time::sleep(Duration::from_millis(30)).await;
        let t0 = std::time::Instant::now();
        let list = handle.list().await.unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(list.len(), 1);
        assert!(
            elapsed < Duration::from_millis(150),
            "handle.list() stalled for {:?} while adapter was starting",
            elapsed
        );

        start_task.await.unwrap().unwrap();
    }

    struct FailingCreateOrStartFactory {
        fail_on_call: usize,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail_in_create: bool,
    }

    impl AdapterFactory for FailingCreateOrStartFactory {
        fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
            ProviderCapabilities::new(AccountSwitchMode::RequiresRestart, true, true)
        }

        fn create(
            &mut self,
            _ctx: SessionContext,
            event_tx: mpsc::Sender<AdapterEvent>,
        ) -> Result<AdapterHandle> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n == self.fail_on_call && self.fail_in_create {
                anyhow::bail!("simulated create failure");
            }
            let (cmd_tx, _cmd_rx) = mpsc::channel(8);
            let fail_start = n == self.fail_on_call && !self.fail_in_create;
            let task = tokio::spawn(async move {
                if fail_start {
                    let _ = event_tx
                        .send(AdapterEvent::StartFailed {
                            reason: "simulated start failure".into(),
                        })
                        .await;
                } else {
                    let _ = event_tx.send(AdapterEvent::Ready).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
            Ok(AdapterHandle::with_cmd_tx(
                Box::new(task.abort_handle()),
                cmd_tx,
            ))
        }
    }

    #[tokio::test]
    async fn failed_create_transitions_to_failed_and_releases_account_slot() {
        let acct_store = crate::account_manager::AccountStore::open_in_memory().unwrap();
        let mut acct_mgr = crate::account_manager::AccountManager::new(acct_store).unwrap();
        let aid = acct_mgr
            .register(crate::types::Account::new(
                "acct-1".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:TEST".into(),
                2,
                vec![],
            ))
            .unwrap();
        let acct_handle = AccountManagerHandle::new(acct_mgr);

        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _) = tokio::sync::broadcast::channel(64);
        let factory = FailingCreateOrStartFactory {
            fail_on_call: 1,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail_in_create: true,
        };
        let manager = SessionManager::new(store, cmd_rx, event_tx, 3, Box::new(factory))
            .with_account_manager_handle(acct_handle.clone());
        let handle = SessionManagerHandle::new(cmd_tx);
        tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create("fail create".into(), "mock".into())
            .await
            .unwrap();
        assert_eq!(
            acct_handle.lock().get(&aid).unwrap().active_session_count,
            1
        );

        assert!(handle.start(sid.clone()).await.is_err());
        let sess = handle.get(sid).await.unwrap().unwrap();
        assert_eq!(sess.state, SessionState::Failed);
        assert_eq!(
            acct_handle.lock().get(&aid).unwrap().active_session_count,
            0
        );
    }

    #[tokio::test]
    async fn failed_handoff_startup_releases_target_account_slot() {
        let acct_store = crate::account_manager::AccountStore::open_in_memory().unwrap();
        let mut acct_mgr = crate::account_manager::AccountManager::new(acct_store).unwrap();
        let aid1 = acct_mgr
            .register(crate::types::Account::new(
                "acct-1".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:TEST1".into(),
                2,
                vec![],
            ))
            .unwrap();
        let aid2 = acct_mgr
            .register(crate::types::Account::new(
                "acct-2".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:TEST2".into(),
                2,
                vec![],
            ))
            .unwrap();
        let acct_handle = AccountManagerHandle::new(acct_mgr);

        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _) = tokio::sync::broadcast::channel(64);
        let factory = FailingCreateOrStartFactory {
            fail_on_call: 2,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail_in_create: false,
        };
        let manager = SessionManager::new(store, cmd_rx, event_tx, 3, Box::new(factory))
            .with_account_manager_handle(acct_handle.clone());
        let handle = SessionManagerHandle::new(cmd_tx);
        tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create_with_context(
                "handoff fail".into(),
                "mock".into(),
                None,
                Some(aid1.clone()),
            )
            .await
            .unwrap();
        handle.start(sid.clone()).await.unwrap();

        assert!(handle.handoff(sid, Some(aid2.clone())).await.is_err());
        assert_eq!(
            acct_handle.lock().get(&aid1).unwrap().active_session_count,
            0
        );
        assert_eq!(
            acct_handle.lock().get(&aid2).unwrap().active_session_count,
            0
        );
    }

    struct CrashingWithQuestionFactory;

    impl AdapterFactory for CrashingWithQuestionFactory {
        fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
            ProviderCapabilities::new(AccountSwitchMode::Unsupported, false, false)
        }

        fn create(
            &mut self,
            _ctx: SessionContext,
            event_tx: mpsc::Sender<AdapterEvent>,
        ) -> Result<AdapterHandle> {
            let (cmd_tx, _cmd_rx) = mpsc::channel(8);
            let task = tokio::spawn(async move {
                let _ = event_tx.send(AdapterEvent::Ready).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = event_tx
                    .send(AdapterEvent::QuestionRaised {
                        prompt: "Need input?".into(),
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = event_tx
                    .send(AdapterEvent::Crashed {
                        exit_code: Some(1),
                        reason: Some("boom".into()),
                    })
                    .await;
            });
            Ok(AdapterHandle::with_cmd_tx(
                Box::new(task.abort_handle()),
                cmd_tx,
            ))
        }
    }

    #[tokio::test]
    async fn crashed_session_releases_slot_interactions_worktree_and_can_be_stopped_and_removed() {
        let acct_store = crate::account_manager::AccountStore::open_in_memory().unwrap();
        let mut acct_mgr = crate::account_manager::AccountManager::new(acct_store).unwrap();
        let aid = acct_mgr
            .register(crate::types::Account::new(
                "acct-crash".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:TEST".into(),
                1,
                vec![],
            ))
            .unwrap();
        let acct_handle = AccountManagerHandle::new(acct_mgr);

        let proj_store = crate::project_registry::ProjectStore::open_in_memory().unwrap();
        let mut proj_reg = crate::project_registry::ProjectRegistry::new(proj_store).unwrap();
        let pid = proj_reg
            .register(crate::types::Project::new(
                "proj".into(),
                "/tmp/proj".into(),
                Some("mock".into()),
                vec![],
                crate::types::WorkspacePolicy::WorktreePerSession,
            ))
            .unwrap();
        let proj_handle = ProjectRegistryHandle::new(proj_reg);

        let pstore = crate::policy_engine::PolicyStore::open_in_memory().unwrap();
        let pengine = crate::policy_engine::PolicyEngine::new(pstore).unwrap();
        let istore = crate::interaction_hub::InteractionStore::open_in_memory().unwrap();
        let ihub = crate::interaction_hub::InteractionHub::new(istore, pengine).unwrap();
        let hub_handle = InteractionHubHandle::new(ihub);

        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _) = tokio::sync::broadcast::channel(64);
        let manager = SessionManager::new(
            store,
            cmd_rx,
            event_tx,
            3,
            Box::new(CrashingWithQuestionFactory),
        )
        .with_account_manager_handle(acct_handle.clone())
        .with_project_registry_handle(proj_handle.clone())
        .with_interaction_hub(hub_handle.clone());
        let handle = SessionManagerHandle::new(cmd_tx);
        tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create_with_context(
                "crash cleanup".into(),
                "mock".into(),
                Some(pid.clone()),
                Some(aid.clone()),
            )
            .await
            .unwrap();
        handle.start(sid.clone()).await.unwrap();

        tokio::time::sleep(Duration::from_millis(120)).await;
        let sess = handle.get(sid.clone()).await.unwrap().unwrap();
        assert_eq!(sess.state, SessionState::Crashed);
        assert_eq!(
            acct_handle.lock().get(&aid).unwrap().active_session_count,
            0
        );
        assert!(hub_handle.lock().list_pending(Some(&sid)).is_empty());

        let ws = proj_handle
            .lock()
            .workspaces_for(&pid)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(ws.len(), 1);
        assert!(ws[0].reclaimed_at.is_some());

        // Crashed session can be stopped and removed cleanly, and project can be removed
        handle
            .stop(sid.clone(), Some("cleanup".into()))
            .await
            .unwrap();
        assert_eq!(
            handle.get(sid.clone()).await.unwrap().unwrap().state,
            SessionState::Stopped
        );
        handle.remove(sid).await.unwrap();
        assert!(proj_handle.lock().remove(&pid).is_ok());
    }

    struct QuestionThenReadyFactory;

    impl AdapterFactory for QuestionThenReadyFactory {
        fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
            ProviderCapabilities::new(AccountSwitchMode::RequiresRestart, true, true)
        }

        fn create(
            &mut self,
            _ctx: SessionContext,
            event_tx: mpsc::Sender<AdapterEvent>,
        ) -> Result<AdapterHandle> {
            let (cmd_tx, _cmd_rx) = mpsc::channel(8);
            let task = tokio::spawn(async move {
                let _ = event_tx.send(AdapterEvent::Ready).await;
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = event_tx
                    .send(AdapterEvent::QuestionRaised {
                        prompt: "Pending before handoff?".into(),
                    })
                    .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            Ok(AdapterHandle::with_cmd_tx(
                Box::new(task.abort_handle()),
                cmd_tx,
            ))
        }
    }

    #[tokio::test]
    async fn handoff_rejects_crashed_rebinds_idle_and_expires_pending_interactions() {
        let acct_store = crate::account_manager::AccountStore::open_in_memory().unwrap();
        let mut acct_mgr = crate::account_manager::AccountManager::new(acct_store).unwrap();
        let aid1 = acct_mgr
            .register(crate::types::Account::new(
                "a1".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:T1".into(),
                2,
                vec![],
            ))
            .unwrap();
        let aid2 = acct_mgr
            .register(crate::types::Account::new(
                "a2".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:T2".into(),
                2,
                vec![],
            ))
            .unwrap();
        let acct_handle = AccountManagerHandle::new(acct_mgr);

        let pstore = crate::policy_engine::PolicyStore::open_in_memory().unwrap();
        let pengine = crate::policy_engine::PolicyEngine::new(pstore).unwrap();
        let istore = crate::interaction_hub::InteractionStore::open_in_memory().unwrap();
        let ihub = crate::interaction_hub::InteractionHub::new(istore, pengine).unwrap();
        let hub_handle = InteractionHubHandle::new(ihub);

        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _) = tokio::sync::broadcast::channel(64);
        let manager = SessionManager::new(
            store,
            cmd_rx,
            event_tx,
            3,
            Box::new(QuestionThenReadyFactory),
        )
        .with_account_manager_handle(acct_handle.clone())
        .with_interaction_hub(hub_handle.clone());
        let handle = SessionManagerHandle::new(cmd_tx);
        tokio::spawn(async move { manager.run().await });

        // 1. Idle handoff routes cleanly via Path A rebind
        let idle_sid = handle
            .create_with_context("idle".into(), "mock".into(), None, Some(aid1.clone()))
            .await
            .unwrap();
        let rebound = handle
            .handoff(idle_sid.clone(), Some(aid2.clone()))
            .await
            .unwrap();
        assert_eq!(rebound, idle_sid);
        assert_eq!(
            handle.get(idle_sid.clone()).await.unwrap().unwrap().state,
            SessionState::Idle
        );
        assert_eq!(
            handle.get(idle_sid).await.unwrap().unwrap().account_id,
            Some(aid2.clone())
        );

        // 2. WaitingForHuman handoff expires predecessor pending interactions
        let live_sid = handle
            .create_with_context("waiting".into(), "mock".into(), None, Some(aid1.clone()))
            .await
            .unwrap();
        handle.start(live_sid.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            handle.get(live_sid.clone()).await.unwrap().unwrap().state,
            SessionState::WaitingForHuman
        );
        assert_eq!(hub_handle.lock().list_pending(Some(&live_sid)).len(), 1);

        let succ_sid = handle
            .handoff(live_sid.clone(), Some(aid2.clone()))
            .await
            .unwrap();
        assert_ne!(succ_sid, live_sid);
        assert!(hub_handle.lock().list_pending(Some(&live_sid)).is_empty());

        // 3. Crashed handoff is rejected cleanly without emitting HandOffStarted
        let store2 = EventStore::open_in_memory().unwrap();
        let (cmd_tx2, cmd_rx2) = mpsc::channel(32);
        let (event_tx2, _) = tokio::sync::broadcast::channel(64);
        let mgr2 = SessionManager::new(
            store2,
            cmd_rx2,
            event_tx2,
            3,
            Box::new(CrashingWithQuestionFactory),
        )
        .with_account_manager_handle(acct_handle.clone());
        let h2 = SessionManagerHandle::new(cmd_tx2);
        tokio::spawn(async move { mgr2.run().await });
        let crashed_sid = h2
            .create_with_context("crashed".into(), "mock".into(), None, Some(aid1))
            .await
            .unwrap();
        h2.start(crashed_sid.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(
            h2.get(crashed_sid.clone()).await.unwrap().unwrap().state,
            SessionState::Crashed
        );
        assert!(h2.handoff(crashed_sid.clone(), Some(aid2)).await.is_err());
        let evts = h2.query_events(Some(crashed_sid), None).await.unwrap();
        assert!(!evts
            .iter()
            .any(|e| e.kind == EventKind::SessionHandOffStarted));
    }

    #[tokio::test]
    async fn shutdown_stops_active_sessions_and_reclaims_workspaces() {
        let proj_store = crate::project_registry::ProjectStore::open_in_memory().unwrap();
        let mut proj_reg = crate::project_registry::ProjectRegistry::new(proj_store).unwrap();
        let pid = proj_reg
            .register(crate::types::Project::new(
                "shutdown-proj".into(),
                "/tmp/shutdown-proj".into(),
                Some("mock".into()),
                vec![],
                crate::types::WorkspacePolicy::WorktreePerSession,
            ))
            .unwrap();
        let proj_handle = ProjectRegistryHandle::new(proj_reg);

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.db");
        let store = EventStore::open(&db_path).unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (event_tx, _) = tokio::sync::broadcast::channel(64);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let manager = SessionManager::new(
            store,
            cmd_rx,
            event_tx,
            3,
            Box::new(RecordingAdapterFactory {
                commands: Arc::clone(&recorded),
            }),
        )
        .with_project_registry_handle(proj_handle.clone());
        let handle = SessionManagerHandle::new(cmd_tx);
        let mgr_task = tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create_with_context("active".into(), "mock".into(), Some(pid.clone()), None)
            .await
            .unwrap();
        handle.start(sid.clone()).await.unwrap();

        handle.shutdown().await.unwrap();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), mgr_task)
            .await
            .unwrap()
            .unwrap();

        let ws = proj_handle
            .lock()
            .workspaces_for(&pid)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(ws.len(), 1);
        assert!(ws[0].reclaimed_at.is_some());

        // Reopen store and verify SessionStopped was persisted
        let ro = EventStore::open_read_only(&db_path).unwrap();
        let evts = ro.query(0, Some(&sid), None).unwrap();
        assert!(evts.iter().any(|e| e.kind == EventKind::SessionStopped));
    }

    #[tokio::test]
    async fn session_events_carry_project_and_account_metadata_for_subscription_filters() {
        use crate::account_manager::AccountStore;
        use crate::project_registry::ProjectStore;
        use crate::types::{Account, Confidence, Project, SubscriptionFilter, WorkspacePolicy};

        struct OutputEmittingFactory;
        impl AdapterFactory for OutputEmittingFactory {
            fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
                ProviderCapabilities::new(AccountSwitchMode::RequiresRestart, true, true)
            }
            fn create(
                &mut self,
                _ctx: SessionContext,
                event_tx: mpsc::Sender<AdapterEvent>,
            ) -> Result<AdapterHandle> {
                let task = tokio::spawn(async move {
                    let _ = event_tx.send(AdapterEvent::Ready).await;
                    let _ = event_tx
                        .send(AdapterEvent::OutputChunk {
                            text: "agent output line\n".into(),
                            confidence: Confidence::High,
                        })
                        .await;
                    std::future::pending::<()>().await;
                });
                Ok(AdapterHandle::new(Box::new(task.abort_handle())))
            }
        }

        let proj_store = ProjectStore::open_in_memory().unwrap();
        let mut proj_reg = ProjectRegistry::new(proj_store).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let pid = proj_reg
            .register(Project::new(
                "p-meta".into(),
                repo.to_string_lossy().into_owned(),
                Some("mock".into()),
                vec![],
                WorkspacePolicy::Shared,
            ))
            .unwrap();
        let proj_handle = ProjectRegistryHandle::new(proj_reg);

        let acct_store = AccountStore::open_in_memory().unwrap();
        let mut acct_mgr = AccountManager::new(acct_store).unwrap();
        let aid = acct_mgr
            .register(Account::new(
                "acct-meta".into(),
                "mock".into(),
                vec!["mock".into()],
                "env:MOCK_KEY".into(),
                2,
                vec![],
            ))
            .unwrap();
        let acct_handle = AccountManagerHandle::new(acct_mgr);

        let store = EventStore::open_in_memory().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(64);
        let manager =
            SessionManager::new(store, cmd_rx, event_tx, 2, Box::new(OutputEmittingFactory))
                .with_project_registry_handle(proj_handle)
                .with_account_manager_handle(acct_handle);
        let handle = SessionManagerHandle::new(cmd_tx);
        let mgr_task = tokio::spawn(async move { manager.run().await });

        let sid = handle
            .create_with_context(
                "hello meta".into(),
                "mock".into(),
                Some(pid.clone()),
                Some(aid.clone()),
            )
            .await
            .unwrap();
        handle.start(sid.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        let f_proj = SubscriptionFilter {
            project_id: Some(pid),
            ..Default::default()
        };
        let f_acct = SubscriptionFilter {
            account_id: Some(aid),
            ..Default::default()
        };

        let mut matched_state = false;
        let mut matched_output = false;
        while let Ok(ev) = event_rx.try_recv() {
            if ev.session_id.as_ref() == Some(&sid) {
                assert!(f_proj.matches(&ev), "project filter dropped {:?}", ev.kind);
                assert!(f_acct.matches(&ev), "account filter dropped {:?}", ev.kind);
                if ev.kind == EventKind::StateChanged {
                    matched_state = true;
                }
                if ev.kind == EventKind::AgentOutputReceived {
                    matched_output = true;
                }
            }
        }
        assert!(
            matched_state,
            "expected StateChanged to match project/account filters"
        );
        assert!(
            matched_output,
            "expected AgentOutputReceived to match project/account filters"
        );

        handle.shutdown().await.unwrap();
        drop(handle);
        let _ = mgr_task.await;
    }

    #[tokio::test]
    async fn replay_preserves_timestamps_skips_missing_id_and_applies_switch_and_snapshot() {
        use chrono::TimeZone;
        let t_create = chrono::Utc.with_ymd_and_hms(2026, 2, 1, 10, 0, 0).unwrap();
        let t_work = chrono::Utc.with_ymd_and_hms(2026, 2, 1, 10, 1, 0).unwrap();
        let t_switch = chrono::Utc.with_ymd_and_hms(2026, 2, 1, 10, 2, 0).unwrap();
        let t_snap = chrono::Utc.with_ymd_and_hms(2026, 2, 1, 10, 3, 0).unwrap();

        let sid = Id::from("sess-replay-1");
        let mut store = EventStore::open_in_memory().unwrap();

        // Orphaned SessionCreated without session_id must be skipped instead of fabricating Id::new()
        let mut bad_create = AgentEvent::new(
            EventKind::SessionCreated,
            None,
            json!({"task_description": "bad", "agent_type": "mock"}),
            "test",
        );
        store.append(&mut bad_create).unwrap();

        let mut ev_create = AgentEvent::new(
            EventKind::SessionCreated,
            Some(sid.clone()),
            json!({"task_description": "ok", "agent_type": "mock"}),
            "test",
        );
        ev_create.timestamp = t_create;
        store.append(&mut ev_create).unwrap();

        let mut ev_start = AgentEvent::new(
            EventKind::StateChanged,
            Some(sid.clone()),
            json!({"from": "idle", "to": "starting"}),
            "test",
        );
        ev_start.timestamp = t_create;
        store.append(&mut ev_start).unwrap();

        let mut ev_work = AgentEvent::new(
            EventKind::StateChanged,
            Some(sid.clone()),
            json!({"from": "starting", "to": "working"}),
            "test",
        );
        ev_work.timestamp = t_work;
        store.append(&mut ev_work).unwrap();

        let mut ev_switch = AgentEvent::new(
            EventKind::AccountSwitchCompleted,
            Some(sid.clone()),
            json!({"old_account_id": "a1", "new_account_id": "a2"}),
            "test",
        );
        ev_switch.timestamp = t_switch;
        store.append(&mut ev_switch).unwrap();

        let mut ev_snap = AgentEvent::new(
            EventKind::SessionSnapshotCreated,
            Some(sid.clone()),
            json!({"snapshot_id": "snap-42", "version": 1, "summary": "s"}),
            "test",
        );
        ev_snap.timestamp = t_snap;
        store.append(&mut ev_snap).unwrap();

        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let (event_tx, _) = tokio::sync::broadcast::channel(4);
        let mut mgr = SessionManager::new(
            store,
            cmd_rx,
            event_tx,
            1,
            Box::new(RecordingAdapterFactory {
                commands: Arc::new(Mutex::new(Vec::new())),
            }),
        );
        mgr.replay_read_only().unwrap();
        drop(cmd_tx);

        assert_eq!(mgr.sessions().len(), 1);
        let s = mgr.sessions()[0];
        assert_eq!(s.id, sid);
        assert_eq!(s.created_at, t_create);
        assert_eq!(s.started_at, Some(t_work));
        assert_eq!(s.updated_at, t_snap);
        assert_eq!(s.account_id, Some(Id::from("a2")));
        assert_eq!(s.context_snapshot_id, Some(Id::from("snap-42")));
    }
}
