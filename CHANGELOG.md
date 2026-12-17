# Changelog

All notable changes to AgentControll are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.1.0] - 2026-12-17

### Added
- **Guided Onboarding Wizard (`ac init` / `agentcontroll init`)**: Interactive and `--non-interactive` setup that detects installed agent CLIs (`agy`, `claude`) and Linux sandboxing capabilities (`bwrap`, Landlock), initializes `config.toml`, `settings.json`, and starter `presets.json` before starting the daemon, and optionally registers a workspace project and account.
- **Reusable Session Presets (`ac preset` & TUI `Shift+P`)**: Create, inspect, remove, and launch named presets (`preset.list`, `preset.get`, `preset.create`, `preset.upsert`, `preset.remove`, `session.run`) bundling agent type, account/tags, project, working directory, model, execution/permission modes, kernel sandbox policy, and system instructions.
- **Claude Code Multi-Account Profile Isolation (`ADR-014`)**: Isolated per-account profiles (`~/.config/agentcontrol/profiles/<id>/` / `%APPDATA%\agentcontrol\profiles\<id>\`) using `CLAUDE_CONFIG_DIR` and `HOME` redirection, ambient auth stripping (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CONFIG_DIR`), and `ac login --provider claude` / `ac account add-claude` support (OAuth profile, `--api-key-env`, `--api-key-stdin`).
- **Kernel-Enforced Sandboxing (`[sandbox]`)**: Host filesystem and network sandboxing on Linux via `bubblewrap` (`bwrap`) and Linux Landlock LSM (`--internal-landlock-exec` PTY helper and `pre_exec` hooks), configurable globally in `config.toml` and per preset.
- **Desktop Notifications & Signed Webhooks (`[notifications]` / `ac notify`)**: Background alert dispatcher for `human_intervention_required`, `session_crashed`, and `quota_exhausted` events with per-target cooldown deduplication, OS-native notifications (`notify-send`, `osascript`, Windows Toast), HMAC-SHA256 signed webhooks (`generic_json`, `slack`, `discord`), and `ac notify test`.
- **Localhost Web Companion (`ac web`)**: Embedded HTTP/WebSocket dashboard on `127.0.0.1:4243` (`web_enabled`, `web_bind_addr`) providing `/api/health`, `/api/overview`, `/api/diff`, token-protected `/api/rpc`, and `/ws`.
- **Native Windows Support (`x86_64-pc-windows-msvc`)**: Cross-platform `platform/` abstraction using Windows Named Pipes (`\\.\pipe\agentcontroll`), native `install.ps1` PowerShell installer, WiX `.msi` installer, `.zip` release archives, and `npx agentcontroll` support.
- **Conversation Inspection & Cross-Profile Copy**: Added `ac conversation list [--account]`, `ac conversation show <CID> [--account] [--limit]`, `ac conversation copy <CID> [--from] --to [--overwrite]`, and `--from-account` on `ac session create` / `ac session run`.
- **Daemon CLI Flags**: Added `--help`, `--version`, `--config <PATH>`, and `--socket <PATH>` to `agentcontrold`.

### Changed
- **Global CLI Flags & Config Resolution**: Marked `--socket`, `--json`, and `--plain` (`-p`) as global flags across all `ac` subcommands, added formatted table and `--plain` output for `ac events query` and `ac project workspaces`, and resolved `AC_CONFIG` / `config.toml` cleanly via `Config::load_if_exists`.
- **Strict Installer & npm Checksum Verification**: Updated `install.sh` (`vijaygovindBiju/AgentControll`) and `packages/agent-control/lib/downloader.js` to require `SHA256SUMS` and verify archive SHA256 checksums before extraction (fail-closed).

### Fixed
- **Doctor & IPC Protocol Accuracy**: Fixed `ac doctor` daemon probe to use Control API v1 (`daemon.status`) and aligned `agy` credential checks with v2 schema validation; replaced silent fallbacks in `project.register`, `interaction.reply`, `policy.*`, and `session.*` with explicit `ValidationError` and `classify_error` codes.
- **Session Pause Propagation & Event Streaming**: Propagated `AgentCommand::Pause` to live adapters in `SessionManager::cmd_pause`, forwarded `NotificationConfig` to `WsServer`, expanded tilde working directories in CLI and Web Companion diff routes, and fixed `DaemonClient::subscribe_events` envelope unwrapping.
- **TUI Reliability**: Fixed Claude account creation and `pty` routing in TUI modals, preserved `AddAccount` inputs on validation errors, fixed `Tab::Agents` launch targeting, wired `CommandPalette` Copy Session ID to the system clipboard, and fixed event stream reconnection in the TUI event loop.
- **Security, Hardening & CI Audit**: Resolved all 47 audited issues ([BUG_AUDIT_README.md](docs/BUG_AUDIT_README.md)), including daemon IPC/WebSocket/Web auth hardening, sandbox path traversal guards, SQLite busy-timeout/verification resilience, PTY UTF-8 & alternate-screen buffer fixes, installer/npm download atomicity, test-env isolation, and zero-warning `clippy`/`rustfmt` CI enforcement.

