# AgentControll 🎛️

> **A local-first supervisor daemon, PTY terminal multiplexer, and control plane for coding agents.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange.svg)](https://www.rust-lang.org)
[![NPM](https://img.shields.io/npm/v/agentcontroll.svg?style=flat&logo=npm)](https://www.npmjs.com/package/agentcontroll)
[![Platform](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS%20%7C%20Windows-brightgreen.svg)]()
[![Status](https://img.shields.io/badge/Release-v1.1.0-success.svg)](CHANGELOG.md)

> **Status:** Version 1.1.0. See the [release notes](CHANGELOG.md#110---2026-12-15) for this update.

---

## Screenshots

### Supervisor Dashboard
The main control plane dashboard displaying active agent sessions, multi-account pools, system telemetry (CPU, memory, event rate), and live event streams.

![Supervisor Dashboard](Pictures/screenshot-2026-10-02_12-20-24.png)

### Full-Screen Virtual ANSI Terminal
Interactive agent execution inside a dedicated virtual terminal buffer (`crates/ac-tui/src/terminal_buffer.rs`) with truecolor rendering, alternate screen support, and instant detach hotkeys (`Ctrl+Q` or `Ctrl+]`).

![Attached Agent Terminal](Pictures/screenshot-2026-10-02_12-20-17.png)

### Interactive Session Launcher
Launch coding agents with shell-style `Tab` directory completion, account binding, execution mode selection, and safety boundaries.

![Session Launcher Modal](Pictures/screenshot-2026-10-02_12-20-10.png)

### Real-Time Activity Stream & Audit Trail
Structured event stream logging every state transition, tool execution, and approval payload for complete operational visibility.

![Activity Stream](Pictures/screenshot-2026-10-02_12-20-40.png)

---

## Table of Contents

1. [Screenshots](#screenshots)
2. [What is AgentControll?](#what-is-agentcontroll)
3. [What Problem It Solves](#what-problem-it-solves)
4. [Features](#features)
5. [Installation](#installation)
6. [Platform Support](#platform-support)
7. [Supported Agents](#supported-agents)
8. [Architecture Overview](#architecture-overview)
9. [Quick Start & Usage](#quick-start--usage)
10. [Configuration](#configuration)
11. [Accounts & Authentication](#accounts--authentication)
12. [Working Directories & Projects](#working-directories--projects)
13. [Execution Modes](#execution-modes)
14. [Permission & Access Controls](#permission--access-controls)
15. [TUI Controls](#tui-controls)
16. [Security](#security)
17. [Troubleshooting](#troubleshooting)
18. [Development](#development)
19. [Testing](#testing)
20. [Roadmap](#roadmap)
21. [Contributing](#contributing)
22. [License](#license)

---

## What is AgentControll?

**AgentControll** is a local supervisor daemon, interactive terminal interface, and automation CLI that manages the complete lifecycle of coding agents—such as **Google Antigravity (`agy`)**, **Claude Code**, **Codex**, and **Devin CLI**.

It coordinates multiple agent processes across different repositories and accounts, supervises interactive PTY streams, isolates credentials per profile, automates permissions, and maintains an append-only event log persisted in SQLite.

Antigravity support is managed through the AgentControll TUI. AgentControll
does not install or provide an `agy` command; any `agy` executable on your
PATH remains the separate Antigravity CLI installed on your system.

---

## What Problem It Solves

Developers running coding agents across various projects, teams, and accounts encounter significant friction:
- **Terminal Fragmentation:** Running multiple agents in disconnected terminal tabs leads to lost context, untracked tool invocations, and unmonitored processes.
- **Credential Collisions:** Managing multiple provider accounts (e.g., personal vs. work Google/Gemini accounts) in a shared home directory causes token overwrites and accidental cross-billing.
- **Quota Exhaustion:** When an agent encounters provider rate limits or token exhaustion, work halts without a mechanism to capture a context snapshot and rotate to an alternate account.
- **Audit & Safety Blind Spots:** Autonomous agents executing shell commands require consistent guardrails and a tamper-evident audit trail of tool decisions and approvals.

AgentControll solves this by operating as a unified local supervisor: it pools accounts, isolates execution workspaces, provides interactive human-in-the-loop steering, and enforces declarative security policies.

---

## Features

- **Instant Launch via npm / NPX (Recommended):** Run directly with zero compilation via `npx agentcontroll` or install globally with `npm install -g agentcontroll`. Verified prebuilt binaries are automatically fetched and cached for your platform.

- **Full-Screen Virtual ANSI & TrueColor Terminal (`TerminalBuffer`):**
  - Dedicated virtual terminal buffer (`crates/ac-tui/src/terminal_buffer.rs`) with 256-color, 24-bit TrueColor (RGB), scrollback history, and alternate screen (`1049h`/`1049l`) emulation.
  - **Distraction-Free Full Screen (`Ctrl+F`):** Instantly maximizes the terminal to 100% edge-to-edge screen space with no headers or footers; pressing `Ctrl+F` again restores the normal layout.
  - **Non-Destructive Cursor Navigation:** Full arrow key navigation (`Left` / `Right` / `Up` / `Down` / `Home` / `End`) without deleting or corrupting input characters; non-destructive `cub1` (`\x08`) and intelligent trailing whitespace cleanup for terminal echoes (`\x08 \x08`).
  - **Mouse Selection & Edge Autoscrolling:** Click-and-drag text selection with multi-click word/line granularity and automatic edge scrolling when dragging beyond viewport boundaries.
  - **Incremental Scrollback Search (`/`):** Live regex search modal across all historical lines with match count and `n` / `N` navigation.
  - **Interactive URL Picker (`o`):** Scans buffer for standard URLs and OSC 8 hyperlinks to open (`Enter`) or copy (`c`).
  - **Visual Mode (`v`) & Multi-Line Prompt History:** Vi-like keyboard selection mode and complete multi-line prompt submission recall.
  - **Transparent Key Forwarding:** `Esc` passes directly to agent processes (for nano, vi, fzf, and CLI prompts), while `Ctrl+]` or `Ctrl+Q` safely detaches back to the supervisor dashboard.
  - **Stream-Safe Multi-Byte UTF-8:** `decode_utf8_stream` buffers split bytes across PTY chunks, preserving emojis and Braille spinners (`⡿`, `⢿`, `⣻`).
- **Multi-Account Pooling & Controlled Hand-Off:**
  - Maintain multiple provider accounts with concurrency caps, cooldown tracking, and quota health status.
  - Seamlessly hand off tasks: capture context snapshots and switch accounts without re-entering prompts.
- **Decoupled Execution & Permission Modes:**
  - Independently configure execution modes (`Default`, `Accept Edits`, `Plan`) and safety levels (`Normal`, `Dangerously Skip Permissions` with required confirmation modal).
- **Interactive Directory Completion:**
  - Shell-style `Tab` completion for arbitrary filesystem paths with live filtering in the session launcher.
- **Cross-Device Antigravity Sign-In:**
  - Complete Google OAuth login from the local browser, a shareable sign-in portal on another device, or a pasted redirect URL. The TUI can display a QR code for opening the portal on a phone or tablet.
- **Selectable Terminal Themes:**
  - Choose from 13 built-in color palettes. The selected theme is applied throughout navigation, session views, settings, dialogs, and terminal UI panels.
- **Profile & Credential Isolation (`agy` & `claude`):**
  - Every Antigravity (`agy`) and Claude Code (`claude`) account runs in an isolated profile directory (`~/.config/agentcontrol/profiles/<account-id>/` on Unix, `%APPDATA%\agentcontrol\profiles\<account-id>\` on Windows), redirecting `HOME` (and `CLAUDE_CONFIG_DIR` for Claude), neutralizing desktop keyring D-Bus lookups (`DBUS_SESSION_BUS_ADDRESS="disabled:"` on Unix), and stripping ambient credentials from the environment.
- **Guided Onboarding & Reusable Session Presets (`ac init`, `ac preset`):**
  - `ac init` detects installed CLIs (`agy`, `claude`) and Linux sandboxing capabilities, initializes `config.toml`, `settings.json`, and starter presets, and guides account/project setup.
  - `ac preset` and TUI `Shift+P` bundle agent type, account/tags, project, working directory, model, execution/permission modes, and sandbox policy into reusable one-command templates.
- **Kernel-Enforced Filesystem & Network Sandboxing (`[sandbox]`):**
  - On Linux, wraps spawned agent processes in `bubblewrap` (`bwrap`) or Linux Landlock LSM (`--internal-landlock-exec` / `pre_exec`) with strict workspace, temp, and active-profile scoping.
- **Desktop Notifications & Signed Webhooks (`[notifications]`, `ac notify`):**
  - Sends OS-native alerts (`notify-send`, `osascript`, Windows Toast) and HMAC-SHA256 signed JSON/Slack/Discord webhooks for `human_intervention_required`, `session_crashed`, and `quota_exhausted` events.
- **Localhost Web Companion (`ac web`):**
  - Embedded HTTP/WebSocket dashboard on `http://127.0.0.1:4243` providing daemon overview, session git diff inspection, token-protected RPC, and live event streaming.
- **Automated Health & Isolation Diagnostics (`doctor`):**
  - Run `agentcontroll doctor` (or `ac doctor`) for instant, non-destructive verification of system compatibility, SQLite database integrity, file permissions, account profile isolation, ambient credential leaks, and external `agy` resolution.
- **Cross-Platform Transport Control API:**
  - POSIX Unix domain socket (`0600` permissions) on Linux/macOS and Named Pipe (`\\.\pipe\agentcontroll`) on Windows for local CLI/TUI IPC.
  - Loopback WebSocket (`127.0.0.1:4242`) and Web Companion (`127.0.0.1:4243`) with token-based scopes (`read`, `write`, `admin`) for external tooling.
- **Policy Engine & Audit Trail:**
  - Declarative policy rules with a hardcoded never-auto-approve boundary (`sudo`, `rm`, `curl`, `git push --force`).
  - Append-only SQLite event store recording every state change, approval, and command.

- **Configurable Keybindings & Interactive Settings:**
  - Fully customizable hotkeys across all supervisor navigation and terminal actions (`KeybindingsConfig`).
  - Interactive key capture modal in Settings view (`6`) to rebind any shortcut on the fly with instant persistence to `~/.config/agentcontrol/settings.json`.
- **Native Interactive Shell & CLI Adapters:**
  - Direct support for `shell`, `bash`, and `zsh` agent types in addition to AI coding agents, allowing supervised multi-terminal execution with session history, split views, and full PTY control.
- **OSC 52 ANSI Clipboard Synchronization:**
  - Terminal emulator automatically intercepts OSC 52 clipboard sequences (`\x1b]52;c;<base64>\x07`) emitted by agents, decoding and synchronizing text directly with the system clipboard.
- **Scriptable Plain CLI Mode (`ac --plain` / `-p`):**
  - High-performance, tab-delimited plain text output for all `ac` CLI subcommands (`sessions`, `accounts`, `projects`, `doctor`) without decorative Unicode borders, automatically enabled when standard output is piped to unix scripts or tools.

---

## Installation

### npm / NPX — Recommended

The official npm package [`agentcontroll`](https://www.npmjs.com/package/agentcontroll) (v1.1.0) is the recommended distribution method for Linux, macOS, and Windows. It requires Node.js (>= 18) and automatically fetches the prebuilt, SHA256-verified binary for your platform.

**Run immediately without global installation:**
```bash
npx agentcontroll
```

**Or install globally:**
```bash
npm install -g agentcontroll
agentcontroll
```

#### Available CLI Commands & Aliases

Installing `agentcontroll` globally provides four CLI entry points in your environment:

| Command | Purpose |
|:---|:---|
| `agentcontroll` | Primary interactive terminal UI dashboard and supervisor launcher. |
| `agent-control` | Backward-compatible alias for `agentcontroll`. |
| `agentcontrold` | Background supervisor daemon service (runs headless or as a system service). |
| `ac` | Universal agent control plane CLI (sessions, projects, and daemon IPC; supports `--json` and `--plain` / `-p` for shell scripts). |
| `agentcontroll doctor` | Run automated, non-destructive health and account isolation diagnostics (`--deep`, `--json`). |
| `ac doctor` | Direct doctor command invocation via the `ac` CLI tool. |

Antigravity accounts are added, switched, and removed from the AgentControll
TUI. The external `agy` CLI must already be installed separately for
Antigravity sessions. AgentControll does not own, install, or package `agy`.

---

### Standalone Shell Installer (Linux & macOS)

For Unix environments without Node.js or npm, install precompiled release binaries directly to `~/.local/bin` (or `/usr/local/bin` if run with root privileges):

```bash
curl -fsSL https://raw.githubusercontent.com/vijaygovindBiju/AgentControll/main/install.sh | sh
```

You can customize the installation using environment variables:
```bash
# Specify target directory
curl -fsSL https://raw.githubusercontent.com/vijaygovindBiju/AgentControll/main/install.sh | BIN_DIR=/usr/local/bin sh

# Install a specific release version
curl -fsSL https://raw.githubusercontent.com/vijaygovindBiju/AgentControll/main/install.sh | AGENTCONTROL_VERSION=1.1.0 sh
```

---

### Native Windows Installer (PowerShell)

Install precompiled Windows x64 binaries (`%LOCALAPPDATA%\agentcontrol\bin`) with mandatory SHA256 verification and automatic User `PATH` setup:

```powershell
irm https://raw.githubusercontent.com/vijaygovindBiju/AgentControll/main/install.ps1 | iex
```

---

### Prebuilt Binaries & Packages (GitHub Releases)

Download precompiled archives, `.msi` / `.deb` / `.rpm` packages, and checksums directly from [GitHub Releases](https://github.com/vijaygovindBiju/AgentControll/releases):

1. Download the archive and checksums for your platform:
   ```bash
   # Example: Linux x86_64
   curl -LO https://github.com/vijaygovindBiju/AgentControll/releases/download/v1.1.0/agentcontroll-v1.1.0-x86_64-unknown-linux-gnu.tar.gz
   curl -LO https://github.com/vijaygovindBiju/AgentControll/releases/download/v1.1.0/SHA256SUMS
   ```

2. Verify integrity:
   ```bash
   sha256sum --check --ignore-missing SHA256SUMS
   ```

3. Extract binaries:
   ```bash
   tar -xzf agentcontroll-v1.1.0-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/bin/
   ```

Available release artifacts:
- `agentcontroll-v1.1.0-x86_64-unknown-linux-gnu.tar.gz` (Linux x86_64) + `.deb` and `.rpm` packages
- `agentcontroll-v1.1.0-x86_64-apple-darwin.tar.gz` (macOS Intel)
- `agentcontroll-v1.1.0-aarch64-apple-darwin.tar.gz` (macOS Apple Silicon)
- `agentcontroll-v1.1.0-x86_64-pc-windows-msvc.zip` & `agentcontroll-v1.1.0-x86_64-pc-windows-msvc.msi` (Windows x86_64)

---

### Build from Source

Build directly from source using Cargo (Rust 1.80+ required):

```bash
git clone https://github.com/vijaygovindBiju/AgentControll.git
cd AgentControll
cargo build --release --workspace
cp target/release/{agentcontroll,agent-control,agentcontrold,ac} ~/.local/bin/
```

For complete platform details and options, see [docs/INSTALL.md](docs/INSTALL.md).

---

## Platform Support

AgentControll provides precompiled native release binaries for the following targets:

| Operating System | Architecture | Target Triple | Distribution Channels | Native Support Status |
|:---|:---|:---|:---|:---|
| **Linux** | `x86_64` (AMD64) | `x86_64-unknown-linux-gnu` | npm, Shell installer, `.deb`, `.rpm`, `PKGBUILD`, Releases, Source | **Available** (Tier 1) |
| **macOS** | `x86_64` (Intel) | `x86_64-apple-darwin` | npm, Shell installer, Homebrew, Releases, Source | **Available** |
| **macOS** | `aarch64` (Apple Silicon M1–M4) | `aarch64-apple-darwin` | npm, Shell installer, Homebrew, Releases, Source | **Available** |
| **Windows** | `x86_64` (AMD64) | `x86_64-pc-windows-msvc` | npm, `install.ps1`, `.msi`, `.zip`, Releases, Source (plus WSL2) | **Available** |

> [!NOTE]
> **Windows Notes:** Native Windows (`x86_64-pc-windows-msvc`) uses Windows Named Pipes (`\\.\pipe\agentcontroll`) for IPC, Windows ConPTY (`portable-pty`), and `%APPDATA%\agentcontrol\` / `%LOCALAPPDATA%\agentcontrol\` for configuration and data. Linux-only kernel sandboxing (`bubblewrap` / Landlock) is skipped automatically on Windows/macOS unless `strict = true`. WSL2 is also supported for Linux workflows.

---

## Supported Agents

| Agent | Adapter | Protocol / Transport | Capabilities |
|:---|:---|:---|:---|
| **Google Antigravity (`agy`)** | `PtyAdapter` | Native PTY with Profile Isolation | Multi-account OAuth PKCE, login-link handoff, execution modes (`accept-edits`, `plan`), model flags, permission bypass. |
| **Claude Code** | `ClaudeAdapter` | Structured NDJSON / PTY fallback | `--output-format stream-json`, tool approvals, rate-limit back-off, terminal interaction. |
| **Generic CLI Agent** | `PtyAdapter` | Pseudo-Terminal (`portable-pty`) | Regex pattern matching for prompts; POSIX signal controls (`SIGSTOP`, `SIGCONT`, `SIGTERM`, `SIGKILL`). |
| **Codex / Devin CLI** | `PtyAdapter` | Pseudo-Terminal | Interactive session supervision, ANSI terminal streaming, and workspace binding. |
| **Interactive Shells (`shell`, `bash`, `zsh`)** | `PtyAdapter` | Native Shell PTY | Launch arbitrary bash/zsh shell sessions under supervision with split-pane support and session history. |
| **Mock Agent** | `MockAdapter` | In-Memory Event Simulation | Deterministic testing of state machines, crashes, and policy escalations without external APIs. |

For detailed adapter architecture, see [docs/AGENTS.md](docs/AGENTS.md) and [docs/ADAPTERS.md](docs/ADAPTERS.md).

---

## Architecture Overview

```text
┌──────────────────────────────── Human Interfaces ────────────────────────────────┐
│      Ratatui TUI (`agentcontroll` / `ac-tui`)    │   CLI (`ac`)  │  Web Companion  │
└────────────────────────────────────────┬─────────────────────────────────────────┘
                                         │ Control API (Unix Socket / Named Pipe / Loopback WS)
┌────────────────────────────────────────▼─────────────────────────────────────────┐
│                              Control Core (Daemon)                               │
│                                                                                  │
│  ┌──────────────────┐    ┌───────────────────────────────────────────────────┐   │
│  │ Session Manager  │───▶│            Agent Session State Machine            │   │
│  └────────┬─────────┘    └───────────────────────────────────────────────────┘   │
│           │                                                                      │
│  ┌────────┴─────────┐    ┌──────────────────┐    ┌───────────────────────────┐   │
│  │ Account Manager  │    │ Project Registry │    │ Interaction Hub ◀──▶      │   │
│  └──────────────────┘    └──────────────────┘    │ Policy Engine             │   │
│                                                  └───────────────────────────┘   │
│  ┌────────────────────────────────────────────────────────────────────────────┐  │
│  │                  Event Bus  ───▶  Event Store (SQLite)                     │  │
│  └────────────────────────────────────────────────────────────────────────────┘  │
└────────────────────────────────────────┬─────────────────────────────────────────┘
                                         │ Adapter Contract (In-Process Channels)
┌────────────────────────────────────────▼─────────────────────────────────────────┐
│ Adapters: Google Antigravity (agy) │ Claude Code │ Generic PTY │ Mock             │
└────────────────────────────────────────┬─────────────────────────────────────────┘
                                         │ Child Processes (PTY / stdio pipes)
┌────────────────────────────────────────▼─────────────────────────────────────────┐
│                            Supervised Coding Agents                              │
│      (cwd = Workspace Directory, HOME = Account Profile, Clean Environment)      │
└──────────────────────────────────────────────────────────────────────────────────┘
```

For in-depth specifications, see:
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): Component responsibilities, threading, and lifecycle.
- [docs/DATA_FLOW.md](docs/DATA_FLOW.md): Step-by-step sequence diagrams for core workflows.
- [docs/INTERFACES.md](docs/INTERFACES.md): Wire protocols, command schemas, and adapter contracts.

---

## Quick Start & Usage

### 1. Initialize & Launch the Supervisor Dashboard

```bash
# Optional first-time onboarding wizard (configures sandbox, presets, project, account)
ac init

# Launch the interactive dashboard (auto-starts agentcontrold)
agentcontroll
```

### 2. Connect an Account (`agy` or `claude`)

Press **`a`** in the TUI (Accounts/Dashboard) or run from the CLI:

```bash
ac login --provider agy --name "Work Google"
ac login --provider claude --name "Work Claude"
```

- **Browser Login:** Opens your browser to complete Google OAuth sign-in.
- **Handoff Login:** Generates a login URL to complete on any machine; paste the redirect URL back into Agent Control.
- **Import Local Token:** Automatically imports existing tokens from `~/.gemini/antigravity-cli/`.

### 3. Launch an Agent Session

Press **`n`** from the TUI to open the **Start Session** modal (or **`Shift+P`** to launch from a saved preset):
1. Select target agent (`agy`, `claude`, `pty`), or pick a preset.
2. Type working directory with **`Tab`** completion.
3. Select account, execution mode, and permission boundary.
4. Press **Enter** on **`[ Start Session ]`**.

For complete walkthrough, see [docs/QUICKSTART.md](docs/QUICKSTART.md).

---

## Configuration

Agent Control works out of the box with zero required configuration. To customize defaults, create `~/.config/agentcontrol/config.toml`:

```toml
# Path to SQLite database
db_path = "~/.local/share/agentcontrol/events.db"

# Path to IPC endpoint (Unix domain socket on Unix, Named Pipe on Windows)
# Unix default: $XDG_RUNTIME_DIR/agentcontrol.sock
# Windows default: \\.\pipe\agentcontroll
socket_path = "/run/user/1000/agentcontrol.sock"

# Maximum restart attempts before marking a crashed session as Failed
max_restarts = 3

# Daemon logging level
log_level = "info"

# WebSocket & Web Companion servers (strictly loopback)
ws_enabled = true
ws_bind_addr = "127.0.0.1:4242"
web_enabled = true
web_bind_addr = "127.0.0.1:4243"

[sandbox]
enabled = false
backend = "auto"        # auto | bubblewrap | landlock | off
strict = false
allow_network = true

[notifications]
desktop_enabled = true
cooldown_secs = 10
```

See [docs/CONFIGURATION.md](docs/CONFIGURATION.md) for full configuration reference and environment variables.

---

## Accounts & Authentication

Agent Control treats provider accounts as first-class, rotatable resources. Antigravity authentication lives in `crates/ac-core/src/agy_auth.rs`, and Claude Code profile isolation lives in `crates/ac-core/src/claude_auth.rs`.

### Account Management

Open `agentcontroll` and use the TUI account controls (or `ac login --provider agy|claude`) to add, switch, inspect, and remove accounts.

### Isolation Model

- **Zero Secret Exposure:** Credentials are stored in `0600` files at `~/.config/agentcontrol/credentials/agy_<id>.json` and `claude_<id>.json` (or `%APPDATA%\agentcontrol\credentials\` on Windows). The database and logs record only opaque references (`ref:agy:<id>`, `ref:claude:<id>`).
- **Profile Redirection:** Antigravity and Claude Code run with isolated profile homes (`~/.config/agentcontrol/profiles/<account-id>/`; `CLAUDE_CONFIG_DIR` for Claude). Ambient cloud/API keys are stripped and host D-Bus keyring lookups are disabled (`DBUS_SESSION_BUS_ADDRESS="disabled:"`).
- **Controlled Hand-Off:** When an account hits quota exhaustion, Agent Control captures a safe task snapshot, gracefully terminates the old process, and starts a successor session under an alternate account.

See [docs/ANTIGRAVITY_ACCOUNTS.md](docs/ANTIGRAVITY_ACCOUNTS.md) for full account documentation.

---

## Working Directories & Projects

Sessions can execute in standalone folders or registered projects:

### Tab Directory Completion
In the launch modal (`n`), typing in the **Working Directory** input and pressing **`Tab`** automatically expands paths and cycles through matching directories.

### Project Registry (`ac project`)
```bash
# Register repository with shared directory execution
ac project register --name api-service --repo-path /path/to/repo --workspace-policy shared

# Register repository with isolated Git worktree per session
ac project register --name core-lib --repo-path /path/to/repo --workspace-policy worktree_per_session
```

---

## Execution Modes

Configured per-session or globally in Settings:
- **`Default`:** Standard interactive agent loop with user prompts.
- **`Accept Edits` (`--mode=accept-edits`):** Automatically accepts file edits while prompting before running shell commands.
- **`Plan` (`--mode=plan`):** Read-only codebase exploration and plan generation without file mutations.

---

## Permission & Access Controls

- **`Normal` (Default):** Standard safety boundaries; requests confirmation for tool calls and terminal executions.
- **`Dangerously Skip Permissions` (`--dangerously-skip-permissions`):** Auto-approves tool and command executions. In the TUI, selecting this mode requires explicit confirmation through a red-bordered confirmation dialog.

---

## TUI Controls

> [!TIP]
> **Customizable Keybindings:** All primary hotkeys can be customized directly in the **Settings tab (`6`)** by selecting a keybinding and pressing **`Enter`** to capture a new key combination, or by editing `~/.config/agentcontrol/settings.json`.

### Top-Level Navigation & Session Management

| Key (Default) | Tab View | Action |
|:---|:---|:---|
| **`1`–`6`** | Top Bar | Jump to tab: Dashboard (`1`), Sessions (`2`), Accounts (`3`), Activity (`4`), Agents (`5`), Settings (`6`). |
| **`Tab` / `Shift+Tab`** | Top Bar | Cycle forward / backward through tabs. |
| **`Enter`** | Sessions | Attach to the full-screen virtual terminal of the selected session. |
| **`Alt+S`** / **`Ctrl+\`** | Sessions | Toggle **Split View** to supervise two active sessions side-by-side. |
| **`Alt+W`** | Split View | Switch focus between left and right split panes. |
| **`Ctrl+P`** / **`F1`** | Session Terminal | Open **Command Palette** to search and trigger actions. |
| **`Shift+P`** | Global | Open **Session Presets** picker to launch or apply a preset. |
| **`Esc`** | Attached PTY | Passed directly through to the agent child process. |
| **`Ctrl+]`** / **`Ctrl+Q`** | Attached PTY | Detach from the session terminal back to the dashboard. |
| **`n`** | Dashboard / Sessions | Open **Start Session Modal** (directory completion, account, mode, preset). |
| **`s`** | Sessions | Open **Steer Modal** to inject instructions into running agent. |
| **`p`** | Sessions | **Pause** running agent process (`SIGSTOP`). |
| **`Space`** | Sessions | **Resume / Run** selected session. |
| **`r`** | Global | **Refresh** daemon state and sessions. |
| **`x`** | Sessions | **Stop** agent process gracefully. |
| **`d`** / **`Delete`** | Sessions | **Remove** stopped session from list (with confirmation). |
| **`w`** | Sessions | Open **Switch Account Modal** (controlled hand-off). |
| **`?`** | Global | Toggle Help & Keybindings modal. |
| **`q`** | Global | Exit TUI application (sessions continue running in background). |

### Virtual Terminal Controls (When Attached)

| Key (Default) | Context | Action |
|:---|:---|:---|
| **`Ctrl+F`** | Terminal / Sessions | Toggle full-screen distraction-free terminal (hides header/footer). |
| **`Left` / `Right`** | Terminal Input | Move cursor backward/forward without deleting input text. |
| **`Up` / `Down`** | Terminal Input | Traverse multi-line prompt history drafts as complete units. |
| **`Shift+Up` / `Shift+Down`** | Terminal Buffer | Scroll viewport up/down through scrollback history. |
| **`PageUp` / `PageDown`** | Terminal Buffer | Page viewport up/down through scrollback history. |
| **`/`** | Terminal Buffer | Open incremental scrollback regex search with match counts and `n`/`N` cycling. |
| **`Ctrl+O`** / **`o`** | Terminal / Scrollback | Open interactive URL picker palette to copy (`y`) or open in browser (`Enter`). |
| **`v`** | Terminal Buffer | Toggle keyboard visual selection mode (`y` to yank to clipboard). |
| **Mouse Drag** | Terminal Buffer | Highlight text selection across cells with automatic edge autoscrolling. |
| **`Ctrl+Shift+C`** / **OSC 52** | Terminal Selection | Copy active text selection or received OSC 52 sequence directly to system clipboard. |

For detailed terminal emulator architecture and specifications, see [`crates/ac-tui/README.md`](crates/ac-tui/README.md) and [`docs/TUI.md`](docs/TUI.md).

---

## Security

1. **Local-Only Communication:** Unix socket is created with strict `0600` permissions. The WebSocket binds exclusively to `127.0.0.1` and requires token-based authentication.
2. **Zero Credential Leakage:** Tokens are stored in `0600` files; events and database entries record only opaque references (`ref:<provider>:<id>`). Payloads pass through a redaction filter before storage or publishing.
3. **Never-Auto-Approve Boundary:** High-risk actions (`sudo`, `rm`, `curl`, `git push --force`) cannot be auto-approved by policy rules; they unconditionally escalate to human review (`RequireHuman`).
4. **Clean Process Environment:** Ambient Google and cloud environment variables are stripped before launching agent processes.

For security policies and vulnerability reporting, see [SECURITY.md](SECURITY.md) and [docs/SECURITY.md](docs/SECURITY.md).

---

## Troubleshooting

### Automated Diagnostics (`agentcontroll doctor`)

Before manual debugging, run the built-in diagnostic tool to automatically inspect your environment:

```bash
# Standard diagnostic check
agentcontroll doctor
# or
ac doctor

# Safe deep inspection (orphan profiles and unreferenced credentials)
agentcontroll doctor --deep

# Machine-readable JSON output
agentcontroll doctor --json
```

`doctor` runs 25 automated, non-destructive checks verifying:
1. **Google Antigravity CLI (`agy`) Resolution:** Ensures the real external Google CLI (~200MB) is resolved and verifies no legacy AgentControll `agy` wrapper shadows it in `PATH`.
2. **Account Profile & Credential Isolation:** Verifies unique profile directories (`~/.config/agentcontrol/profiles/<id>/`), permissions (`0700`), valid v2 canonical OAuth token files (`0600`), and zero profile collisions.
3. **Ambient Credential Leaks:** Detects conflicting ambient environment variables (`GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_APPLICATION_CREDENTIALS`) that could override account tokens.
4. **Package & Native Binary Version Sync:** Flags version drift between global npm packages and cached native binaries.
5. **Database & Daemon Health:** Validates SQLite `accounts.db` schema and verifies non-blocking communication with the background daemon.

### Multiple Account Switching Architecture

When AgentControll switches Antigravity accounts, it uses isolated `HOME` profiles:

```text
User selects Account B in AgentControll
             ↓
AgentControll prepares ~/.config/agentcontrol/profiles/<ACCOUNT_B_ID>/
             ↓
Writes Account B's OAuth token to:
  <profile_dir>/.gemini/antigravity-cli/antigravity-oauth-token (chmod 0600)
             ↓
Spawns external agy process with:
  HOME=<profile_dir>
  ANTIGRAVITY_ACCOUNT_ID=<ACCOUNT_B_ID>
             ↓
Google agy reads $HOME/.gemini/antigravity-cli/antigravity-oauth-token
```

### Common Issues & Resolutions

| Issue | Cause | Resolution |
|:---|:---|:---|
| `Daemon: Disconnected` | Background daemon is not running. | Run `agentcontroll` (starts it automatically) or `agentcontrold &`. |
| `Permission denied` on socket | Stale socket owned by different user. | Remove stale socket: `rm -f "${XDG_RUNTIME_DIR:-/tmp}/agentcontrol.sock"`. |
| `No Antigravity credential saved` | Credential file deleted or expired. | Add an account from the AgentControll TUI or run `ac login`. |
| `Account switching not working` | Old wrapper in `PATH` or ambient `GEMINI_API_KEY`. | Run `agentcontroll doctor` to identify the shadowing binary or ambient key. |
| `Windows Named Pipe / ConPTY` | Antivirus or missing terminal capabilities. | Ensure `\\.\pipe\agentcontroll` is accessible or run `ac doctor` in PowerShell / WSL2. |
| `Session hanging` | Legacy PTY back-pressure deadlock. | Fixed via burst buffers, non-blocking `try_send`, and 512-item queues. |

See [docs/INSTALL.md#troubleshooting](docs/INSTALL.md#troubleshooting) and [docs/ANTIGRAVITY_ACCOUNTS.md](docs/ANTIGRAVITY_ACCOUNTS.md) for more details.

---

## Development

The workspace is organized into three Rust crates:
- [crates/ac-core](crates/ac-core): Core supervisor daemon and `agentcontrold` binary (event store, session manager, state machine, accounts, projects, policy engine, adapters, WebSocket/IPC servers).
- [crates/ac-cli](crates/ac-cli): Command-line interfaces and launchers (`agentcontroll`, `ac`, `agentcontrold`).
- [crates/ac-tui](crates/ac-tui): Terminal UI library and `ac-tui` binary (Ratatui views, ANSI virtual screen buffer, event loop).

### Building

```bash
# Check workspace with 0 compiler warnings
cargo check --workspace --all-targets

# Run release build
cargo build --release --workspace
```

For contribution guidelines, see [CONTRIBUTING.md](CONTRIBUTING.md).

---

## Testing

AgentControll maintains an extensive test suite covering unit logic, integration flows, and end-to-end launcher scenarios:

```bash
# Run all workspace unit and integration tests
cargo test --workspace

# Run Antigravity hardening tests (fake binary E2E)
cargo test -p ac-cli --test agy_hardening_tests

# Run TUI virtual terminal buffer tests
cargo test -p ac-tui terminal_buffer
```

For test principles and categories, see [docs/TESTING.md](docs/TESTING.md).

---

## Roadmap

- [x] **v1.0.0 Core Platform:** Complete supervisor daemon, SQLite event store, PTY terminal emulation, and multi-account hand-off.
- [x] **v1.1.0 Production Readiness, Presets, Sandboxing & Windows:** Guided `ac init`, reusable session presets (`ac preset`), Claude Code multi-account profile isolation, Linux Landlock & `bubblewrap` kernel sandboxing, desktop notifications & signed webhooks (`ac notify`), Localhost Web Companion (`ac web`), and native Windows support (`x86_64-pc-windows-msvc`, Named Pipes, `install.ps1`, `.msi`).
- [ ] **Future Releases:** OpenTelemetry / Prometheus metrics export, dynamic subprocess adapter plugins, and remote multi-node mTLS cluster execution.

See [docs/ROADMAP.md](docs/ROADMAP.md) for the complete roadmap.

---

## Contributing

Contributions are welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) for information on our zero-warning policy, test requirements, and pull request workflow.

---

## License

AgentControll is open source software licensed under the [MIT License](LICENSE).
