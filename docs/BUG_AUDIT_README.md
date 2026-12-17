# AgentControl Workspace Bug Audit Checklist

Comprehensive bug audit todo checklist for the AgentControl workspace, organized by priority (`PRIORITY 1` through `PRIORITY 4`) and covering all **47 numbered items** (`1`–`47`) plus **48 individual sub-items** across grouped items `41` (`41.1`–`41.4`), `44` (`44.1`–`44.9`), `45` (`45.1`–`45.17`), `46` (`46.1`–`46.8`), and `47` (`47.1`–`47.10`) — **95 checkboxes total**.

## How to Use This Checklist

- Each numbered item (`1`–`47`) and each sub-item (`41.1`–`41.4`, `44.1`–`44.9`, `45.1`–`45.17`, `46.1`–`46.8`, `47.1`–`47.10`) has an unchecked GitHub-Flavored Markdown task checkbox (`- [ ]`).
- Mark `- [ ]` as `- [x]` once the corresponding fix and regression tests are implemented and verified (`cargo check --workspace --all-targets` with 0 warnings and `cargo test --workspace`).
- For grouped items (`41`, `44`, `45`, `46`, `47`), check off each individual sub-item as it is resolved, then mark the parent item complete once all of its sub-items are checked.

---

## PRIORITY 1: Daemon-Crashing, Daemon-Wedging, & Daemon-Corrupting Bugs (`ac-core` & Cross-Component)

- [x] **1. [CRITICAL - Daemon Panic / Lock Poisoning Cascade] `std::sync::Mutex` / `RwLock` `.unwrap()` across `SessionManager`, `ipc.rs`, `ws.rs`, `web.rs`, and `notifications.rs`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/session/manager.rs` (lines `277, 526, 537, 560, 571, 586, 610, 678, 713, 747, 1012, 1032, 1039, 1084, 1191, 1201, 1207, 1261, 1337, 1394, 1398, 1463, 1474, 1529, 1553, 1687, 1718, 1944, 2005, 2078, 2125, 2157, 2184, 2200` in `SessionManager` methods)
    - `crates/ac-core/src/ipc.rs` (lines `537, 563, 573, 910, 917, 933, 944, 960, 976, 1008, 1085, 1156, 1163, 1174, 1187, 1199, 1224, 1236, 1248, 1312, 1315, 1328, 1331, 1625, 1641, 1783, 1918`)
    - `crates/ac-core/src/web.rs` (lines `772, 783, 797` in `build_overview`; line `856` in `handle_diff_route`)
    - `crates/ac-core/src/ws.rs` (`TokenRegistry`: lines `54, 60, 65, 70, 75`; `handle_ws_connection` `auth_scope_cell`: lines `210, 229, 258`)
    - `crates/ac-core/src/notifications.rs:579` (`NotificationDispatcher::is_in_cooldown`)
    - Reference recovery pattern: `crates/ac-core/src/adapter/pty.rs:621` (`unwrap_or_else(|e| e.into_inner())`)
  - **Root Cause:** Shared daemon handles (`AccountManagerHandle`, `ProjectRegistryHandle`, `InteractionHubHandle`, `PolicyEngineHandle`, `TokenRegistry`, `NotificationDispatcher::cooldowns`) wrap `std::sync::Mutex`/`RwLock` and unconditionally call `.lock().unwrap()` / `.read().unwrap()` / `.write().unwrap()` (unlike `crates/ac-core/src/adapter/pty.rs:621` which recovers via `into_inner()`).
  - **Trigger & Impact:** Any panic while holding one of these locks (e.g., Bug #2 below) poisons the mutex; every subsequent `SessionManager` command, IPC/WS/Web handler, or notification dispatch touching that lock panics with `PoisonError`, crashing `SessionManager::run` and cascading across request tasks.
  - **Fix Steps:**
    1. Add lock-access helper methods on `AccountManagerHandle`, `ProjectRegistryHandle`, `InteractionHubHandle`, `PolicyEngineHandle`, `TokenRegistry`, and `NotificationDispatcher` (or migrate shared handles to `tokio::sync::Mutex` where appropriate).
    2. Replace every raw `.lock().unwrap()`, `.read().unwrap()`, and `.write().unwrap()` in `crates/ac-core/src/session/manager.rs`, `crates/ac-core/src/ipc.rs`, `crates/ac-core/src/web.rs`, `crates/ac-core/src/ws.rs`, and `crates/ac-core/src/notifications.rs` with `.unwrap_or_else(|e| { warn!(...); e.into_inner() })` or structured `InternalError` error propagation so one thread panic cannot poison and cascade across the daemon.
    3. Add unit tests verifying that a poisoned handle lock recovers cleanly without panicking subsequent callers.

- [x] **2. [CRITICAL - Daemon Panic] Out-of-bounds / non-UTF-8-boundary slice panic in `ProjectRegistry::resolve_workspace`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/project_registry.rs:399` (`ProjectRegistry::resolve_workspace`, `branch: Some(format!("session/{}", &session_id.0[..8]))`)
  - **Root Cause:** On `WorkspacePolicy::WorktreePerSession`, branch creation runs `branch: Some(format!("session/{}", &session_id.0[..8]))` without checking `session_id.0.len() >= 8` or `is_char_boundary(8)`.
  - **Trigger & Impact:** `SessionManager::cmd_create` currently generates 26-char ASCII ULIDs (`Id::new()`), but `resolve_workspace` is `pub` and accepts arbitrary `&Id`; any caller passing an ID `< 8` bytes or with a multi-byte UTF-8 character spanning byte 8 panics while holding `ProjectRegistryHandle`'s `Mutex`, crashing the call and poisoning the mutex across the entire daemon.
  - **Fix Steps:**
    1. Replace `&session_id.0[..8]` in `crates/ac-core/src/project_registry.rs:399` with `let short: String = session_id.0.chars().take(8).collect();` (or validate ASCII / check `is_char_boundary`) and guard against empty `session_id.0` before formatting `session/{short}`.
    2. Add unit tests in `project_registry.rs` exercising `resolve_workspace` with short IDs (`< 8` bytes) and multi-byte UTF-8 `Id` values.

- [x] **3. [CRITICAL - Daemon OOM Crash] Unbounded IPC line reader in `ipc::handle_connection`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ipc.rs:351-354` (`handle_connection`, vs bounded checks in `crates/ac-core/src/web.rs:47-48`)
  - **Root Cause:** `let reader = BufReader::new(read_half); let mut lines = reader.lines(); while let Some(line) = lines.next_line().await?` reads until `\n` with no maximum line/frame byte limit (unlike `crates/ac-core/src/web.rs:47-48` which enforces `MAX_HEADER_BYTES` and `MAX_BODY_BYTES`).
  - **Trigger & Impact:** Any local IPC client streaming bytes without a newline causes `BufReader::lines()` to allocate unbounded memory until the OS kills `agentcontrold` (OOM).
  - **Fix Steps:**
    1. Define a `MAX_IPC_LINE_BYTES` constant (e.g., 4 MiB) in `crates/ac-core/src/ipc.rs`.
    2. Replace `BufReader::new(read_half).lines()` in `handle_connection` with a bounded line reader using `tokio::io` (e.g., `AsyncBufReadExt::read_until(b'\n', &mut buf)` wrapped with `.take((MAX_IPC_LINE_BYTES + 1) as u64)`).
    3. Return a `ValidationError` / `PayloadTooLarge` response and close the connection whenever an incoming line exceeds `MAX_IPC_LINE_BYTES`.
    4. Add an integration test verifying oversized newline-less IPC payloads are rejected without unbounded allocation.

- [x] **4. [CRITICAL - Daemon OOM Crash / DoS] Unbounded `Content-Length` heap allocation on `0.0.0.0` listener in `BrowserLogin::wait_for_callback`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/agy_auth.rs:1058` (`BrowserLogin::start`)
    - `crates/ac-core/src/agy_auth.rs:1167-1179` (`BrowserLogin::wait_for_callback`)
  - **Root Cause:** `BrowserLogin::start` binds on `0.0.0.0:0`. In `POST /submit`, `content_len` is parsed from `Content-Length` with no upper bound, followed immediately by `let needed = content_len - body_str.len(); let mut extra = vec![0u8; needed];`.
  - **Trigger & Impact:** Any local or LAN peer sending `POST /submit` with a huge `Content-Length` (e.g., `999999999999999`) triggers an immediate OOM allocation panic/abort in the process running `BrowserLogin`.
  - **Fix Steps:**
    1. Define a strict `MAX_SUBMIT_BODY_BYTES` constant (e.g., 64 KiB) in `crates/ac-core/src/agy_auth.rs`.
    2. Reject `Content-Length > MAX_SUBMIT_BODY_BYTES` with HTTP `413 Payload Too Large` and close the socket before allocating any buffer.
    3. Read remaining body bytes incrementally in bounded chunks (e.g., 4 KiB via `tokio::io::AsyncReadExt::take`) rather than allocating `vec![0u8; needed]` upfront.
    4. Restrict binding to `127.0.0.1:0` unless cross-device portal sharing is explicitly requested, while keeping `0.0.0.0:0` strictly bounded.

- [x] **5. [CRITICAL - Daemon/Process Panic] `chrono::Duration::seconds` / timestamp overflow panic in `AgyToken::from_google_response`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/agy_auth.rs:200, 206` (`AgyToken::from_google_response`)
  - **Root Cause:** `let expires_in = v.get("expires_in").and_then(Value::as_i64).unwrap_or(0);` followed by `(now + chrono::Duration::seconds(expires_in)).to_rfc3339()`. `chrono::Duration::seconds` panics when `|expires_in| > i64::MAX / 1000`, and `now + ...` panics if the sum overflows `DateTime<Utc>`.
  - **Trigger & Impact:** Reachable via malformed legacy credential JSON (`load_credential` -> `classify_material`) during daemon preflight/launch or via an out-of-range OAuth `expires_in`, crashing the daemon or CLI/TUI process.
  - **Fix Steps:**
    1. Replace `chrono::Duration::seconds(expires_in)` + `now + ...` in `crates/ac-core/src/agy_auth.rs:200-206` with `chrono::Duration::try_seconds(expires_in)` and `now.checked_add_signed(dur)`.
    2. Clamp negative/out-of-range durations or return `Err("invalid expires_in".to_string())` cleanly instead of panicking.
    3. Add unit tests covering `i64::MAX`, `i64::MIN`, and `DateTime<Utc>` overflow `expires_in` inputs.

- [x] **6. [CRITICAL - Daemon Zombie / Silent Control-Plane Death] Unmonitored `SessionManager::run` and listener tasks in `main.rs`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/main.rs:214, 221, 231, 288, 328, 347` (`async_main`)
    - `crates/ac-core/src/session/manager.rs:2299` (`SessionManagerHandle` error `"Session manager is not running"`)
    - `crates/ac-core/src/ipc.rs:107-110` (`IpcServer::run`)
    - `crates/ac-core/src/ws.rs:171-174` (`WsServer::run`)
    - `crates/ac-core/src/web.rs:228-231` (`WebCompanionServer::run`)
  - **Root Cause:** `tokio::spawn(async move { manager.run().await });` (`214`) discards the `JoinHandle` completely. `ipc_handle` (`231`), `notif_handle` (`221`), `ws_handle` (`288`), and `web_handle` (`328`) are never awaited/monitored until `wait_for_shutdown_signal().await` (`347`).
  - **Trigger & Impact:** If `SessionManager::run` panics or exits, `agentcontrold` stays alive as a zombie process where all session RPCs fail with `"Session manager is not running"` (`crates/ac-core/src/session/manager.rs:2299`). Similarly, if `IpcServer::run` (`crates/ac-core/src/ipc.rs:107-110`), `WsServer::run` (`crates/ac-core/src/ws.rs:171-174`), or `WebCompanionServer::run` (`crates/ac-core/src/web.rs:228-231`) breaks on an accept error or panics, the daemon stays alive unable to accept connections.
  - **Fix Steps:**
    1. Capture `let mgr_task = tokio::spawn(async move { manager.run().await });` in `crates/ac-core/src/main.rs:214`.
    2. Use `tokio::select!` in `async_main` to concurrently await `wait_for_shutdown_signal()`, `mgr_task`, `ipc_handle`, and `notif_handle` (plus `ws_handle`/`web_handle`), triggering orderly daemon shutdown and returning a non-zero exit error if `SessionManager::run` or `IpcServer::run` exits or panics unexpectedly.
    3. In `IpcServer::run`, `WsServer::run`, and `WebCompanionServer::run`, distinguish transient `EMFILE`/`ENFILE`/`ECONNRESET` accept errors (log warning and sleep briefly) from fatal errors instead of `break`ing out of the accept loop on the first error.

- [x] **7. [CRITICAL - Daemon 100% CPU Hang] Infinite spin loop on closed broadcast channel in WebSocket event forwarding**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ws.rs:273-288` (`handle_ws_connection`)
    - `crates/ac-core/src/web.rs:1033-1048` (`handle_ws_upgrade`)
    - Reference pattern: `crates/ac-core/src/ipc.rs:425-428`
  - **Root Cause:** Both `tokio::select!` loops poll `sub_rx` via `Some(rx) => rx.recv().await.ok()`. `.ok()` turns `Err(RecvError::Closed)` into `None` without clearing `sub_rx = None` or exiting the loop (unlike `crates/ac-core/src/ipc.rs:425-428`).
  - **Trigger & Impact:** If `event_tx` closes (e.g., if `SessionManager` drops/panics) while a WebSocket client has an active subscription, `rx.recv().await` immediately returns `Closed` on every iteration without yielding, spinning the Tokio task at 100% CPU forever.
  - **Fix Steps:**
    1. Replace `rx.recv().await.ok()` in both `crates/ac-core/src/ws.rs:273-288` and `crates/ac-core/src/web.rs:1033-1048` with an explicit match on `Result<AgentEvent, broadcast::error::RecvError>`.
    2. On `Ok(event)`, forward if matched by `current_filter`; on `Err(RecvError::Lagged(n))`, log a warning and continue; on `Err(RecvError::Closed)`, set `sub_rx = None; current_filter = None;` (or close the WebSocket cleanly) so `futures_util::future::pending().await` is awaited instead of spinning.
    3. Add a unit/integration test dropping `event_tx` while a WS client is subscribed and verifying the connection exits or idles without spinning.

- [x] **8. [CRITICAL - Daemon State Corruption] `ac events replay` opens live `events.db` RW and appends bogus `Crashed` events**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/bin/ac.rs:912-932` (`EventsCmd::Replay`)
    - `crates/ac-core/src/session/manager.rs:222-255` (`SessionManager::recover_from_store`)
    - `crates/ac-core/src/event_store.rs:34-48` (`EventStore::open`)
  - **Root Cause:** `ac events replay` opens the active `events.db` via `EventStore::open` (read-write, no `busy_timeout`) and runs `SessionManager::recover_from_store()`, which transitions every non-terminal session to `SessionState::Crashed` by appending `StateChanged { to: "crashed" }` into `events.db`.
  - **Trigger & Impact:** Running `ac events replay` while `agentcontrold` has live sessions corrupts the persisted event log with fake `Crashed` transitions (desyncing `events.db` from live daemon state) and risks `SQLITE_BUSY` errors in the daemon.
  - **Fix Steps:**
    1. Add `EventStore::open_read_only(path)` in `crates/ac-core/src/event_store.rs` using `OpenFlags::SQLITE_OPEN_READ_ONLY` + `busy_timeout`, skipping schema DDL writes and `verify_sequence_integrity` mutations.
    2. Add a non-mutating `SessionManager::replay_read_only(&store)` (or `dry_run: bool` parameter on recovery) in `crates/ac-core/src/session/manager.rs` that reconstructs session states in memory without calling `do_transition(..., SessionState::Crashed, ...)` or appending events to `events.db`.
    3. Update `EventsCmd::Replay` in `crates/ac-cli/src/bin/ac.rs:912-932` to use `EventStore::open_read_only` and `replay_read_only`, and add a regression test asserting `events.db` row count/sequence is unchanged after `ac events replay`.