## [1.0.13] - 2026-11-17

### Fixed
- **Daemon Graceful Shutdown & Socket Cleanup**: Handled SIGTERM alongside SIGINT in `agentcontrold` using `tokio::select!`. IPC socket file is now guaranteed to be cleaned up on graceful shutdown or process termination, preventing stale socket errors on restart (resolves #2).
- **Session Resumption for Stopped & Crashed Sessions**: Allowed `session.resume` in `SessionManager` and the state machine to restart sessions in `Stopped` and `Crashed` states with their preserved launch configuration, workspace, and account context (resolves #1).
- **TUI Session Re-run Navigation**: Pressing `Space` to re-run a stopped or crashed session automatically focuses and navigates the session detail view to the newly started session.

### Added
- **CLI Conversation Resumption**: Added `-c` / `--conversation <ID>` flags to `ac session create` and `ac session run` to launch or resume specific Antigravity conversations.
- **On-Demand Conversation Inspection**: Added `ac conversation list` and `ac session discover` commands to discover and inspect existing Antigravity conversations across host (`~/.gemini/`) and account profile storage without polluting the active session list.
- **TUI Conversation Resume Field**: Added an optional "Resume Conversation ID" input field to `StartSessionForm` in the New Session modal.

## [1.0.12] - 2026-10-24

### Changed
- Removed automatic Antigravity conversation discovery from daemon startup and TUI refresh. Existing Antigravity conversations are no longer imported into the Sessions list.
- Removed the session discovery command from IPC and the CLI.

## [1.0.11] - 2026-10-22

### Fixed
- **Resume conversations created outside AgentControll**: Import the selected conversation's summary index entry into the isolated account profile along with its trajectory database, allowing Antigravity to resolve and resume external conversations.
- Preserve the host Antigravity history and existing profile conversations during the import.

## [1.0.10] - 2026-10-22

### Added
- **Cross-device Antigravity sign-in**: Added a QR-enabled browser portal, support for completing sign-in from another device, and a pasted OAuth redirect fallback in the CLI and TUI.
- **Antigravity conversation discovery and resume**: Discover local conversations from host and isolated account profiles, display them in the Sessions view, and resume a selected conversation with its account and workspace context.
- **Terminal themes**: Added 13 color palettes and applied selected theme colors throughout TUI tabs and dialogs.

### Changed
- Improved Antigravity account login guidance and documented cross-device and headless login flows.
- Updated release and install examples to version 1.0.10.

## [1.0.9] - 2026-10-10

### Added
- **Configurable Keybindings**: Introduced customizable keybindings across the TUI with persistence in user settings (`KeybindingsConfig`). Users can view, rebind via interactive modal key-capture, or reset bindings to default for actions including detach, fullscreen toggle, split pane focus, command palette, URL picker, session steer, resume, and account switching.
- **Interactive Shell Agent Providers**: Added native support for `shell`, `bash`, and `zsh` agent types within the composite adapter factory to run standard shell sessions alongside coding agents.
- **Scriptable Plain CLI Output**: Added `--plain` (`-p`) flag to `ac` CLI for clean, tab-delimited output without decorative headers or borders, automatically enabled when stdout is redirected to non-terminal unix pipes.
- **OSC 52 Clipboard Integration**: Supported OSC 52 ANSI clipboard escape sequences in `TerminalBuffer` with automatic base64 decoding and system clipboard synchronization.

### Changed
- Refactored settings view into an interactive multi-tab configuration interface with real-time keybinding remapping.

## [1.0.8] - 2026-10-08

### Fixed
- **Terminal buffer input and PTY dimension synchronization**: Fixed visual artifacts and ghost prompt text when running interactive agent CLIs (such as Antigravity `agy` running Bubbletea).
  - Dynamically allocated PTY instances with the user's actual terminal dimensions (`initial_rows`, `initial_cols`) from frame 0 rather than hardcoded 24×80, preventing startup banners (such as `dismiss` tags) from wrapping and detaching.
  - Synchronized internal virtual terminal dimensions (`app.resize_session_terminals`) immediately upon entering session views from Dashboard and Sessions tabs.
  - Enhanced trailing blank space detection (`is_blank_trailing_space`) in `TerminalBuffer` to ensure styled spaces emitted by CLI backspace/erase sequences (`\x08 \x08`) properly wipe erased characters without leaving stale ghost text on the screen.

### Added
- Automated unit and regression tests for frame-0 PTY dimension allocation and styled trailing space prompt erasure.

## [1.0.7] - 2026-10-07

### Fixed
- **Antigravity (`agy`) account switching isolation from host desktop keyrings**: Fixed an issue where `agy` would bypass its isolated profile token and authenticate as the host machine's primary desktop account on Linux. Injected `DBUS_SESSION_BUS_ADDRESS="disabled:"` into child `agy` process environments to neutralize D-Bus Secret Service lookups, forcing `agy` to source authentication exclusively from its profile token file (`~/.config/agentcontrol/profiles/<id>/.gemini/antigravity-cli/antigravity-oauth-token`).
- **System diagnostics (`ac doctor`)**: Added `env.keyring_isolation` diagnostic check to verify that host D-Bus keyring interception is blocked on child process sessions.

## [1.0.6] - 2026-10-07

### Fixed
- **Account selection bug in TUI launch form**: Fixed a bug where the persisted `default_account` setting would override the currently selected account in the UI. When users selected a different account in the Accounts tab and pressed `n` to start a new session, the form would incorrectly use the stale default account instead of the user's current selection. The fix prioritizes the currently selected account from the UI, using the persisted default only as a fallback when no account is selected.

## [1.0.0] - 2026-09-22

Initial production-ready release of AgentControll — the multi-account supervision and orchestration daemon for coding agents.


### Highlights

- **Seamless Multi-Account Agent Switching**: Run multiple accounts across providers (e.g., Anthropic Claude Code, OpenAI, Generic PTY CLI tools) and switch identities without manual logout/login cycles.
- **Controlled Process Hand-Off**: Versioned session snapshots allow transitioning running agents between accounts with preserved project workspaces and execution metadata.
- **Autonomous Policy Engine & Approval Inbox**: Declarative rule evaluation with a hardcoded never-auto-approve boundary for destructive commands (`rm`, `sudo`, `curl | sh`, `force push`).
- **Unified Transports**: Full parity between local Unix Domain Socket IPC and authenticated WebSocket loopback (`ws://127.0.0.1:4242`).
- **Granular Token Scopes**: Strict capability isolation (`read`, `write`, `admin`) preventing read-only telemetry clients from mutating daemon state.
- **High-Performance Event Sourcing**: Append-only SQLite WAL store achieving >72,000 events/sec batch ingestion and sub-second recovery of 10,000 sessions from 100,000 events.
- **Terminal User Interface (TUI)**: Full-screen interactive dashboard built with Ratatui and Crossterm, featuring live event streaming, modal approval/question answering, and interactive account switching.

### Added

#### Phase 1 — Core Daemon & State Machine
- `AgentSession` state machine enforcing 10 lifecycle states (`Idle`, `Starting`, `Working`, `WaitingForHuman`, `Paused`, `RateLimited`, `Stopping`, `Stopped`, `Failed`, `Crashed`).
- SQLite append-only event store with sequential gap detection and monotonic IDs.
- Deterministic Mock adapter for offline lifecycle testing and crash back-off validation.
- CLI subcommands for session lifecycle management (`session.create`, `session.start`, `session.pause`, `session.resume`, `session.stop`).

#### Phase 2 — Account Manager & Project Registry
- Account registry supporting state transitions (`Active`, `Exhausted`, `Disabled`), tag filtering, and concurrency limits.
- Deterministic least-loaded account selection strategy with tie-breaking on account ID.
- Project and workspace registry supporting `Shared` and `WorktreePerSession` git workspace policies.

#### Phase 3 — Interaction Hub & Policy Engine
- Human-in-the-loop interaction hub managing approval requests, user questions, and notifications.
- Declarative policy rules with priority ordering and condition operators (`Equals`, `Contains`, `StartsWith`, `EndsWith`, `Regex`).
- Absolute `NeverAutoApprove` boundary enforcing mandatory human escalation for destructive filesystem and network operations.
- SQLite-backed audit log capturing all automated and human decisions.

#### Phase 4 — Real Agent Adapters
- Claude Code structured adapter consuming child-process NDJSON streaming events (`control_request`, `progress`, `text`).
- Generic PTY adapter using pseudo-terminal allocation (`portable-pty`) and regex pattern matching to interact with arbitrary CLI agents.
- Composite adapter factory routing sessions to appropriate backends by agent type.

#### Phase 5 — Terminal User Interface (TUI)
- Multi-tab Ratatui dashboard (`Sessions`, `Inbox`, `Accounts`, `Projects`, `Events`).
- Real-time event streaming and UI updating over local Unix domain sockets.
- Modal dialogs for human approval, freeform question replies, and interactive account switching.
- Comprehensive headless rendering test suite using `ratatui::backend::TestBackend`.

#### Phase 6 — Seamless Multi-Account Agent Switching
- Provider-neutral account switching abstraction distinguishing idle re-binding from active session hand-offs.
- Controlled session hand-off lifecycle (`AccountSwitchStarted`, `SessionSnapshotCreated`, `SessionHandOffCompleted`) preserving workspace and project context.
- Provider capabilities model declaring restart requirements and context preservation guarantees.
- Strict credential indirection (`env:<VAR>` or `ref:<ID>`), guaranteeing raw credentials never enter SQLite, events, audit records, errors, snapshots, or TUI displays.

#### Phase 7 — External API v1 & WebSocket Loopback
- Frozen Control API wire schema v1 with version mismatch rejection.
- Embedded authenticated WebSocket loopback server with `Authorization: Bearer <TOKEN>` or `x-agent-control-token` header parsing.
- Granular token authorization scopes (`read`, `write`, `admin`).
- Advanced subscription filtering by event kinds, `session_id`, `project_id`, and `account_id` with historical catch-up replay (`since_seq`).

#### Phase 8 — Hardening, Security Audit & Migration Tooling
- Automated security audit suite verifying threat models T1–T5 in `docs/SECURITY.md`:
  - T1: Zero credential leakage in snapshots, database columns, event queries, and API responses.
  - T2: Socket permissions (`0600`) and read-only token mutation prevention.
  - T3: Tamper-proof never-auto-approve boundary.
  - T4: Workspace directory traversal and escape containment.
  - T5: Malicious shell and SQL injection immunity in steer messages and task descriptions.
- Robustness and fuzz test suite verifying wire parsers against deeply nested JSON (500 levels), 2MB oversized payloads, malformed NDJSON, ANSI escapes, and ReDoS attacks.
- High-throughput batch ingestion (`EventStore::append_batch`) yielding >72,000 events/second.
- Performance benchmark demonstrating recovery of 10,000 sessions from 100,000 events in ~808 milliseconds (beating the < 5.0-second threshold).
- Diagnostic integrity and replay CLI subcommands (`ac events verify` and `ac events replay`).

#### User Experience Layer & Multi-Account UX
- Two-layer CLI architecture: `agentcontroll` and `agy` for normal developers, `ac` for power-user scripting and automation.
- `agy "Account Label"` direct launcher with automatic daemon spawning, friendly account label resolution, and interactive session attachment.
- Automatic interactive account selector for `agy` with cooldown tracking and concurrency limit displays.
- Automated OAuth 2.0 PKCE loopback authentication on `127.0.0.1:0` (`agy account add`) with manual code and pasted-redirect callback fallbacks.
- Secure `0600` credential file persistence (`~/.config/agentcontrol/credentials/agy_<id>.json`) referenced solely by `ref:antigravity:<id>`.

#### Post-v1 Hardening & Interactive Terminal Ergonomics
- Dedicated Agent Terminal view with full ANSI virtual screen buffer ([`terminal_buffer.rs`](crates/ac-tui/src/terminal_buffer.rs)) supporting alternate screen buffers (`1049h`/`1049l`), cursor positioning, scroll regions, and truecolor ANSI rendering.
- Multi-byte UTF-8 stream decoder (`decode_utf8_stream`) ensuring UTF-8 glyphs split across chunk boundaries are never corrupted into `U+FFFD`.
- Anti-deadlock PTY architecture: non-blocking `try_send` dispatch, 8KB burst read buffers, and 512-item per-session event queues eliminating reader thread deadlocks during large generation bursts.
- Transparent key forwarding: `Esc` is forwarded directly to the agent PTY (for vi/nano modes, dialog dismissals, and agy prompt interactions), while `Ctrl+Q` cleanly detaches back to the supervisor dashboard.
- Streamlined 6-tab navigation (`1: Dashboard`, `2: Sessions`, `3: Accounts`, `4: Activity`, `5: Agents`, `6: Settings`).
- Centralized Settings hub with 9 keyboard-navigable sections (General, Accounts, Projects & Workspaces, Agents, Models, Permissions, Authentication, Terminal, Security), persistent to `~/.config/agentcontrol/settings.json`.
- Decoupled Antigravity execution modes (`Default`, `Accept Edits`, `Plan`) from permission boundaries (`Normal`, `Dangerously Skip Permissions` with a strict confirmation modal).
- Interactive session launch modal (`n`) with shell-style `Tab` directory path completion and interactive filtering.
- Isolated account profiles (`~/.config/agentcontrol/profiles/<account-id>/`) with `HOME` redirection and ambient Google credential stripping.