- [x] **9. [CRITICAL - Security / Unauthenticated RCE] Cross-Site WebSocket Hijacking with default `Admin` scope**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ws.rs:181-265` (`handle_ws_connection`)
    - Reference CSRF checks: `crates/ac-core/src/web.rs:387-429, 740` (`check_host_csrf`, `check_origin_csrf`, `is_loopback_host`, `is_allowed_origin`)
  - **Root Cause:** `accept_hdr_async` validates neither `Origin` nor `Host` (unlike `crates/ac-core/src/web.rs:387-429, 740`). When `token_registry.is_empty()` (`crates/ac-core/src/ws.rs:263-265`, default when neither `AC_WS_TOKEN` nor `ws_auth_token_path` is set), `current_scope` defaults to `Some(TokenScope::Admin)`.
  - **Trigger & Impact:** With `ws_enabled = true` and no tokens configured, any website visited in a browser can connect to `ws://127.0.0.1:4242/` and invoke `session.run` (`agent_type: "bash"` / `"agy"`), executing arbitrary local commands.
  - **Fix Steps:**
    1. In `crates/ac-core/src/ws.rs`'s `accept_hdr_async` callback, validate `Host` against loopback (`127.0.0.1`, `localhost`, `[::1]`) matching the bound port, and validate `Origin` (rejecting cross-origin browser `Origin` headers unless matching loopback or explicitly authenticated with a token).
    2. Require an auto-generated ephemeral/persisted auth token or disable the unauthenticated `TokenScope::Admin` fallback when `ws_enabled = true` (or restrict unauthenticated local non-browser connections when no token is configured and reject any request carrying a foreign `Origin`).
    3. Add security tests verifying cross-origin WebSocket handshakes (`Origin: https://evil.example`) and non-loopback `Host` headers are rejected with HTTP 403.

---

## PRIORITY 2: High-Severity Bugs (Runtime Failures, Stalls, Data/State Desync, Security, TUI Panics)

- [x] **10. [HIGH - Control-Plane Stall] 5-second adapter startup `.await` & blocking sync I/O inside `SessionManager` & Tokio workers**
  - **Locations & Symbols:**
    - `crates/ac-core/src/session/manager.rs:478, 804-811, 1020, 1167, 1773-1780` (`SessionManager::handle_cmd`, `spawn_adapter`, `cmd_stop`, `cmd_query_events`, `cmd_handoff_internal`)
    - `crates/ac-core/src/ipc.rs:511, 710, 1060-1092, 1685, 1772, 1897, 2082` (`dispatch_request_with_config` / handlers calling blocking `PresetStore`, `discover_all_conversations`, `read_conversation_history`, `import_conversation_to_profile`, `stage_account_removal`, `agy_auth`)
    - `crates/ac-core/src/web.rs:804, 885` (`build_overview`, `handle_diff_route`)
  - **Root Cause:** `spawn_adapter` (`manager.rs:804-811`) and `cmd_handoff_internal` (`manager.rs:1773-1780`) await `rx.recv()` with a 5-second timeout inline inside `SessionManager::run`'s single-threaded command loop, and `SessionManager`, `ipc.rs`, and `web.rs` call synchronous SQLite, filesystem (`sync_profile_back`, `PresetStore::load_default`, `ws_path.is_dir()`), and OAuth/conversation I/O directly on Tokio worker threads.
  - **Trigger & Impact:** A slow or hung adapter startup stalls all daemon session commands (`list`, `stop`, `steer`, `approve`, `status`) for up to 5 seconds, and blocking sync I/O in `ipc.rs`/`web.rs` starves Tokio async worker threads under concurrent load.
  - **Fix Steps:**
    1. Move the 5-second adapter ready-wait out of `SessionManager::run`'s synchronous command loop: record a pending startup `oneshot::Sender` + per-session startup timeout task, and complete it asynchronously when `AdapterEvent::Ready` / `StartFailed` arrives on `adapter_event_rx`.
    2. Offload blocking SQLite, filesystem, and OAuth/conversation operations (`sync_profile_back`, `PresetStore::load_default`, `discover_all_conversations`, `read_conversation_history`, `import_conversation_to_profile`, `stage_account_removal`, `ws_path.is_dir()`, `EventStore::query`) onto `tokio::task::spawn_blocking`.

- [x] **11. [HIGH - State & Concurrency Slot Leak] Session stuck in `Starting` and account load leaked when `adapter_factory.create` or handoff fails**
  - **Locations & Symbols:**
    - `crates/ac-core/src/session/manager.rs:797-800, 1718, 1756-1770, 1849-1888` (`SessionManager::spawn_adapter`, `cmd_handoff_internal`)
  - **Root Cause:** `spawn_adapter` transitions the session to `SessionState::Starting` (`797`) before calling `self.adapter_factory.create(ctx, adapter_event_tx)?` (`800`); if `create` returns `Err`, `?` returns early leaving the session stuck in `Starting` with account concurrency slots held. Similarly, `cmd_handoff_internal` increments `target_account_id` load (`1718`), transitions `successor_id` to `Starting` (`1756`), and on `create()` failure (`1770`) or `StartFailed`/timeout (`1849-1888`) fails to decrement/reconcile `target_account_id`'s `active_session_count` (and leaves `successor_id` in `Starting` if `create()` errors).
  - **Trigger & Impact:** Any adapter spawn failure (`create` error, binary missing, or startup timeout during handoff) permanently leaks concurrency slots on the target account and strands sessions in `Starting`, eventually exhausting `concurrency_cap` and blocking new sessions.
  - **Fix Steps:**
    1. In `crates/ac-core/src/session/manager.rs:800` (`spawn_adapter`), match on `self.adapter_factory.create(ctx, adapter_event_tx)`: on `Err(e)`, transition the session to `SessionState::Failed` and call `self.reconcile_account_loads()`.
    2. In `cmd_handoff_internal` (`1770` and `1849-1888`), handle `create()` failure as well as `StartFailed` and timeout by transitioning `successor_id` to `SessionState::Failed`, emitting `SessionHandOffFailed`/`AccountSwitchFailed`, AND calling `self.reconcile_account_loads()` so `target_account_id`'s incremented `active_session_count` is released.
    3. Add unit tests verifying account `active_session_count` returns to 0 after failed `create()` and failed handoff startup.

- [x] **12. [HIGH - Lifecycle / Workspace Leak] `Crashed` sessions cannot be stopped, leak concurrency slots, and strand `Worktree` workspaces**
  - **Locations & Symbols:**
    - `crates/ac-core/src/session/manager.rs:266-279, 960-1054, 1056-1103, 1964-1973` (`reconcile_account_loads`, `cmd_stop`, `cmd_remove`, `AdapterEvent::Crashed`)
    - `crates/ac-core/src/session/state_machine.rs:53-58` (`is_valid_transition`)
  - **Root Cause:** `SessionState::Crashed` is non-terminal (`is_terminal()` only matches `Stopped | Failed | HandedOff`), so `reconcile_account_loads` (`266-279`) continues counting `Crashed` sessions toward `active_session_count`. Meanwhile, `state_machine::is_valid_transition` (`53-58`) has no `(Crashed, Stopping)` or `(Crashed, Stopped)` edge, so `cmd_stop` fails (`987`), `AdapterEvent::Crashed` (`1964-1973`) never reclaims `Worktree` workspaces or expires pending interactions, and `cmd_remove` (`1056-1103`) skips workspace reclamation when `cmd_stop` fails or `is_terminal()` is true.
  - **Trigger & Impact:** Whenever an agent process crashes, its session cannot be stopped via `session.stop`, holds its account concurrency slot until `session.remove` (and never releases its git worktree on `Crashed` or `remove` after `Failed`/`Stopped` if not already reclaimed), stranding worktree directories and pending interactions.
  - **Fix Steps:**
    1. Update `crates/ac-core/src/session/state_machine.rs:53-58` (`is_valid_transition`) to allow `(Crashed, Stopping)` / `(Crashed, Stopped)` (or handle `Crashed -> Stopped` in `cmd_stop`) so operators can explicitly stop crashed sessions.
    2. In `AdapterEvent::Crashed` (`manager.rs:1964-1973`), expire pending interactions via `interaction_hub.expire_session_interactions` and reclaim `Worktree` workspaces (or reclaim in `cmd_remove` unconditionally for non-handed-off workspaces), and verify `reconcile_account_loads` accounts for `Crashed` sessions consistently with slot policy.
    3. Add tests for crashing an adapter, stopping/removing the `Crashed` session, and verifying concurrency slots, interactions, and worktrees are cleaned up.

- [x] **13. [HIGH - Handoff Corruption] `cmd_handoff_internal` corrupts `Idle`/`Crashed` sessions and strands pending interactions**
  - **Locations & Symbols:**
    - `crates/ac-core/src/session/manager.rs:1438-1447, 1518-1689` (`cmd_handoff`, `cmd_handoff_internal`)
  - **Root Cause:** `cmd_handoff` and `cmd_handoff_internal` only reject `session.state.is_terminal()`, allowing `Idle`, `Crashed`, or `Stopping` sessions to enter `cmd_handoff_internal`. Calling `do_transition(&predecessor_id, SessionState::Stopping, "system")` (`1676`) fails on `Idle`/`Crashed` AFTER stopping the adapter (`1672`) and creating the snapshot, leaving the session and account state corrupted; furthermore, step 5 (`1670-1689`) never expires pending interactions on `predecessor_id` and never calls `sync_profile_back` for `old_account_id`.
  - **Trigger & Impact:** Requesting a handoff on an `Idle` or `Crashed` session (or a session with pending approval/question interactions) fails mid-handoff after stopping any adapter or leaves unresolved interactions orphaned under the `HandedOff` predecessor and drops refreshed Antigravity tokens.
  - **Fix Steps:**
    1. In `crates/ac-core/src/session/manager.rs:1518`, validate that the predecessor is in a live handoff-eligible state (`Working`, `Paused`, `WaitingForHuman`, or `Starting` as appropriate) rather than `Idle`, `Crashed`, `Stopping`, or terminal (routing `Idle` via `cmd_switch_account` Path A).
    2. In `cmd_handoff_internal` step 5 (`1670-1689`), expire pending interactions on `predecessor_id` via `interaction_hub.expire_session_interactions(&predecessor_id)` and call `agy_auth::sync_profile_back` for `old_account_id` before transitioning the predecessor to `HandedOff`.
    3. Add handoff tests covering `Idle`/`Crashed` rejection and pending interaction expiration during handoff.

- [x] **14. [HIGH - Shutdown Data Loss] Daemon shutdown aborts listeners without stopping `SessionManager` or active sessions**
  - **Locations & Symbols:**
    - `crates/ac-core/src/main.rs:347-376` (`async_main` cleanup section)
  - **Root Cause:** After `wait_for_shutdown_signal().await` (`347`), `async_main` aborts `ipc_handle`, `ws_handle`, `web_handle`, and `notif_handle`, deletes the IPC socket, and exits immediately without sending a shutdown command to `SessionManager` or waiting for active sessions to stop.
  - **Trigger & Impact:** Stopping `agentcontrold` with `SIGTERM`/`SIGINT` abandons running child agent processes, skips `sync_profile_back` credential persistence, skips git worktree reclamation, and risks leaving SQLite WAL uncommitted.
  - **Fix Steps:**
    1. After `wait_for_shutdown_signal().await`, abort/stop incoming listener tasks (`ipc_handle`, `ws_handle`, `web_handle`) first so no new requests arrive.
    2. Send a dedicated `SessionCmd::Shutdown` (or iterate active non-terminal sessions via `mgr_handle.stop(...)`) to gracefully stop running adapters, sync Antigravity credentials back, reclaim workspaces, and flush SQLite WAL.
    3. Drop `mgr_handle` and await the `SessionManager::run` `JoinHandle` (and `notif_handle`) with a bounded timeout before cleaning up the IPC socket and exiting.

- [x] **15. [HIGH - Event Loss] `events.subscribe` (`since_seq`) drops events between SQLite replay and broadcast subscribe**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ipc.rs:389-410` (`handle_connection`)
    - `crates/ac-core/src/ws.rs:371-388` (`handle_ws_connection`)
    - `crates/ac-core/src/web.rs:1132-1150` (`handle_ws_upgrade`)
  - **Root Cause:** All three event subscription handlers replay historical events via `session_mgr.query_events_since(since, ...)` FIRST and only call `event_tx.subscribe()` AFTER the `.await` completes.
  - **Trigger & Impact:** Any `AgentEvent` emitted while `query_events_since` is awaiting SQLite is neither in the historical query result nor in the newly created broadcast receiver, silently losing events during client reconnect/catch-up.
  - **Fix Steps:**
    1. Call `let mut rx = event_tx.subscribe();` BEFORE querying `session_mgr.query_events_since(...)` in `crates/ac-core/src/ipc.rs`, `crates/ac-core/src/ws.rs`, and `crates/ac-core/src/web.rs`.
    2. Track `last_replayed_seq` from the historical query (defaulting to `since` if empty) and skip any buffered broadcast events with `event.seq <= last_replayed_seq` so events are neither lost nor duplicated.
    3. Add a concurrent emit-during-subscribe regression test across IPC and WebSocket.

- [x] **16. [HIGH - Memory/DB Desync] `InteractionHub` mutates in-memory state before SQLite persistence**
  - **Locations & Symbols:**
    - `crates/ac-core/src/interaction_hub.rs:456-478, 546-553, 576-597` (`InteractionHub::reply`, `InteractionHub::dismiss`, `InteractionHub::expire_session_interactions`)
  - **Root Cause:** `reply`, `dismiss`, and `expire_session_interactions` update `self.interactions` in memory before calling `self.store.update(&interaction)?` (and `expire_session_interactions` issues multiple `self.store.update` calls without a transaction).
  - **Trigger & Impact:** If `self.store.update` fails (e.g., `SQLITE_BUSY` or disk error), the error propagates while `self.interactions` remains mutated to `HumanResolved`/`Dismissed`/`Expired`, permanently desyncing daemon memory from `interactions.db`.
  - **Fix Steps:**
    1. In `InteractionHub::reply` and `InteractionHub::dismiss`, clone the target `Interaction`, mutate the clone, persist `self.store.update(&updated)?` first, and write back to `self.interactions` only after SQLite persistence succeeds.
    2. In `InteractionHub::expire_session_interactions`, collect cloned candidates, persist all updates inside a single SQLite transaction, and commit the state changes to `self.interactions` only on transaction commit.

- [x] **17. [HIGH - Auth Bypass / Breakage] `AC_WS_TOKEN` whitespace mismatch & `ws_auth_token_path` privilege escalation**
  - **Locations & Symbols:**
    - `crates/ac-core/src/main.rs:236-260` (`async_main`)
    - `crates/ac-core/src/ws.rs:208, 227, 331` (`handle_ws_connection`)
    - `crates/ac-core/src/web.rs:1094` (`handle_ws_upgrade`)
  - **Root Cause:** `main.rs:237-238` checks `!env_token.trim().is_empty()` but inserts untrimmed `env_token` into `TokenRegistry`, whereas `ws.rs:208` trims `Authorization: Bearer` tokens (`ws.rs:227, 331` and `web.rs:1094` do not trim); meanwhile, `main.rs:250-254` maps any unrecognized scope string in `ws_auth_token_path` (`_ => TokenScope::Admin`), silently escalating typos like `"readonly"` to `Admin`.
  - **Trigger & Impact:** Setting `AC_WS_TOKEN="secret\n"` causes trimmed Bearer auth to fail; a typo such as `tok:readonly` or `tok:read-only` in `ws_auth_token_path` grants full `TokenScope::Admin` RCE privileges instead of rejecting the entry.
  - **Fix Steps:**
    1. In `crates/ac-core/src/main.rs:238`, insert `env_token.trim()` into `TokenRegistry` (matching the `.trim().is_empty()` guard at line 237).
    2. In `crates/ac-core/src/main.rs:250-254`, reject unknown scopes in `ws_auth_token_path` (log a clear error and skip or fail startup) instead of falling back `_ => TokenScope::Admin`.
    3. Normalize token whitespace trimming consistently in `crates/ac-core/src/ws.rs:227, 331` and `crates/ac-core/src/web.rs:1094`.

- [x] **18. [HIGH - Integer Truncation] `account.register` wraps `concurrency_cap` via `u64 as u8` (`256 -> 0`)**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ipc.rs:888` (`handle_account_cmd` — `account.register`)
    - `crates/ac-core/src/ipc.rs:176, 180` (`parse_launch` `rows`/`cols as u16`)
    - `crates/ac-core/src/ipc.rs:758, 759` (`handle_session_cmd_full` — `session.resize` `rows`/`cols as u16`)
    - `crates/ac-core/src/ipc.rs:1481, 1502, 1520` (`handle_policy_cmd` `priority as i32`)
  - **Root Cause:** IPC handlers use unchecked primitive casts (`as u8`, `as u16`, `as i32`) on `serde_json` `u64`/`i64` values instead of `try_from` + bounds checks.
  - **Trigger & Impact:** Passing `concurrency_cap: 256` wraps to `0` (`0/0` capacity, making the account permanently unusable); passing `rows: 65536` or `priority: i64::MAX` silently truncates/wraps terminal dimensions and policy priorities.
  - **Fix Steps:**
    1. Replace `as u8`, `as u16`, and `as i32` casts at `crates/ac-core/src/ipc.rs:176, 180, 758, 759, 888, 1481, 1502, 1520` with `u8::try_from`, `u16::try_from`, and `i32::try_from`.
    2. Enforce domain minimum bounds (`concurrency_cap >= 1`, `rows >= 1`, `cols >= 1`) and return `ApiResponse::err(..., "ValidationError", ...)` when out of range.
    3. Add unit/IPC tests for boundary values (`concurrency_cap: 256`, `concurrency_cap: 0`, `rows: 70000`, `priority: i64::MAX`).

- [x] **19. [HIGH - Policy Scope Ignored] `PolicyEngine::evaluate` ignores `_project_id` and `PolicyScope::Project`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/policy_engine.rs:428-468` (`PolicyEngine::evaluate`)
  - **Root Cause:** The parameter is literally unused (`_project_id: Option<&Id>`) and the filter chain at lines `453-468` never inspects `p.scope`.
  - **Trigger & Impact:** Any `PolicyScope::Project(pid)` rule applies globally to every project and session in the daemon, violating project-level policy isolation.
  - **Fix Steps:**
    1. Rename `_project_id` to `project_id` in `crates/ac-core/src/policy_engine.rs:432`.
    2. Filter `self.policies.values()` by scope: allow `PolicyScope::Global` unconditionally, and allow `PolicyScope::Project(pid)` only when `project_id == Some(pid)`.
    3. Add unit tests verifying `PolicyScope::Project(p1)` policies do not match requests for `p2` or `None`, while `PolicyScope::Global` matches all.

- [x] **20. [HIGH - Daemon Load / UI Corruption] Web Companion triggers `/api/overview` storm on every `AgentOutputReceived`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/web_ui.html:514, 523, 634-642` (`ws.onmessage`, `renderAll`)
  - **Root Cause:** `ws.onmessage` calls `refreshOverview()` (`641`) unconditionally on every single `data.event` (including high-frequency `AgentOutputReceived` streaming chunks), and `renderAll()` (`453, 514, 523`) unconditionally replaces `interactionsList.innerHTML`, wiping any text currently typed in `<input id="reply-...">`.
  - **Trigger & Impact:** Streaming agent output hammers `/api/overview` (loading SQLite + `PresetStore::load_default()` from disk on every PTY chunk) and clears operator question reply inputs mid-typing.
  - **Fix Steps:**
    1. In `crates/ac-core/src/web_ui.html:637-642`, only schedule `refreshOverview()` (coalesced/debounced via a short timer, e.g., 250–500ms) for structural lifecycle events (`StateChanged`, `SessionCreated`, `SessionRemoved`, `ApprovalRequested`, `Interaction*`, `Account*`, etc.) and skip `refreshOverview()` on `AgentOutputReceived`.
    2. In `renderAll()` (`512-530`), skip rewriting `interactionsList.innerHTML` when the serialized pending-interactions signature is unchanged, or preserve existing `reply-<id>` `<input>` values and focus state across re-renders.

- [x] **21. [HIGH - Daemon Autostart Bug] `DaemonClient::ensure_daemon_running` spawns `agentcontrold` without `--socket <self.socket_path>`**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/client.rs:52-102` (`DaemonClient::ensure_daemon_running`)
  - **Root Cause:** `ensure_daemon_running` spawns `agentcontrold` with no `--socket` argument (`71-76`), then polls `self.is_running()` (`88`) on `self.socket_path`.
  - **Trigger & Impact:** Whenever a user runs `ac` / `agentcontroll` with a custom `--socket` or `AC_SOCKET`, the auto-started `agentcontrold` listens on the default socket path while the client polls the custom path for 3 seconds and fails.
  - **Fix Steps:**
    1. Pass `cmd.arg("--socket").arg(&self.socket_path)` in `crates/ac-cli/src/client.rs:71-76` when spawning `agentcontrold`.
    2. Add a test or mock-binary check verifying `--socket <custom_path>` is passed to the spawned daemon command.

- [x] **22. [HIGH - Config/Env Resolution Bug] `agentcontroll` and `agent-control` ignore `config.toml` (`AC_CONFIG`) and fail on `AC_SOCKET=""`**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/bin/agentcontroll.rs:49-53` (`main`)
    - `crates/ac-cli/src/bin/agent_control.rs:49-53` (`main`)
    - `crates/ac-cli/src/init.rs:329-330` (`run_init_wizard`)
  - **Root Cause:** Both binaries resolve the socket via `cli.socket.unwrap_or_else(|| std::env::var("AC_SOCKET").map(PathBuf::from).unwrap_or_else(|_| Config::default().socket_path))`, bypassing `AC_CONFIG` / `config.toml` and treating `AC_SOCKET=""` as an empty `PathBuf("")` instead of unset; `init.rs:329-330` also unconditionally overwrites `cfg.socket_path = socket`.
  - **Trigger & Impact:** Users with a custom `socket_path` in `config.toml` or `AC_SOCKET=""` exported in their shell connect to the wrong socket (or fail on `""`), and `init` overwrites custom `config.toml` socket paths with the default.
  - **Fix Steps:**
    1. In `crates/ac-cli/src/bin/agentcontroll.rs:49-53` and `crates/ac-cli/src/bin/agent_control.rs:49-53`, filter out empty `cli.socket` / `AC_SOCKET` values (`filter(|p| !p.as_os_str().is_empty())`) and fall back to loading `AC_CONFIG` / `<config_dir>/config.toml` via `Config::load_if_exists` (matching `DaemonClient::default_client()` and `crates/ac-cli/src/bin/ac.rs`) before `Config::default().socket_path`.
    2. In `crates/ac-cli/src/init.rs:329-330`, only overwrite `cfg.socket_path` when an explicit `--socket` / non-empty `AC_SOCKET` override was supplied or `config.toml` had no existing custom `socket_path`.

- [x] **23. [HIGH - Stdin Deadlock] `auth::phone_or_link_login` leaks a `spawn_blocking` thread holding `io::stdin().lock()`**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/auth.rs:62-94, 169-179` (`phone_or_link_login`, `run_add_account_flow`)
  - **Root Cause:** `phone_or_link_login` spawns a blocking task calling `io::stdin().lock()` + `stdin.read_line(&mut line)` and calls `reader_handle.abort()` (`92`) on return. Tokio's `JoinHandle::abort()` does not interrupt an in-progress blocking `read_line()` syscall.
  - **Trigger & Impact:** After browser/phone completion, cancellation, or login timeout, the leaked `spawn_blocking` thread continues holding the global `io::stdin().lock()`, deadlocking any subsequent `read_line()` retry prompt in `run_add_account_flow` (`175`).
  - **Fix Steps:**
    1. Replace the blocking `io::stdin().lock()` + `read_line` thread in `crates/ac-cli/src/auth.rs:62-94` with a cancellable stdin reader (e.g., `poll`/`select` on stdin fd with a cancellation pipe/wakeup on Unix, or a shared persistent non-locking stdin line dispatcher / timeout-bounded poll loop) that drops stdin cleanly before `phone_or_link_login` returns.
    2. Verify retrying after a failed/timed-out `phone_or_link_login` in `run_add_account_flow` (`175`) prompts and reads `[r] Retry` without deadlocking.

- [x] **24. [HIGH - Process Hang] `packages/agent-control/lib/runner.js` hangs forever on `SIGINT` / `SIGTERM`**
  - **Locations & Symbols:**
    - `packages/agent-control/lib/runner.js:34-54` (`runBinary`; original audit note: `packages/ac-control -> packages/agent-control/lib/runner.js:34-54`)
  - **Root Cause:** Lines `42-43` register inline anonymous arrow functions `() => onSignal('SIGINT')` and `() => onSignal('SIGTERM')` and `child.on('close', ...)` (`45-54`) never removes them before calling `process.kill(process.pid, signal)` (`50`).
  - **Trigger & Impact:** When `SIGINT` or `SIGTERM` kills the child binary, `child.on('close')` executes `process.kill(process.pid, signal)`, which triggers the still-registered anonymous listener; because `child.killed` is already true (or `child.pid` is dead), the listener swallows the signal and the Node wrapper hangs indefinitely.
  - **Fix Steps:**
    1. Store named handler references (`const onSigInt = () => onSignal('SIGINT'); const onSigTerm = () => onSignal('SIGTERM');`) in `packages/agent-control/lib/runner.js:42-43`.
    2. In `child.on('close', (code, signal) => ...)` (`45-54`), call `process.removeListener('SIGINT', onSigInt)` and `process.removeListener('SIGTERM', onSigTerm)` before `process.kill(process.pid, signal)`.
    3. Add a Node test verifying the wrapper exits promptly when the child terminates via `SIGINT`/`SIGTERM`.

- [x] **25. [HIGH - Terminal Corruption & Duplicate Keys] `interactive::attach_interactive` leaks raw mode on error and double-processes key events**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/interactive.rs:118-143, 159-193` (`attach_interactive`, `run_event_loop`)
  - **Root Cause:** `enable_raw_mode()?` (`118`) and `EnterAlternateScreen` (`120`) have no `Drop` guard, so any `?` return on `Terminal::new` (`122`), `subscribe_events` (`131`), or inside `run_event_loop` (`133`) skips terminal restoration (`136-138`); additionally, `run_event_loop` (`188-189`) dispatches every `Event::Key(key)` without filtering `key.kind`, firing twice on terminals reporting `Press` + `Release`.
  - **Trigger & Impact:** A connection error or event-loop failure leaves the user's shell stuck in raw mode / alternate screen, and interactive typing/shortcuts on Kitty/Windows terminals execute twice per keystroke.
  - **Fix Steps:**
    1. Wrap terminal setup (`enable_raw_mode`, `EnterAlternateScreen`, cursor hiding) in an RAII `Drop` guard (matching `crates/ac-tui/src/lib.rs`) in `crates/ac-cli/src/interactive.rs:118-138` so early `?` returns always restore the terminal.
    2. In `run_event_loop` (`188`), filter `if key.kind == KeyEventKind::Press` (or `Press | Repeat`) before calling `handle_key_event`.

- [x] **26. [HIGH - TUI Panic] `TerminalBuffer::clear` does not reset `alt_active`, panicking on `Ctrl+L` or `\x1bc` in alt-screen**
  - **Locations & Symbols:**
    - `crates/ac-tui/src/terminal_buffer.rs:598-620, 1440, 2111-2128` (`TerminalBuffer::clear`, `print`, `handle_alt_csi`)
    - `crates/ac-tui/src/event.rs:3064-3071` (`handle_key` Ctrl+L)
  - **Root Cause:** `TerminalBuffer::clear` (`598-620`) clears `self.lines` (`lines.clear()`) and resets `self.alt = None`, but leaves `self.alt_active` as `Some(true)`. Subsequent `in_alt_screen()` checks return `true`, so `print()` (`1440`) and `handle_alt_csi` (`2089, 2111-2128`) assume `self.lines.len() == self.rows` and index `self.lines[row]` directly on an empty `Vec`.
  - **Trigger & Impact:** Pressing `Ctrl+L` (`event.rs:3064-3071`) or receiving terminal reset `\x1bc` (`RIS`) while an alt-screen TUI (like `agy` or `vim`) is running panics `ac-tui` with index-out-of-bounds (`len is 0`).
  - **Fix Steps:**
    1. In `crates/ac-tui/src/terminal_buffer.rs:598-620` (`TerminalBuffer::clear`), either reset `self.alt_active = None;` when clearing `self.lines`, OR if keeping alt-screen active (`self.in_alt_screen()`), re-initialize `self.lines = vec![TerminalLine::new(); self.rows];` and clamp cursor/scroll region cleanly.
    2. Add a unit regression test calling `clear()` while in alt-screen and then feeding characters and `CSI J` erase sequences.

- [x] **27. [HIGH - TUI Panic] `TerminalBuffer::force_alt_screen(true)` leaves `self.lines` unsized on mid-stream attach**
  - **Locations & Symbols:**
    - `crates/ac-tui/src/terminal_buffer.rs:1282-1287, 1308-1325` (`force_alt_screen`, `resize`)
    - `crates/ac-tui/src/event.rs:4123-4171` (`load_session_history_if_needed`)
  - **Root Cause:** `force_alt_screen(true)` sets `self.alt_active = Some(true)` (`1283`) without resizing `self.lines` to `self.rows` or clamping `cursor_row`/`cursor_col` (unlike `resize` at `1317-1324`).
  - **Trigger & Impact:** Attaching mid-stream to an active alt-screen session via `load_session_history_if_needed` leaves `self.lines.len() < self.rows`; the next alt-screen cursor movement or `CSI J` panics with index-out-of-bounds.
  - **Fix Steps:**
    1. In `crates/ac-tui/src/terminal_buffer.rs:1282-1287` (`force_alt_screen`), when `active == true`, resize `self.lines.resize_with(self.rows, TerminalLine::new);`, truncate lines to `self.cols`, and clamp `self.cursor_row < self.rows` and `self.cursor_col < self.cols` (sharing grid-normalization logic with `resize`).
    2. Add a unit test calling `force_alt_screen(true)` on a fresh/empty `TerminalBuffer` followed by cursor addressing, printing, and `CSI J`.

- [x] **28. [HIGH - TUI Daemon Hammering & Broken Resubscribe] 33ms unconditional `check_daemon()` polling**
  - **Locations & Symbols:**
    - `crates/ac-tui/src/lib.rs:107, 153-197` (`run_tui`)
    - `crates/ac-tui/src/client.rs:54-56` (`ApiClient::check_daemon`)
  - **Root Cause:** Every 33ms tick (`107`), `run_tui` unconditionally executes `client.check_daemon().await` (`183`, opening and closing a fresh IPC connection ~30 times/second), and only attempts `client.subscribe_events()` inside `if reachable != app.daemon_connected` (`184, 189-191`).
  - **Trigger & Impact:** Generates continuous IPC socket churn/task spawns on `agentcontrold` while idle, and if the initial `subscribe_events()` failed or `event_rx` closed while `check_daemon()` succeeded, `reachable == app.daemon_connected` (`true == true`), so the TUI never resubscribes to live events.
  - **Fix Steps:**
    1. Throttle `check_daemon()` in `crates/ac-tui/src/lib.rs` to a low cadence (e.g., every 2–5 seconds, or only when `!app.daemon_connected` / `event_rx.is_none()` or after an idle window) instead of every 33ms tick.
    2. Attempt `client.subscribe_events().await` whenever `app.daemon_connected && event_rx.is_none()` (with backoff) independently of `reachable != app.daemon_connected` transitions so dropped event streams recover automatically.

- [x] **29. [HIGH - Broken UI Feature] `Modal::RegisterProject` sends invalid `workspace_policy` rejected by daemon**
  - **Locations & Symbols:**
    - `crates/ac-tui/src/event.rs:2263-2264, 2344-2352` (`handle_key`)
    - `crates/ac-tui/src/views/modal.rs:1732-1736` (`render` at line `33`)
    - Daemon validation: `crates/ac-core/src/ipc.rs:1125-1138` (`handle_project_cmd`)
  - **Root Cause:** `Modal::RegisterProject` cycles 3 invalid policy options: `views/modal.rs:1732` renders `["IsolatedWorktree", "ReadOnlyWorkspace", "CurrentWorkingDir"]`, while `crates/ac-tui/src/event.rs:2344-2348` maps and sends `"isolated-worktree"`, `"read-only-workspace"`, `"current-working-dir"`, whereas `crates/ac-core/src/ipc.rs:1125-1138` only accepts `"shared"` and `"worktree_per_session"`.
  - **Trigger & Impact:** Registering any project via the TUI modal always fails with `ValidationError` from `agentcontrold`.
  - **Fix Steps:**
    1. Update `crates/ac-tui/src/views/modal.rs:1732-1736` and `crates/ac-tui/src/event.rs:2263-2264, 2344-2352` to display and send the two daemon-supported policies (`"shared"` and `"worktree_per_session"`).
    2. Change `policy_index` cycling from `% 3` to `% 2` in `crates/ac-tui/src/event.rs:2264`.
    3. Add a TUI test verifying `Modal::RegisterProject` submits policies accepted by `IpcServer`.

- [x] **30. [HIGH - TUI Panics] UTF-8 byte-index string slicing panics in `ac-tui`**
  - **Locations & Symbols:**
    - `crates/ac-tui/src/views/session_detail.rs:134-135` (`render` at line `17`)
    - `crates/ac-tui/src/views/modal.rs:2042-2043` (`render` `UrlPicker` at line `33`)
    - `crates/ac-tui/src/terminal_buffer.rs:33-34` (`percent_decode` at line `28`)
    - `crates/ac-tui/src/app.rs:546-550` (`drain_terminal_notifications`)
  - **Root Cause:** All four sites slice `&str` by raw byte offsets (`&cwd_display[cwd_display.len().saturating_sub(29)..]`, `&url[..max_url_len - 3]`, `&input[i + 1..i + 3]`, `&session_id[..8]`) without checking `is_char_boundary` or iterating over characters/bytes.
  - **Trigger & Impact:** Displaying a CWD or URL containing multi-byte UTF-8 characters (e.g., accented characters, CJK, emojis) longer than the truncation threshold, a `%` followed by multi-byte UTF-8 in an OSC 7 path (`percent_decode`), or a non-ASCII session ID panics `ac-tui`.
  - **Fix Steps:**
    1. Replace raw byte slicing in `crates/ac-tui/src/views/session_detail.rs:134-135`, `crates/ac-tui/src/views/modal.rs:2042-2043`, and `crates/ac-tui/src/app.rs:546-550` with char-boundary-safe helpers (`chars().take(...)`, `char_indices()`, or `floor_char_boundary`/`ceil_char_boundary`).
    2. Update `percent_decode` in `crates/ac-tui/src/terminal_buffer.rs:33-34` to operate on `input.as_bytes()` (`u8::from_str_radix(std::str::from_utf8(&bytes[i+1..i+3]).ok()?, 16)`) or check `is_ascii_hexdigit()` on bytes before slicing.
    3. Add unit tests with multi-byte UTF-8 characters at truncation boundaries and malformed `%` sequences inside OSC 7 paths.

---

## PRIORITY 3: Medium-Severity Bugs

- [x] **31. [MEDIUM] `session.snapshot` missing from `ipc::is_mutating_cmd`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ipc.rs:117-160, 801-815` (`is_mutating_cmd`, `handle_session_cmd_full`)
    - `crates/ac-core/src/session/manager.rs:1253-1291` (`SessionManager::cmd_snapshot`)
  - **Root Cause:** `ipc::is_mutating_cmd` lists mutating RPC commands requiring `TokenScope::Write`/`Admin`, but omits `"session.snapshot"`, even though `cmd_snapshot` updates `session.context_snapshot_id` and emits/appends a `SessionSnapshotCreated` event to `events.db`.
  - **Trigger & Impact:** A WebSocket or Web Companion client authenticated with a `TokenScope::Read` token can invoke `session.snapshot`, mutating session state and growing the event log.
  - **Fix Steps:**
    1. Add `"session.snapshot"` to the match arm in `crates/ac-core/src/ipc.rs:117-160` (`is_mutating_cmd`).
    2. Add a scope authorization test verifying `TokenScope::Read` receives `PermissionDenied` on `session.snapshot`.

- [x] **32. [MEDIUM] `EventStore::query` wraps `since_seq as i64` negative for `> i64::MAX`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/event_store.rs:236-271, 280` (`EventStore::query`, `EventStore::get_by_seq`)
  - **Root Cause:** `query` (`251, 263`) and `get_by_seq` (`280`) cast `u64` sequence numbers via `since_seq as i64` and `seq as i64`.
  - **Trigger & Impact:** Passing `since_seq > i64::MAX as u64` wraps to a negative `i64` in SQLite (`WHERE seq > -...`), returning the entire event log from sequence 1 instead of zero events or an error.
  - **Fix Steps:**
    1. Replace `since_seq as i64` and `seq as i64` in `crates/ac-core/src/event_store.rs:251, 263, 280` with `i64::try_from(...)`.
    2. When `since_seq > i64::MAX as u64`, return `Ok(Vec::new())` in `query` (and `Ok(None)` in `get_by_seq`, since SQLite `INTEGER PRIMARY KEY` cannot exceed `i64::MAX`) or return a `ValidationError`.
    3. Add unit tests passing `u64::MAX` and `(i64::MAX as u64) + 1` to `query` and `get_by_seq`.

- [x] **33. [MEDIUM] Missing `PRAGMA busy_timeout` across SQLite stores**
  - **Locations & Symbols:**
    - `crates/ac-core/src/event_store.rs:34-48` (`EventStore::open`)
    - `crates/ac-core/src/interaction_hub.rs:32-40` (`InteractionStore::open`)
    - `crates/ac-core/src/account_manager.rs:27-35` (`AccountStore::open`)
    - Sibling stores to verify: `PolicyStore::open` (`crates/ac-core/src/policy_engine.rs`) and `ProjectStore::open` (`crates/ac-core/src/project_registry.rs`)
  - **Root Cause:** Store `open()` routines configure `PRAGMA journal_mode=WAL` without setting `busy_timeout` first, leaving SQLite's default timeout at 0ms.
  - **Trigger & Impact:** Concurrent CLI (`ac events`), daemon, or parallel test connections immediately fail with `SQLITE_BUSY` ("database is locked") on brief write contention.
  - **Fix Steps:**
    1. Call `conn.busy_timeout(std::time::Duration::from_secs(5))` (or execute `PRAGMA busy_timeout = 5000;` before `PRAGMA journal_mode=WAL`) in `EventStore::open`, `InteractionStore::open`, `AccountStore::open`, `PolicyStore::open`, and `ProjectStore::open`.
    2. Add a concurrency regression test verifying overlapping store opens/writes succeed without immediate `SQLITE_BUSY`.

- [x] **34. [MEDIUM] Reflected XSS on `/submit` error page in `BrowserLogin`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/agy_auth.rs:1186-1194, 1212, 1356-1361, 1442-1464` (`BrowserLogin::wait_for_callback`, `sanitize`, `phone_error_html`)
  - **Root Cause:** `BrowserLogin::wait_for_callback` accepts `GET /submit?url=...` (`1186-1194`) as well as `POST /submit`, embeds the validation failure message into `phone_error_html` (`1212`), and relies on `sanitize()` (`1356-1361`), which allows all `is_ascii_graphic()` characters including `<`, `>`, `"`, and `'`.
  - **Trigger & Impact:** A link to `http://<host>:<port>/submit?url=<script>...</script>` reflects unescaped HTML/script characters into the rendered `/submit` error page.
  - **Fix Steps:**
    1. Add an HTML escaping helper (`escape_html` escaping `&`, `<`, `>`, `"`, `'`) in `crates/ac-core/src/agy_auth.rs` and apply it to `reason` in `phone_error_html` (and any dynamic text in `phone_portal_html`).
    2. Add `X-Content-Type-Options: nosniff` and a restrictive `Content-Security-Policy` header to portal and error HTTP responses.
    3. Require `POST` for `/submit` (rejecting `GET /submit` query submissions) and add a unit test asserting `<script>` payloads are HTML-escaped.

- [x] **35. [MEDIUM] `is_never_auto_approve` bypassed by leading spaces, full paths, or unlisted flags/commands**
  - **Locations & Symbols:**
    - `crates/ac-core/src/policy_engine.rs:31-79` (`NEVER_AUTO_APPROVE_TOOLS`, `NEVER_AUTO_APPROVE_PREFIXES`, `is_never_auto_approve`)
  - **Root Cause:** `is_never_auto_approve` lowercases `tool_name` without trimming whitespace, normalizing multiple spaces, extracting basenames from paths, splitting chained shell commands, or matching dangerous command flags beyond rigid prefixes.
  - **Trigger & Impact:** Inputs such as `" rm -rf /"`, `"/bin/rm -rf /"`, `"rm -fr /"`, `"rm -r -f /"`, `"echo ok && sudo id"`, `"git push --force-with-lease"`, or `"/usr/bin/curl ..."` bypass the hard-coded T3 `RequireHuman` safety boundary and can be auto-approved by a permissive `Allow` policy.
  - **Fix Steps:**
    1. Normalize `tool_name` in `crates/ac-core/src/policy_engine.rs:65-79`: trim and collapse whitespace, split shell command pipelines/chains (`&&`, `||`, `;`, `|`), strip directory prefixes from executables (`Path::new(cmd).file_name()` e.g. `/bin/rm` -> `rm`), and strip shell wrappers (`sh -c`, `bash -c`).
    2. Match base commands (`rm`, `sudo`, `curl`, `wget`, `chmod`, `chown`, `npm publish`, `cargo publish`, `pip upload`, `git push` with `-f`/`--force`/`--force-with-lease`/`+`, `git reset --hard`, `git clean` with `-f`, etc.) regardless of flag order or extra spaces.
    3. Add bypass regression tests for leading whitespace, `/bin/rm`, `rm -fr`, chained `&& sudo`, and `git push --force-with-lease`.

- [x] **36. [MEDIUM] `AccountManager::query_availability` skips `tags` filter when `agent_type` matches**
  - **Locations & Symbols:**
    - `crates/ac-core/src/account_manager.rs:577-583` (`AccountManager::query_availability`)
  - **Root Cause:** The `tags` check (`581`) is chained as `else if !tags.is_empty()` directly after `else if let Some(at) = agent_type` (`577`), so whenever `agent_type` is `Some(_)` and supported by the account, the `else if` branch for `tags` is never evaluated.
  - **Trigger & Impact:** Querying account availability with both `agent_type` and `tags` reports accounts missing the required tags as available (`is_available: true`).
  - **Fix Steps:**
    1. Change `else if !tags.is_empty() ...` in `crates/ac-core/src/account_manager.rs:581` to an independent `if reason.is_none() && !tags.is_empty() && !tags.iter().any(|t| a.tags.contains(t))` check after the `agent_type` block.
    2. Add a unit test calling `query_availability` with both matching `agent_type` and non-matching `tags`.

- [x] **37. [MEDIUM] `AdapterHandle::send_command` drops commands and `AdapterHandle::stop` is a no-op**
  - **Locations & Symbols:**
    - `crates/ac-core/src/adapter/mod.rs:41-52` (`AdapterHandle::send_command`, `AdapterHandle::stop`)
  - **Root Cause:** `send_command` executes `let _ = tx.try_send(cmd);` and unconditionally returns `Ok(())`, silently discarding channel-full or closed-channel errors; `stop` (`49-52`) has an empty body with only a comment, never sending `AgentCommand::Stop`.
  - **Trigger & Impact:** Callers receive `Ok(())` when `steer`/`respond`/`pause`/`resume` commands are dropped, and `AdapterHandle::stop()` leaves adapters running until `AdapterHandle` is dropped.
  - **Fix Steps:**
    1. In `crates/ac-core/src/adapter/mod.rs:41-46` (`AdapterHandle::send_command`), return an `Err` when `self.cmd_tx` is `None` or `tx.try_send(cmd)` fails (full or closed).
    2. In `AdapterHandle::stop` (`49-52`), send `AgentCommand::Stop { reason: None }` via `self.cmd_tx` if present (logging if the channel is closed/full) before drop-guard cleanup runs.
    3. Add unit tests verifying `send_command` reports errors on closed/full channels and `stop()` enqueues `AgentCommand::Stop`.

- [x] **38. [MEDIUM] `WsServer` lacks handshake timeout, doesn't URL-decode `?token=`, leaves `current_scope` on failed re-auth, and `break`s only inner loop**
  - **Locations & Symbols:**
    - `crates/ac-core/src/ws.rs:197-245, 330-346, 376-383` (`handle_ws_connection`)
    - `crates/ac-core/src/web.rs:485-493, 1087-1110, 1138-1145` (`read_body`, `handle_ws_upgrade`)
  - **Root Cause:** `ws.rs:197` calls `accept_hdr_async` with no timeout; `ws.rs:224-241` parses `?token=` with raw `.split('&')` instead of `form_urlencoded::parse` (unlike `web.rs:448`); failed in-band `auth` (`ws.rs:339`, `web.rs:1102`) keeps any prior `current_scope`; `ws.rs:380` and `web.rs:1142` call `break` inside `for event in historical`, exiting only the inner replay loop on sink error instead of the outer WS connection loop; and `web.rs:485-493` returns `Ok(Vec::new())` when `Content-Length` is missing (silently treating `Transfer-Encoding: chunked` POST bodies as empty).
  - **Trigger & Impact:** Slow-loris TCP connections hang `WsServer` tasks indefinitely; URL-encoded tokens fail `?token=` WS auth; failed re-auth leaves previous privileges intact; broken sockets during `since_seq` replay continue into the live loop; and chunked HTTP POST requests silently process empty JSON.
  - **Fix Steps:**
    1. Wrap `accept_hdr_async` in `tokio::time::timeout(Duration::from_secs(10), ...)` in `crates/ac-core/src/ws.rs:197`.
    2. Parse `req.uri().query()` using `form_urlencoded::parse` in `crates/ac-core/src/ws.rs:224-241` (matching `crates/ac-core/src/web.rs:448`).
    3. On failed in-band `auth` (`None =>` at `ws.rs:339` and `web.rs:1102`), clear `current_scope = None;` (unless intentionally preserving unauthenticated no-token mode) rather than keeping prior elevated scope.
    4. Label the outer WebSocket loop (`'ws_loop: loop`) in `crates/ac-core/src/ws.rs:376-383` and `crates/ac-core/src/web.rs:1138-1145` so `ws_sink.send(...).await.is_err()` during `since_seq` replay breaks `'ws_loop`.
    5. In `crates/ac-core/src/web.rs:485-493`, reject `Transfer-Encoding: chunked` with `501 Not Implemented` / `411 Length Required` instead of silently returning `Ok(Vec::new())`.

- [x] **39. [MEDIUM] `InteractionHub::reply` defaults `ApprovalRequest` `decision: None` to `PolicyDecision::Allow`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/interaction_hub.rs:461-466` (`InteractionHub::reply`)
  - **Root Cause:** For `InteractionKind::ApprovalRequest`, line `463` executes `let d = decision.unwrap_or(PolicyDecision::Allow);` when the caller omits `decision`.
  - **Trigger & Impact:** Any `interaction.reply` RPC or IPC/UI call for an approval prompt that omits `decision` (or passes `null`) silently **approves** a dangerous tool execution instead of failing safely.
  - **Fix Steps:**
    1. In `crates/ac-core/src/interaction_hub.rs:461-466`, require `Some(d)` with `PolicyDecision::Allow | PolicyDecision::Deny` for `InteractionKind::ApprovalRequest`, returning `bail!("ValidationError: approval request requires an explicit decision (allow or deny)")` when `decision` is `None` or `RequireHuman`.
    2. Update callers/tests to supply an explicit decision and add a unit test verifying `decision: None` on an `ApprovalRequest` is rejected.

- [x] **40. [MEDIUM] `SubscriptionFilter::matches` drops events when filtering by `project_id` or `account_id`**
  - **Locations & Symbols:**
    - `crates/ac-core/src/types.rs:400-421` (`SubscriptionFilter::matches`)
  - **Root Cause:** `SubscriptionFilter::matches` only checks `event.payload.get("project_id")` (`401`) and `event.payload.get("account_id" | "target_account_id")` (`407-416`), but most mid-session events (`StateChanged`, `AgentOutputReceived`, `SessionStopped`, etc.) do not duplicate `project_id`/`account_id` in their payloads, and `AccountSwitchCompleted` uses `old_account_id`/`new_account_id`.
  - **Trigger & Impact:** Any IPC/WS subscriber filtering `events.subscribe` by `project_id` or `account_id` receives only `SessionCreated`/`AccountSelected` and silently drops all output, state, and completion events for those sessions.
  - **Fix Steps:**
    1. Either include `project_id`/`account_id` metadata on session-scoped events or resolve `event.session_id` against `SessionManager`'s known session metadata (`project_id`, `account_id`) via a `matches_with_context` helper in `ipc.rs`/`ws.rs`/`web.rs`.
    2. Also inspect `old_account_id` and `new_account_id` in `SubscriptionFilter` payload checks so `AccountSwitchCompleted` events match `account_id` filters.
    3. Add unit/integration tests verifying `AgentOutputReceived` and `StateChanged` match `project_id` and `account_id` filters.

- [x] **41. [MEDIUM] Auth, Performance, & Sandbox issues (4 sub-items)**
  - **Locations & Symbols:**
    - `crates/ac-core/src/agy_auth.rs:1224-1241` (`BrowserLogin::wait_for_callback`)
    - `crates/ac-core/src/notifications.rs:500-519` (`NotificationDispatcher::run`)
    - `crates/ac-core/src/agy_launch.rs:439-456` (`list_models`)
    - `crates/ac-core/src/sandbox.rs:498-503` (`ResolvedSandboxPaths::resolve_with_dirs`)
  - **Root Cause & Impact:** Four independent medium-severity defects across Antigravity OAuth callback handling, notification task spawning, CLI model discovery pipe reading, and sandbox account-profile path resolution (detailed in `41.1`–`41.4`).
  - **Fix Steps:**
    1. Complete and verify all sub-items `41.1` through `41.4` below.

  - [x] **41.1 [MEDIUM] Stray/invalid `/oauth2callback` request aborts `BrowserLogin::wait_for_callback`**
    - **Location & Symbol:** `crates/ac-core/src/agy_auth.rs:1224-1241` (`BrowserLogin::wait_for_callback`)
    - **Root Cause:** When any HTTP connection hits `/oauth2callback` with a mismatched `state`, missing `code`, or `error=` (e.g., stray browser tab, prefetch, or local probe), `return result;` (`1240`) immediately terminates `wait_for_callback`; it also accepts non-`GET` methods.
    - **Trigger & Impact:** A single stray or malformed `/oauth2callback` request aborts the active login flow before the real Google OAuth redirect or cross-device submission completes.
    - **Fix Steps:**
      1. Require `method == "GET"` on `/oauth2callback` (returning `405 Method Not Allowed` and `continue` otherwise).
      2. If `self.parse_callback(target)` returns `Err(_)`, return an HTTP 400 error HTML response and `continue;` waiting in the loop instead of aborting `wait_for_callback` (returning only on a valid `Ok(code)` or explicit terminal timeout/cancellation).

  - [x] **41.2 [MEDIUM] Unbounded `tokio::spawn` per `AgentEvent` in `NotificationDispatcher::run`**
    - **Location & Symbol:** `crates/ac-core/src/notifications.rs:500-519` (`NotificationDispatcher::run`)
    - **Root Cause:** `NotificationDispatcher::run` spawns a new `tokio::spawn` task for every `AgentEvent` received from the broadcast channel (including high-frequency `AgentOutputReceived` events) before `map_agent_event` filters out non-notifiable events.
    - **Trigger & Impact:** Output bursts from active agent sessions spawn thousands of unnecessary Tokio tasks, increasing memory/CPU overhead and risking scheduler saturation.
    - **Fix Steps:**
      1. Call `map_agent_event(&event)` synchronously in `NotificationDispatcher::run` BEFORE spawning, skipping events that map to `None`.
      2. Bound concurrent webhook/command notification deliveries with a `tokio::sync::Semaphore` (or a bounded worker `mpsc` queue).

  - [x] **41.3 [MEDIUM] `agy_launch::list_models` pipe deadlock on stdout > 64 KiB**
    - **Location & Symbol:** `crates/ac-core/src/agy_launch.rs:439-456` (`list_models`)
    - **Root Cause:** `list_models` polls `child.try_wait()` every 100ms in a loop and only reads `child.stdout` after the child exits.
    - **Trigger & Impact:** If `agy models` outputs more than the OS pipe buffer (~64 KiB), the child blocks writing to stdout while `list_models` waits for exit, deadlocking until the timeout kills it.
    - **Fix Steps:**
      1. Take `child.stdout` before the wait loop and drain it in a background thread (`std::thread::spawn` reading to EOF/bounded limit).
      2. Poll `child.try_wait()` until exit or deadline, kill on timeout, and join the stdout reader thread afterward.

  - [x] **41.4 [MEDIUM] Unvalidated `account_id` join & symlink check in `ResolvedSandboxPaths::resolve_with_dirs`**
    - **Location & Symbol:** `crates/ac-core/src/sandbox.rs:498-503` (`ResolvedSandboxPaths::resolve_with_dirs`)
    - **Root Cause:** Joins `config_dir.join("profiles").join(&aid.0)` without validating `aid.0` against path traversal (`..`, `/`, `\`) or verifying `prof` is not a symlink pointing to an excluded sensitive path before calling `canonical_or_self(&prof)` and adding it to `rw_paths`.
    - **Trigger & Impact:** A malformed `account_id` or symlinked profile directory can escape `config_dir/profiles` and grant writable sandbox access to unintended paths.
    - **Fix Steps:**
      1. Validate `account_id` using the same strict identifier validation as `agy_auth::profile_dir` (reject empty, `.`, `..`, `/`, `\`), returning `SandboxError::Config` on invalid IDs.
      2. Check `symlink_metadata(&prof)` (rejecting symlinks or verifying canonicalized path stays within canonicalized `profiles` dir and passes `!is_explicitly_excluded(...)`).

- [x] **42. [MEDIUM] `ac events verify` aborts in `EventStore::open` before reporting sequence gaps**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/bin/ac.rs:881-909` (`EventsCmd::Verify`)
    - `crates/ac-core/src/event_store.rs:46, 103-124` (`EventStore::open`, `verify_sequence_integrity`)
  - **Root Cause:** `ac events verify` opens `events.db` via `EventStore::open(&db_path)?`, which runs `verify_sequence_integrity()?` during `open()` and bails before `EventsCmd::Verify` can call `store.verify_integrity()` and format the `IntegrityReport`.
  - **Trigger & Impact:** Whenever `events.db` actually contains a sequence gap, `ac events verify` crashes inside `EventStore::open` with a generic error instead of printing the structured JSON/text `IntegrityReport` (`gap_count`, `is_valid: false`, `CORRUPTED`) and exiting 1.
  - **Fix Steps:**
    1. Add `EventStore::open_for_verification(path)` (read-only + `busy_timeout`, skipping `verify_sequence_integrity()?` in `open`) in `crates/ac-core/src/event_store.rs`.
    2. Update `EventsCmd::Verify` in `crates/ac-cli/src/bin/ac.rs:881-909` to use `EventStore::open_for_verification`, and add an integration test verifying `ac events verify --json` outputs `is_valid: false` and `gap_count` on a gapped DB.

- [x] **43. [MEDIUM] `packages/agent-control/lib/downloader.js` missing response stream error/timeout handling and shared temp-path race**
  - **Locations & Symbols:**
    - `packages/agent-control/lib/downloader.js:36-73, 187-245` (`downloadFile`, `ensureBinary`)
  - **Root Cause:** `downloadFile` (`36-73`) registers `req.on('error')` and `fileStream.on('error')` but has no `res.on('error')`, `res.on('aborted')`, or `req.setTimeout(...)` handler, and `ensureBinary` (`187-245`) writes to fixed shared temp filenames (`.tmp-${archiveName}`, `.tmp-SHA256SUMS`).
  - **Trigger & Impact:** Stalled or mid-stream dropped HTTPS downloads hang `npx agentcontroll` indefinitely, and concurrent `npx agentcontroll` invocations overwrite/unlink each other's temp files during download/extraction.
  - **Fix Steps:**
    1. In `packages/agent-control/lib/downloader.js:36-73` (`downloadFile`), attach `res.on('error', ...)` and `res.on('aborted', ...)`, configure `req.setTimeout(30000, ...)` (destroying `req` on timeout), and ensure `fileStream.destroy()` + `fs.unlink` cleanup on all error paths without double-rejecting.
    2. In `ensureBinary` (`187-245`), use unique per-process/random temp filenames (e.g., `.tmp-${process.pid}-${crypto.randomBytes(4).toString('hex')}-${archiveName}`) and atomically move the extracted binary into place.

- [x] **44. [MEDIUM] TUI Alt-Screen Scrollback Panic, Modals, Keybinds, Memory/CPU, & Split-Pane (9 sub-items)**
  - **Locations & Symbols:**
    - `crates/ac-tui/src/terminal_buffer.rs:1501-1572, 2604-2640, 2927-2935` (`push_str`, `get_visible_lines`, `get_recent_plain_lines`)
    - `crates/ac-tui/src/event.rs:400-641, 883, 2183-2546` (`handle_mouse`, `handle_mouse_autoscroll`, `handle_key`)
    - `crates/ac-tui/src/keybinding.rs:33-36, 96-105` (`key_event_to_string`, `matches_key`)
    - `crates/ac-tui/src/lib.rs:137-146` (`run_tui` `Event::Resize`)
    - `crates/ac-tui/src/app.rs:1038-1058` (`App::remove_session`)
  - **Root Cause & Impact:** Nine TUI defects spanning alt-screen scrollback indexing panics, unbounded escape buffering/allocations, modal dismissal on unhandled keys, split-pane mouse/resize/removal handling, and `Shift+Tab` / `BackTab` keybind matching (detailed in `44.1`–`44.9`).
  - **Fix Steps:**
    1. Complete and verify all sub-items `44.1` through `44.9` below.

  - [x] **44.1 [MEDIUM] `TerminalBuffer::get_visible_lines` panics with alt-screen scrollback**
    - **Location & Symbol:** `crates/ac-tui/src/terminal_buffer.rs:2604-2640` (`TerminalBuffer::get_visible_lines`)
    - **Root Cause:** Computes `total = self.total_lines()` (which includes `self.alt_scrollback.len()` when `in_alt_screen()` is true) and then directly indexes `&self.lines[i]`.
    - **Trigger & Impact:** Calling `get_visible_lines` while in alt-screen with non-empty `alt_scrollback` panics with index-out-of-bounds.
    - **Fix Steps:**
      1. Delegate to `alt_scrollback` + `lines` indexing (matching `alt_screen_view` at lines `2702-2708`) or use a helper mapping `i < self.alt_scrollback.len()` to `&self.alt_scrollback[i]` when `self.in_alt_screen()` is true.
      2. Add a unit test covering `get_visible_lines` in alt-screen with `alt_scrollback` populated.

  - [x] **44.2 [MEDIUM] `TerminalBuffer::get_recent_plain_lines` panics with alt-screen scrollback**
    - **Location & Symbol:** `crates/ac-tui/src/terminal_buffer.rs:2927-2935` (`TerminalBuffer::get_recent_plain_lines`)
    - **Root Cause:** Computes `total = self.total_lines()` and directly indexes `self.lines[i]` for `i in start..total`.
    - **Trigger & Impact:** Extracting recent plain lines (e.g., for session context/copy) while in alt-screen with non-empty `alt_scrollback` panics with index-out-of-bounds.
    - **Fix Steps:**
      1. Add/use a unified line accessor (`get_line(i)`) that reads from `self.alt_scrollback[i]` when `self.in_alt_screen() && i < self.alt_scrollback.len()`, and `self.lines[i - self.alt_scrollback.len()]` otherwise.
      2. Add a unit test exercising `get_recent_plain_lines` in alt-screen with `alt_scrollback`.

  - [x] **44.3 [MEDIUM] Unnecessary `String` allocation and unbounded `pending_esc` in `TerminalBuffer::push_str`**
    - **Location & Symbol:** `crates/ac-tui/src/terminal_buffer.rs:1501-1572` (`TerminalBuffer::push_str`)
    - **Root Cause:** Unconditionally allocates `text.to_string()` on every chunk even when `pending_esc` is empty, and buffers incomplete CSI/OSC/DCS/APC escape sequences into `pending_esc` with no maximum length limit.
    - **Trigger & Impact:** Causes excessive heap allocations during high-throughput PTY output and allows malformed/unterminated escape sequences to grow `pending_esc` without bound (causing O(N^2) re-scanning).
    - **Fix Steps:**
      1. Use `Cow<str>` (`Cow::Borrowed(text)` when `self.pending_esc.is_empty()`) to avoid copying every output chunk.
      2. Enforce a `MAX_ESC_SEQ_LEN` bound (e.g., 8–16 KiB) when buffering incomplete escape sequences; discard/reset malformed unterminated sequences once exceeded.

  - [x] **44.4 [MEDIUM] `handle_key` `.take()` pattern silently drops active modal on unhandled keys**
    - **Location & Symbol:** `crates/ac-tui/src/event.rs:883` (`handle_key`)
    - **Root Cause:** `if let Some(modal) = app.active_modal.take()` removes `active_modal` before matching on modal variants; any arm or early return that forgets to re-assign `app.active_modal = Some(...)` silently closes the modal.
    - **Trigger & Impact:** Pressing an unhandled key or hitting an unguarded branch while a modal is open unexpectedly destroys the modal state.
    - **Fix Steps:**
      1. Audit all `Modal::*` match arms in `crates/ac-tui/src/event.rs` (or replace `.take()` with an explicit helper / mutable reference pattern that only clears `app.active_modal` on explicit close/submit).
      2. Ensure every unhandled keystroke preserves `app.active_modal`.

  - [x] **44.5 [MEDIUM] Missing modal restoration in `Approval`, `SessionInfo`, `RegisterProject`, `SetDefaultWorkingDir`, and `ChangeKeybind`**
    - **Location & Symbol:** `crates/ac-tui/src/event.rs:2183-2546` (`handle_key`)
    - **Root Cause:** Unhandled `_ => {}` arms in `Modal::Approval` (`2219`), `Modal::SessionInfo` (`2226`), `Modal::RegisterProject` (`2373`), and `Modal::SetDefaultWorkingDir` (`2439`) fail to restore `app.active_modal`; in `Modal::ChangeKeybind` (`2534-2546`), an empty `new_key` falls off the end without restoring the modal.
    - **Trigger & Impact:** Pressing any unrelated key (e.g. `Home`, `PageUp`, arrow keys) inside those modals immediately dismisses the modal without user confirmation.
    - **Fix Steps:**
      1. Restore `app.active_modal = Some(...)` in the `_ =>` arms of `Modal::Approval`, `Modal::SessionInfo`, `Modal::RegisterProject`, and `Modal::SetDefaultWorkingDir`, and in the `else` branch of `Modal::ChangeKeybind` (`2534-2546`).
      2. Add unit tests sending an unhandled key (e.g., `KeyCode::Home`) to each of those modals and asserting `app.active_modal.is_some()`.

  - [x] **44.6 [MEDIUM] `handle_mouse` & `handle_mouse_autoscroll` ignore split-pane layout**
    - **Location & Symbol:** `crates/ac-tui/src/event.rs:400-641` (`handle_mouse`, `handle_mouse_autoscroll`)
    - **Root Cause:** Computes `term_inner_w = cols as usize` and targets `app.session_detail_id` unconditionally, ignoring `app.split_session_id`.
    - **Trigger & Impact:** Clicking, scrolling, or selecting text in the right split pane applies coordinates against full terminal width and routes actions/selections to the left `session_detail_id`.
    - **Fix Steps:**
      1. Compute left/right pane column ranges matching `crates/ac-tui/src/views/session_detail.rs` when `app.split_session_id.is_some()`.
      2. Map mouse `column` to the corresponding pane's `session_id`, local `rel_col`, and `pane_width` before calling `screen_to_buffer_pos` and storing selection/autoscroll targets.

  - [x] **44.7 [MEDIUM] `matches_key` fails to match `"Shift+Tab"` when terminal sends `KeyCode::BackTab` without `SHIFT`**
    - **Location & Symbol:** `crates/ac-tui/src/keybinding.rs:33-36, 96-105` (`key_event_to_string`, `matches_key`)
    - **Root Cause:** `key_event_to_string` formats `KeyCode::BackTab` as `"Shift+Tab"` (`33-36`), but `matches_key` rejects missing `KeyModifiers::SHIFT` (`96`) before checking `key_token`, and only matches `KeyCode::Tab` (`105`), never `KeyCode::BackTab`.
    - **Trigger & Impact:** Terminals that emit `KeyCode::BackTab` with `KeyModifiers::NONE` never match `"Shift+Tab"` keybindings.
    - **Fix Steps:**
      1. In `crates/ac-tui/src/keybinding.rs:96-105` (`matches_key`), special-case `need_shift && key_token.eq_ignore_ascii_case("tab")` (with matching `ctrl`/`alt` modifiers) to accept `key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))` before checking `need_shift`.
      2. Add unit tests for `KeyCode::BackTab` with both `KeyModifiers::NONE` and `KeyModifiers::SHIFT`.

  - [x] **44.8 [MEDIUM] `run_tui` `Event::Resize` sends full width and ignores split pane**
    - **Location & Symbol:** `crates/ac-tui/src/lib.rs:137-146` (`run_tui`)
    - **Root Cause:** Sets `p_cols = cols.max(1)` and only sends `client.resize_session` for `app.session_detail_id`, ignoring `app.split_session_id`.
    - **Trigger & Impact:** Resizing the terminal while in split-pane view gives both terminal buffers full-screen width and never resizes the right split pane's PTY.
    - **Fix Steps:**
      1. When `app.split_session_id` is `Some(ref split_id)`, compute each pane's inner width (matching `views/session_detail.rs`), resize both terminal buffers to their actual pane dimensions, and call `client.resize_session` for both `session_detail_id` and `split_id`.

  - [x] **44.9 [MEDIUM] `App::remove_session` drops split pane instead of promoting it and leaks `session_completion_dismissed`**
    - **Location & Symbol:** `crates/ac-tui/src/app.rs:1038-1058` (`App::remove_session`)
    - **Root Cause:** When removing the primary `session_detail_id`, `remove_session` clears both `session_detail_id` and `split_session_id` rather than promoting `split_session_id`, and never removes `session_id` from `self.session_completion_dismissed`.
    - **Trigger & Impact:** Closing the left pane in split view unexpectedly exits detail view for the surviving right pane, and `session_completion_dismissed` retains stale session IDs.
    - **Fix Steps:**
      1. In `crates/ac-tui/src/app.rs:1038-1058`, if `self.session_detail_id.as_deref() == Some(session_id)` and `self.split_session_id` is `Some(other)`, promote `other` to `self.session_detail_id` and clear `split_session_id`/`split_focus_right`.
      2. Call `self.session_completion_dismissed.remove(session_id);` inside `remove_session`.

---

## PRIORITY 4: Low-Severity Bugs, Test Isolation Hazards, & CI/Packaging Gaps

- [x] **45. [LOW] `ac-core` low-severity bugs (17 sub-items)**
  - **Locations & Symbols:**
    - `crates/ac-core/src/event_store.rs:127-164` (`EventStore::verify_integrity`)
    - `crates/ac-core/src/ipc.rs:1449-1497, 1546-1550` (`handle_policy_cmd` — `policy.update`, `policy.remove` / `policy.delete`)
    - `crates/ac-core/src/web_ui.html:642-646, 674-683` (`connectWs`, `tokenSaveBtn`)
    - `crates/ac-core/src/session/manager.rs:287-323` (`SessionManager::apply_event_to_state`)
    - `crates/ac-core/src/session/state_machine.rs:86-99` (`state_machine::apply`)
    - `crates/ac-core/src/account_manager.rs:330-372, 409-433, 606-615` (`AccountManager::apply_rate_limit`, `start_cooldown`, `increment_sessions`, `decrement_sessions`, `set_state`)
    - `crates/ac-core/src/policy_engine.rs:471` (`PolicyEngine::evaluate`)
    - `crates/ac-core/src/adapter/pty.rs:408-420` (`PtyAdapter` `AgentCommand::Stop`)
    - `crates/ac-core/src/adapter/claude.rs:506-530` (`ClaudeAdapter` command loop)
    - `crates/ac-core/src/adapter/mock.rs:88-101` (`MockAdapterFactory::always`)
    - `crates/ac-core/src/doctor/mod.rs:220-225` (`Doctor::config_dir`)
    - `crates/ac-core/src/doctor/agy.rs:142-165` (`run_agy_version`)
    - `crates/ac-core/src/agy_discovery.rs:214-218, 349-355` (`read_conversations_from_db`, `discover_profile_conversations`)
    - `crates/ac-core/src/config.rs:104-106` (`Config::save`)
    - `crates/ac-core/src/platform/ipc.rs:231-234` (`IpcListener::bind`)
    - `crates/ac-core/src/project_registry.rs:333-346` (`ProjectRegistry::remove`)
  - **Root Cause & Impact:** Seventeen low-severity correctness, determinism, atomicity, and resource-cleanup defects across `ac-core` (detailed in `45.1`–`45.17`).
  - **Fix Steps:**
    1. Complete and verify all sub-items `45.1` through `45.17` below.

  - [x] **45.1 [LOW] `EventStore::verify_integrity` masks SQLite errors as valid**
    - **Location & Symbol:** `crates/ac-core/src/event_store.rs:127-164` (`EventStore::verify_integrity`)
    - **Root Cause:** Uses `.unwrap_or(0)` and `.unwrap_or(None)` on SQLite `query_row` results.
    - **Trigger & Impact:** If the database is corrupt or the `events` table is missing, `verify_integrity` silently reports `total_events: 0, gap_count: 0, is_valid: true`.
    - **Fix Steps:**
      1. Propagate SQLite query errors using `?` (and `.context(...)`) instead of `.unwrap_or(0)` / `.unwrap_or(None)`.
      2. Add a unit test verifying `verify_integrity` returns `Err` on a missing/corrupt `events` table.

  - [x] **45.2 [LOW] `policy.update` ignores parsed `scope_opt` and calls `.unwrap()`**
    - **Location & Symbol:** `crates/ac-core/src/ipc.rs:1449-1497` (`handle_policy_cmd` — `policy.update`), `crates/ac-core/src/policy_engine.rs:373-404` (`PolicyEngine::update_policy`)
    - **Root Cause:** `ipc.rs` parses `scope_opt` (`1449-1455`) but never passes it to `engine.update_policy(...)` (`1484-1491`), and uses `.unwrap()` at `1493-1494` (`engine.get_policy(&pid).cloned().unwrap()`, `serde_json::to_value(updated).unwrap()`).
    - **Trigger & Impact:** Updating a policy's scope via RPC silently leaves its old scope unchanged, and unexpected serialization/lookup misses would panic.
    - **Fix Steps:**
      1. Extend `PolicyEngine::update_policy` in `crates/ac-core/src/policy_engine.rs:373-404` to accept `scope: Option<PolicyScope>` and update `policy.scope` before `self.store.update_policy(policy)` (which already persists `scope=?3`).
      2. Pass `scope_opt` from `crates/ac-core/src/ipc.rs:1484-1491` and replace the two `.unwrap()` calls (`1493-1494`) with proper error responses.

  - [x] **45.3 [LOW] `policy.remove` / `policy.delete` maps all errors to `"NotFound"`**
    - **Location & Symbol:** `crates/ac-core/src/ipc.rs:1546-1550` (`handle_policy_cmd` — `policy.remove` / `policy.delete`)
    - **Root Cause:** Unconditionally maps `Some(Err(e))` to `ApiResponse::err(..., "NotFound", ...)`.
    - **Trigger & Impact:** SQLite/I/O failures during policy deletion are misreported to callers as `"NotFound"`.
    - **Fix Steps:**
      1. Route `Some(Err(e))` through `classify_error(&e)` in `crates/ac-core/src/ipc.rs:1546-1550` instead of hardcoding `"NotFound"`.

  - [x] **45.4 [LOW] Web Companion `connectWs` / `tokenSaveBtn` pipeline `events.subscribe` before `auth` confirmation**
    - **Location & Symbol:** `crates/ac-core/src/web_ui.html:642-646, 674-683` (`connectWs`, `tokenSaveBtn`)
    - **Root Cause:** `connectWs` (`627-630`) and `tokenSaveBtn` (`679-682`) send `events.subscribe` immediately after `auth` without awaiting the `ws-auth` response, and `tokenSaveBtn` does not reconnect if the WebSocket already closed or failed.
    - **Trigger & Impact:** If auth fails or races, `events.subscribe` fails with `Unauthorized` and never re-subscribes after a valid token is entered, and saving a token on a closed WS leaves live updates dead until manual reload.
    - **Fix Steps:**
      1. Wait for the `ws-auth` response (`ok: true`) in `ws.onmessage` before sending `events.subscribe` (and hide `authBox` only once auth succeeds).
      2. Update `tokenSaveBtn` (`674-683`) to call `connectWs()` if `ws` is absent or not in `WebSocket.OPEN` state.

  - [x] **45.5 [LOW] `SessionManager::apply_event_to_state` fabricates `Id::new()`, overwrites replay timestamps, and skips switch/snapshot events**
    - **Location & Symbol:** `crates/ac-core/src/session/manager.rs:287-323` (`SessionManager::apply_event_to_state`)
    - **Root Cause:** Falls back to `Id::new()` when `event.session_id` is `None` (`290`), replays `StateChanged` via `state_machine::apply` (stamping `Utc::now()` instead of `event.timestamp`), and ignores `AccountSwitchCompleted` and `SessionSnapshotCreated`.
    - **Trigger & Impact:** Historical event replay produces non-deterministic timestamps and omits updated `account_id` / `context_snapshot_id` fields on reconstructed sessions.
    - **Fix Steps:**
      1. Skip `SessionCreated` with a warning if `event.session_id` is `None` instead of generating a synthetic `Id::new()`.
      2. Preserve `event.timestamp` for `created_at`, `updated_at`, `started_at`, and `stopped_at` during replay, and handle `AccountSwitchCompleted` and `SessionSnapshotCreated` in `apply_event_to_state`.

  - [x] **45.6 [LOW] `state_machine::apply` hardcodes `Utc::now()` and does not reset `restart_count` on manual restart**
    - **Location & Symbol:** `crates/ac-core/src/session/state_machine.rs:86-99` (`state_machine::apply`)
    - **Root Cause:** Unconditionally sets `updated_at`, `started_at`, and `stopped_at` to `Utc::now()`, breaking historical replay timestamp fidelity, and leaves `restart_count` unreset when a stopped session is explicitly restarted (`Stopped -> Starting`).
    - **Trigger & Impact:** Replaying events mutates session timestamps to the replay clock, and manual restarts inherit old crash-recovery `restart_count` values.
    - **Fix Steps:**
      1. Add `apply_at(session, to, timestamp)` in `crates/ac-core/src/session/state_machine.rs:86-99` (called with `event.timestamp` during replay and `Utc::now()` during live transitions).
      2. Clarify and reset `restart_count` appropriately on explicit user-triggered `Stopped -> Starting` restarts while preserving it on crash auto-restarts.

  - [x] **45.7 [LOW] `AccountManager` mutates in-memory `Account` before `self.store.update` succeeds**
    - **Location & Symbol:** `crates/ac-core/src/account_manager.rs:330-372, 409-433, 606-615` (`apply_rate_limit`, `start_cooldown`, `increment_sessions`, `decrement_sessions`, `set_state`)
    - **Root Cause:** All five methods mutate `self.accounts` in memory before calling `self.store.update(account)?`.
    - **Trigger & Impact:** A SQLite persistence error propagates out while leaving in-memory account state/session counters desynchronized from `accounts.db`.
    - **Fix Steps:**
      1. Clone the `Account`, apply state/counter mutations to the clone, call `self.store.update(&updated)?` first, and commit back into `self.accounts` only on success.

  - [x] **45.8 [LOW] `PolicyEngine::evaluate` lacks deterministic tie-breaking for equal-priority policies**
    - **Location & Symbol:** `crates/ac-core/src/policy_engine.rs:471` (`PolicyEngine::evaluate`)
    - **Root Cause:** `matching.sort_by(|a, b| b.priority.cmp(&a.priority))` iterates a `HashMap` without a tie-breaker (violating the determinism doc comment at line `427`; compare `list_policies` at line `368`).
    - **Trigger & Impact:** Two equal-priority matching rules can evaluate in arbitrary hash-seed order across daemon restarts.
    - **Fix Steps:**
      1. Add `.then_with(|| a.name.cmp(&b.name)).then_with(|| a.id.0.cmp(&b.id.0))` to the sort comparator at `crates/ac-core/src/policy_engine.rs:471`.

  - [x] **45.9 [LOW] `PtyAdapter` `AgentCommand::Stop` sleeps 300ms inline and doesn't break command loop**
    - **Location & Symbol:** `crates/ac-core/src/adapter/pty.rs:408-420` (`PtyAdapter` `AgentCommand::Stop`)
    - **Root Cause:** Sleeps 300ms synchronously inside the `cmd_rx` loop (blocking any concurrent commands) and leaves the loop running after `Stop` without breaking or closing the PTY writer cleanly.
    - **Trigger & Impact:** Delays subsequent shutdown cleanup and keeps the command task alive until channel drop.
    - **Fix Steps:**
      1. Offload the 300ms grace-kill wait onto a spawned task or non-blocking timer, log the `reason`, and `break` out of the `cmd_rx` loop after handling `AgentCommand::Stop`.

  - [x] **45.10 [LOW] `ClaudeAdapter` emits `Paused`/`Resumed` on failed signals and sleeps inline on `Stop`**
    - **Location & Symbol:** `crates/ac-core/src/adapter/claude.rs:506-530` (`ClaudeAdapter` command loop)
    - **Root Cause:** `Pause` (`506-511`) and `Resume` (`512-517`) emit `AdapterEvent::Paused`/`Resumed` even when `child_pid` is `None` or `pause_process`/`resume_process` fails, and `Stop` (`518-530`) sleeps 300ms inline without breaking out of `cmd_task`.
    - **Trigger & Impact:** `SessionManager` transitions sessions to `Paused`/`Working` even when the OS signal failed, and `cmd_task` lingers after `Stop`.
    - **Fix Steps:**
      1. Only emit `AdapterEvent::Paused` / `AdapterEvent::Resumed` when the OS signal returns `Ok(ProcessSignalOutcome::Applied)` (emitting an error/log otherwise).
      2. Offload the 300ms grace-kill and `break` out of `cmd_task` on `AgentCommand::Stop`.

  - [x] **45.11 [LOW] `MockAdapterFactory::always` fails after 6 sessions**
    - **Location & Symbol:** `crates/ac-core/src/adapter/mock.rs:88-101` (`MockAdapterFactory::always`)
    - **Root Cause:** Pre-populates `scripts` `VecDeque` with only 6 cloned copies of `script`.
    - **Trigger & Impact:** Creating a 7th session in a multi-session test fails when `VecDeque::pop_front()` returns `None`.
    - **Fix Steps:**
      1. Store an `always_script: Option<MockScript>` field on `MockAdapterFactory` and clone it on demand in `create()` instead of pre-populating 6 entries.

  - [x] **45.12 [LOW] `Doctor::config_dir` ignores `XDG_CONFIG_HOME` and `self.opts.home_dir`**
    - **Location & Symbol:** `crates/ac-core/src/doctor/mod.rs:220-225` (`Doctor::config_dir`)
    - **Root Cause:** Falls back directly to `crate::platform::paths::config_dir()` when `self.opts.config_dir` is `None`, unlike `Doctor::data_dir` (`228-240`) which checks `XDG_DATA_HOME` and `self.opts.home_dir`.
    - **Trigger & Impact:** `ac doctor` tests or invocations overriding `home_dir` / `XDG_CONFIG_HOME` inspect the wrong config directory.
    - **Fix Steps:**
      1. Check non-empty `XDG_CONFIG_HOME` and `self.opts.home_dir.map(|h| h.join(".config").join("agentcontrol"))` in `Doctor::config_dir` (matching `Doctor::data_dir`) before falling back to `crate::platform::paths::config_dir()`.

  - [x] **45.13 [LOW] `run_agy_version` leaks child process on timeout**
    - **Location & Symbol:** `crates/ac-core/src/doctor/agy.rs:142-165` (`run_agy_version`)
    - **Root Cause:** Moves `child` into `child.wait_with_output()` inside `tokio::time::timeout`; on timeout (`164`), `child` is dropped without being killed or reaped.
    - **Trigger & Impact:** A hung `agy --version` subprocess stays running as an orphan/zombie process after `ac doctor` times out.
    - **Fix Steps:**
      1. Retain ownership of `child` (reading stdout/stderr via `take()` tasks and calling `child.wait()` inside `timeout`), and on timeout run `let _ = child.kill().await; let _ = child.wait().await;` before returning the timeout error.

  - [x] **45.14 [LOW] `agy_discovery` unescaped SQLite URI and single-profile failure aborts all profiles**
    - **Location & Symbol:** `crates/ac-core/src/agy_discovery.rs:214-218, 349-355` (`read_conversations_from_db`, `discover_profile_conversations`)
    - **Root Cause:** `read_conversations_from_db` opens with `SQLITE_OPEN_URI` on a raw `Path` without escaping `?`/`#` or setting `busy_timeout`, and `discover_profile_conversations` propagates `?` on a single profile's DB read (`349-355`).
    - **Trigger & Impact:** Profile paths containing `?`/`#` fail to open, and one locked or corrupt profile DB aborts conversation discovery for every other profile.
    - **Fix Steps:**
      1. Open without `SQLITE_OPEN_URI` (or properly URI-encode `db_path`) and set `conn.busy_timeout(Duration::from_secs(2))` in `read_conversations_from_db`.
      2. In `discover_profile_conversations` (`349-355`), log a warning and `continue` if reading a single profile DB fails instead of aborting the loop.

  - [x] **45.15 [LOW] `Config::save` writes non-atomically with brief non-private permission window**
    - **Location & Symbol:** `crates/ac-core/src/config.rs:104-106` (`Config::save`)
    - **Root Cause:** Calls `std::fs::write(path, body)` directly and calls `set_private_file(path)` afterward.
    - **Trigger & Impact:** A crash mid-write truncates `config.toml`, and there is a brief window where `config.toml` inherits default `umask` permissions.
    - **Fix Steps:**
      1. Write `body` to a temporary sibling file created with `0600` permissions on Unix (`OpenOptions` + `mode(0o600)`), flush/sync, and atomically `rename` it over `path`.

  - [x] **45.16 [LOW] `IpcListener::bind` has brief `umask` TOCTOU window before `set_private_file`**
    - **Location & Symbol:** `crates/ac-core/src/platform/ipc.rs:231-234` (`IpcListener::bind`)
    - **Root Cause:** Calls `UnixListener::bind(endpoint)` and applies `set_private_file(endpoint)` (`0600`) afterward.
    - **Trigger & Impact:** Creates a brief TOCTOU window where the Unix socket has process `umask` permissions if placed in a shared directory.
    - **Fix Steps:**
      1. Ensure the parent runtime directory is created/verified with `0700` permissions before `UnixListener::bind(endpoint)` so non-owners cannot traverse to the socket even during the pre-`chmod` window.

  - [x] **45.17 [LOW] `ProjectRegistry::remove` leaves orphaned entries in `workspaces`**
    - **Location & Symbol:** `crates/ac-core/src/project_registry.rs:333-346` (`ProjectRegistry::remove`)
    - **Root Cause:** Removes the project from `self.store` and `self.projects`, but never cleans up associated workspaces from `self.workspaces` or the SQLite `workspaces` table.
    - **Trigger & Impact:** Stale workspace records remain in memory and SQLite after removing a project.
    - **Fix Steps:**
      1. Delete non-active workspace records for `id` from `self.store` (or via SQLite cascade/delete) and `self.workspaces.retain(|_, w| &w.project_id != id)` inside `ProjectRegistry::remove`.

- [x] **46. [LOW] `ac-cli`, `ac-tui`, `install.sh`, & `scripts/` low-severity bugs (8 sub-items)**
  - **Locations & Symbols:**
    - `crates/ac-cli/src/bin/ac.rs:1450, 1547-1575` (`PresetCmd::Create`, `subscribe_events`)
    - `crates/ac-cli/src/init.rs:366-375` (`run_init_wizard`)
    - `crates/ac-tui/src/terminal_buffer.rs:2555-2580` (`TerminalBuffer::scroll_up`, `scroll_down`)
    - `crates/ac-tui/src/event.rs:4069-4070` (`refresh_data`)
    - `crates/ac-tui/src/app.rs:1391` (`App::apply_event`)
    - `install.sh:128, 159` (`download`, checksum verification)
    - `scripts/package-release.sh:98-103` (`SHA256SUMS` update)
  - **Root Cause & Impact:** Eight low-severity UX, ordering, scrollback, and POSIX shell portability bugs across CLI, TUI, installer, and release packaging (detailed in `46.1`–`46.8`).
  - **Fix Steps:**
    1. Complete and verify all sub-items `46.1` through `46.8` below.

  - [x] **46.1 [LOW] `PresetCmd::Create` skips `expand_tilde_working_dir`**
    - **Location & Symbol:** `crates/ac-cli/src/bin/ac.rs:1450` (`PresetCmd::Create`)
    - **Root Cause:** Passes `"working_dir": working_dir` raw without calling `expand_tilde_working_dir` (unlike `PresetCmd::Run` at line `1474`).
    - **Trigger & Impact:** Creating a preset with `--working-dir ~/repo` stores a literal `~` instead of expanding the user's home path.
    - **Fix Steps:**
      1. Map `working_dir.as_deref().map(expand_tilde_working_dir)` before building the `preset.create` JSON payload in `crates/ac-cli/src/bin/ac.rs:1450`.

  - [x] **46.2 [LOW] `ac events subscribe` prints initial `ApiResponse` ack as an event and ignores errors**
    - **Location & Symbol:** `crates/ac-cli/src/bin/ac.rs:1547-1575` (`subscribe_events`)
    - **Root Cause:** Sends `events.subscribe` and immediately prints every returned line without parsing/verifying the initial `ApiResponse` ack line.
    - **Trigger & Impact:** `ac events subscribe` outputs `{"v":1,"id":"...","ok":true,"result":{}}` as its first line and fails to surface subscription errors with non-zero exit status.
    - **Fix Steps:**
      1. Read the first line from `lines.next_line().await?`, parse it as `ApiResponse`, and bail with the server error message if `!resp.ok` before entering the event streaming loop.

  - [x] **46.3 [LOW] `run_init_wizard` redundantly calls `store.save()?` after `seed_starters()`**
    - **Location & Symbol:** `crates/ac-cli/src/init.rs:366-375` (`run_init_wizard`)
    - **Root Cause:** `store.seed_starters()?` already saves when starters are added or the file does not exist, yet `run_init_wizard` unconditionally calls `store.save()?` afterward.
    - **Trigger & Impact:** Rewrites `presets.json` on disk even when `0` starters were added.
    - **Fix Steps:**
      1. Rely on `seed_starters()`'s added count (removing the unconditional trailing `store.save()?` or only saving when `added > 0`).

  - [x] **46.4 [LOW] `TerminalBuffer::scroll_up`/`scroll_down` clamp against `self.rows` instead of `viewport_height`**
    - **Location & Symbol:** `crates/ac-tui/src/terminal_buffer.rs:2555-2580` (`TerminalBuffer::scroll_up`, `scroll_down`)
    - **Root Cause:** Clamps `scroll_offset` using `total.saturating_sub(self.rows)` (PTY height), whereas `get_visible_lines`, `alt_screen_view`, and `get_visible_lines_wrapped` clamp against `viewport_height` and wrapped line counts.
    - **Trigger & Impact:** Causes `scroll_offset` overshoot when `viewport_height < self.rows` (making initial `scroll_down` appear unresponsive) or limits scrolling when lines wrap.
    - **Fix Steps:**
      1. Accept `viewport_height` (or clamp consistently against the active rendered viewport line count and synchronize `self.rows` with `viewport_height`).

  - [x] **46.5 [LOW] `refresh_data` fetches oldest 100 events ascending while `apply_event` prepends newest-first**
    - **Location & Symbol:** `crates/ac-tui/src/event.rs:4069-4070` (`refresh_data`)
    - **Root Cause:** `client.query_events(None, Some(100))` executes `ORDER BY seq LIMIT 100`, returning the **oldest** 100 events in ascending order and overwriting `app.events`, whereas `app.apply_event` prepends new events at index `0`.
    - **Trigger & Impact:** Once `events.db` exceeds 100 events, TUI refresh drops recent events and flips list ordering.
    - **Fix Steps:**
      1. Query the latest events (e.g., via `since_seq` / descending query or reversing/sorting `app.events` descending by `seq`) so `refresh_data` and `apply_event` maintain consistent newest-first ordering of the most recent events.

  - [x] **46.6 [LOW] `App::apply_event` uses `Vec::insert(0, event)` (O(N) shift and order mismatch)**
    - **Location & Symbol:** `crates/ac-tui/src/app.rs:1391` (`App::apply_event`)
    - **Root Cause:** Calls `self.events.insert(0, event)` on a `Vec` on every incoming event.
    - **Trigger & Impact:** Causes O(N) memory shifts per event during output bursts and conflicts with `refresh_data` ordering.
    - **Fix Steps:**
      1. Switch `self.events` to a `VecDeque<AgentEvent>` (`push_front` / `pop_back` capped at max history) or append and render in reverse consistently with `refresh_data`, deduplicating by `event.seq`.

  - [x] **46.7 [LOW] `install.sh` uses non-portable `wget --show-progress` and unquoted `set -- $line` globbing**
    - **Location & Symbol:** `install.sh:128, 159` (`install.sh`)
    - **Root Cause:** Line `128` passes `--show-progress` to `wget` (unsupported on BusyBox `wget` and `wget < 1.16`); line `159` runs unquoted `set -- $line`, triggering shell pathname expansion (`*`) on binary-mode `sha256sum` lines (`<hash> *<file>`).
    - **Trigger & Impact:** Fails on Alpine/BusyBox containers using `wget`, and breaks checksum verification if `$line` contains `*` matching local filenames.
    - **Fix Steps:**
      1. Probe `wget --help` for `--show-progress` or drop `--show-progress` on `wget` fallback (using `-q`).
      2. Replace unquoted `set -- $line` at `install.sh:159` with `set -f` or POSIX parameter expansion (`cand_hash="${line%% *}"`, trimming whitespace and leading `*` safely).

  - [x] **46.8 [LOW] `scripts/package-release.sh` appends duplicate `SHA256SUMS` entries**
    - **Location & Symbol:** `scripts/package-release.sh:98-103`
    - **Root Cause:** Unconditionally executes `>> SHA256SUMS` without removing prior entries for the same `ARCHIVE_NAME`.
    - **Trigger & Impact:** Re-running packaging for the same `VERSION`/`TARGET` leaves stale/duplicate checksum lines in `SHA256SUMS`.
    - **Fix Steps:**
      1. Filter out any existing line matching `${ARCHIVE_NAME}` from `SHA256SUMS` into a temporary file, append the new checksum, and atomically `mv` over `SHA256SUMS`.

- [x] **47. [LOW] Test isolation & CI/workflow hazards (10 sub-items)**
  - **Locations & Symbols:**
    - `tests/e2e/harness/sandbox.py:212-222` (`Sandbox._write_config`)
    - `crates/ac-core/tests/daemon_shutdown_tests.rs:13-21, 90-98` (`test_daemon_graceful_shutdown_on_sigterm`, `test_daemon_graceful_shutdown_on_sigint`)
    - `crates/ac-core/src/config.rs:48-49` (`Config::default`)
    - `crates/ac-cli/tests/launcher_and_account_ux_tests.rs:271-273` (`test_credential_persistence_and_zero_secret_leakage`)
    - `crates/ac-tui/tests/agy_account_tui_tests.rs:118-120` (`legacy_add_dialog_routes_antigravity_to_the_browser_login_flow`)
    - `crates/ac-core/tests/web_companion_tests.rs:160-237, 564-608` (`test_web_ui_health_and_overview_auth`, `test_web_diff_route_expands_tilde_working_dir`)
    - `crates/ac-cli/tests/session_cli_tests.rs:80-89` (`test_client_list_conversations`)
    - `crates/ac-tui/tests/m3_tui_regression_tests.rs:160-251` (`claude_add_account_*` vs sibling tests)
    - `Cargo.toml:20-21` (`[workspace.lints.clippy]`)
    - `.github/workflows/ci.yml:42, 45` (`rust-check` job)
  - **Root Cause & Impact:** Ten test-flakiness, port-4243 collision, process-env race, host-state leakage, and CI lint enforcement gaps (detailed in `47.1`–`47.10`).
  - **Fix Steps:**
    1. Complete and verify all sub-items `47.1` through `47.10` below.

  - [x] **47.1 [LOW] `Sandbox._write_config` omits `web_enabled = false`, colliding on port `4243`**
    - **Location & Symbol:** `tests/e2e/harness/sandbox.py:212-222` (`Sandbox._write_config`)
    - **Root Cause:** Writes `ws_enabled` and `ws_bind_addr` into `config.toml` without setting `web_enabled = false`, so `Config::default()` enables Web Companion on `127.0.0.1:4243`.
    - **Trigger & Impact:** E2E test daemons contend on `127.0.0.1:4243` with any live daemon or parallel E2E run.
    - **Fix Steps:**
      1. Add `web_enabled = false\n` (or an ephemeral `127.0.0.1:0` / configurable flag) to `_write_config` in `tests/e2e/harness/sandbox.py:212-222`.

  - [x] **47.2 [LOW] `daemon_shutdown_tests.rs` omits `web_enabled = false`, racing on port `4243`**
    - **Location & Symbol:** `crates/ac-core/tests/daemon_shutdown_tests.rs:13-21, 90-98` (`test_daemon_graceful_shutdown_on_sigterm`, `test_daemon_graceful_shutdown_on_sigint`)
    - **Root Cause:** Both tests set `ws_enabled = false` in their generated `config.toml` strings without `web_enabled = false`.
    - **Trigger & Impact:** Parallel test execution causes both daemons to bind `127.0.0.1:4243`.
    - **Fix Steps:**
      1. Add `web_enabled = false` to both `config.toml` templates at `crates/ac-core/tests/daemon_shutdown_tests.rs:13-21` and `90-98`.

  - [x] **47.3 [LOW] `Config::default` enables `web_enabled: true` on fixed port `127.0.0.1:4243`**
    - **Location & Symbol:** `crates/ac-core/src/config.rs:48-49` (`Config::default`)
    - **Root Cause:** Defaults `web_enabled: true` and `web_bind_addr: "127.0.0.1:4243"` simultaneously.
    - **Trigger & Impact:** Any test or secondary daemon using `Config::default()` without explicitly disabling `web_enabled` or overriding `web_bind_addr` collides on port `4243`.
    - **Fix Steps:**
      1. Document/confirm production `web_enabled` default behavior and ensure test isolation helpers disable `web_enabled` or bind `127.0.0.1:0` (and handle bind conflicts cleanly).

  - [x] **47.4 [LOW] `launcher_and_account_ux_tests.rs` mutates `XDG_CONFIG_HOME` without `ENV_LOCK` or restore guard**
    - **Location & Symbol:** `crates/ac-cli/tests/launcher_and_account_ux_tests.rs:271-273` (`test_credential_persistence_and_zero_secret_leakage`)
    - **Root Cause:** Calls `std::env::set_var("XDG_CONFIG_HOME", tmp.path())` without holding a binary-wide `ENV_LOCK` mutex or restoring the previous `XDG_CONFIG_HOME` on drop.
    - **Trigger & Impact:** Races with concurrent tests in the same test binary and leaks the temporary path for subsequent tests.
    - **Fix Steps:**
      1. Guard with a module/binary-wide poison-safe `static ENV_LOCK: Mutex<()>` and an RAII `EnvGuard` that restores `XDG_CONFIG_HOME` on `Drop`.

  - [x] **47.5 [LOW] `agy_account_tui_tests.rs` mutates `XDG_CONFIG_HOME` without `ENV_LOCK` or restore guard**
    - **Location & Symbol:** `crates/ac-tui/tests/agy_account_tui_tests.rs:118-120` (`legacy_add_dialog_routes_antigravity_to_the_browser_login_flow`)
    - **Root Cause:** Calls `std::env::set_var("XDG_CONFIG_HOME", tmp.path())` without an `ENV_LOCK` or `Drop` restoration guard.
    - **Trigger & Impact:** Races with sibling TUI tests and leaves `XDG_CONFIG_HOME` pointing at a deleted `TempDir`.
    - **Fix Steps:**
      1. Acquire a shared `ENV_LOCK` across all env-mutating/reading tests in `crates/ac-tui/tests/agy_account_tui_tests.rs` and wrap `XDG_CONFIG_HOME` in an RAII `EnvGuard`.

  - [x] **47.6 [LOW] `web_companion_tests.rs` reads host `XDG_CONFIG_HOME` and uses function-local `HOME_LOCK`**
    - **Location & Symbol:** `crates/ac-core/tests/web_companion_tests.rs:160-237, 564-608` (`test_web_ui_health_and_overview_auth`, `test_web_diff_route_expands_tilde_working_dir`)
    - **Root Cause:** `test_web_ui_health_and_overview_auth` calls `/api/overview` (which invokes `PresetStore::load_default()` against the real user's `XDG_CONFIG_HOME`), and `test_web_diff_route_expands_tilde_working_dir` puts `static HOME_LOCK` inside one function rather than at module scope.
    - **Trigger & Impact:** Host `presets.json` leaks into test output and `HOME` mutation races with any other test reading `HOME`.
    - **Fix Steps:**
      1. Promote `ENV_LOCK` to module scope in `crates/ac-core/tests/web_companion_tests.rs` and isolate `XDG_CONFIG_HOME` + `HOME` under `ENV_LOCK` + `EnvGuard` for tests invoking `PresetStore::load_default()` or tilde expansion.

  - [x] **47.7 [LOW] `session_cli_tests.rs` scans real host `~/.gemini/antigravity-cli` and profiles**
    - **Location & Symbol:** `crates/ac-cli/tests/session_cli_tests.rs:80-89` (`test_client_list_conversations`)
    - **Root Cause:** Calls `client.list_conversations()`, which scans the real host user's `~/.gemini/antigravity-cli` and `~/.config/agentcontrol/profiles`.
    - **Trigger & Impact:** Test behavior depends on host developer workstation files instead of deterministic fixtures.
    - **Fix Steps:**
      1. Isolate `HOME` and `XDG_CONFIG_HOME` to a `tempdir()` under a module-level `ENV_LOCK` + `EnvGuard` (with synthetic conversation fixtures if needed).

  - [x] **47.8 [LOW] `m3_tui_regression_tests.rs` sibling tests read `XDG_CONFIG_HOME` concurrently without `ENV_LOCK`**
    - **Location & Symbol:** `crates/ac-tui/tests/m3_tui_regression_tests.rs:160-251` (`claude_add_account_api_key_registers_and_prepares_profile`, `claude_add_account_oauth_profile_registers_and_prepares_profile`)
    - **Root Cause:** These two tests hold `ENV_LOCK` while mutating `XDG_CONFIG_HOME`, while sibling tests in the same file (`modal_new_session_*`, `tab_agents_*`, `refresh_data_is_usable_against_live_server`) run concurrently without acquiring `ENV_LOCK` while calling code that reads `XDG_CONFIG_HOME` (`UserSettings::load`, `PresetStore::load_default`).
    - **Trigger & Impact:** Concurrent test runs observe transient temp `XDG_CONFIG_HOME` directories or host settings unpredictably.
    - **Fix Steps:**
      1. Have every test in `crates/ac-tui/tests/m3_tui_regression_tests.rs` that reads or mutates `XDG_CONFIG_HOME`/`HOME` acquire the shared `ENV_LOCK` (or avoid mutating process-wide env vars).

  - [x] **47.9 [LOW] `Cargo.toml` suppresses all default Clippy lints workspace-wide**
    - **Location & Symbol:** `Cargo.toml:20-21` (`[workspace.lints.clippy]`)
    - **Root Cause:** `[workspace.lints.clippy]` sets `all = { level = "allow", priority = -1 }`.
    - **Trigger & Impact:** Silently hides all default Clippy warnings across `ac-core`, `ac-cli`, and `ac-tui`.
    - **Fix Steps:**
      1. Remove `all = { level = "allow", priority = -1 }` (or raise it to `"warn"` / `"deny"`) in `Cargo.toml:20-21` and fix any surfaced Clippy lints across the workspace.

  - [x] **47.10 [LOW] CI `rust-check` does not fail on warnings (`-D warnings`)**
    - **Location & Symbol:** `.github/workflows/ci.yml:42, 45` (`rust-check` job)
    - **Root Cause:** Runs `cargo check --workspace --all-targets` and `cargo clippy --workspace --all-targets` without `-D warnings` (contradicting `AGENTS.md`'s 0-warning verification requirement).
    - **Trigger & Impact:** Compiler and Clippy warnings can merge through CI unnoticed.
    - **Fix Steps:**
      1. Update `.github/workflows/ci.yml:42, 45` (and the Windows check job if applicable) to enforce `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets` and `cargo clippy --workspace --all-targets -- -D warnings`.
