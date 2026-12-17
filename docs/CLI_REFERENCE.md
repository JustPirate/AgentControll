# AgentControll CLI Reference Manual

This document provides a comprehensive reference for all command-line functions, binaries, subcommands, arguments, and workflow recipes in **AgentControll** (`v1.1.0`).

---

## Table of Contents

1. [Binary Architecture Overview](#1-binary-architecture-overview)
2. [Global Flags & Environment Variables](#2-global-flags--environment-variables)
3. [Onboarding & Web Companion (`ac init`, `ac web`)](#3-onboarding--web-companion-ac-init-ac-web)
4. [Session Management (`ac session`)](#4-session-management-ac-session)
5. [Conversation Inspection & Copy (`ac conversation`)](#5-conversation-inspection--copy-ac-conversation)
6. [Account Management (`ac account` & `ac login`)](#6-account-management-ac-account--ac-login)
7. [Project & Workspace Management (`ac project`)](#7-project--workspace-management-ac-project)
8. [Human Interaction & Approvals (`ac interaction`)](#8-human-interaction--approvals-ac-interaction)
9. [Policy Engine (`ac policy`)](#9-policy-engine-ac-policy)
10. [Session Presets (`ac preset`)](#10-session-presets-ac-preset)
11. [Notifications & Webhooks (`ac notify`)](#11-notifications--webhooks-ac-notify)
12. [Audit Log Inspection (`ac audit`)](#12-audit-log-inspection-ac-audit)
13. [Event Log, Streaming & Integrity (`ac events`)](#13-event-log-streaming--integrity-ac-events)
14. [Daemon Status, Diagnostics & Daemon CLI (`ac status`, `ac doctor`, `agentcontrold`)](#14-daemon-status-diagnostics--daemon-cli)
15. [Interactive Terminal Dashboards (`agentcontroll` & `ac-tui`)](#15-interactive-terminal-dashboards-agentcontroll--ac-tui)
16. [JSON Scripting & Automation Examples](#16-json-scripting--automation-examples)
17. [End-to-End Practical Recipes](#17-end-to-end-practical-recipes)

---

## 1. Binary Architecture Overview

AgentControll provides a suite of complementary binaries:

| Binary | Role | Typical Use Case |
|---|---|---|
| `ac` | **Core Control Plane CLI** | Automation, scripting, fine-grained lifecycle, account configuration, presets, policy, audit, and diagnostics. |
| `agentcontroll` | **Unified Interactive Launcher** | One-command interactive interface launching the supervisor dashboard (aliased as `agent-control`; also provides `init` and `doctor`). |
| `ac-tui` | **Ratatui Terminal Dashboard** | Standalone TUI dashboard binary connecting to an existing daemon IPC endpoint. |
| `agentcontrold` | **Supervisor Daemon** | Long-running background daemon managing sessions, accounts, policies, SQLite event store, IPC, WebSocket, and Web Companion servers. |

---

## 2. Global Flags & Environment Variables

These global flags apply to `ac` and all its subcommands (before or after the subcommand):

```bash
ac [OPTIONS] <COMMAND>
```

### Global Options
* `--socket <PATH>`  
  Path to the daemon IPC endpoint (Unix domain socket on Unix, Named Pipe on Windows).  
  *Default:* `$XDG_RUNTIME_DIR/agentcontrol.sock` (fallback `/tmp/agentcontrol.sock`) on Unix; `\\.\pipe\agentcontroll` on Windows.
* `--json`  
  Output raw machine-readable JSON `ApiResponse` envelopes instead of formatted tables. Ideal for `jq` scripts, CI/CD, and pipelines.
* `-p, --plain`  
  Output plain tab-delimited text without headers or dividers (automatically enabled when stdout is not a TTY).
* `-h, --help`  
  Print help information for any command or subcommand.
* `-V, --version`  
  Print version information.

### Environment Variables
* `AC_SOCKET`: Overrides the default daemon IPC endpoint path.
* `AC_CONFIG`: Overrides the path to `config.toml`.
* `AC_LOG`: Controls daemon tracing verbosity (`error`, `warn`, `info`, `debug`, `trace`).
* `AC_WS_TOKEN`: Admin-scoped token loaded into the WebSocket & Web Companion `TokenRegistry`.
* `AC_AUTH_HOST` / `AGENTCONTROL_AUTH_HOST`: Hostname or IP used in cross-device Antigravity OAuth login URLs/QR codes.

---

## 3. Onboarding & Web Companion (`ac init`, `ac web`)

### 3.1. `ac init` (and `agentcontroll init`)
Guided onboarding wizard that detects installed agent CLIs (`agy`, `claude`) and Linux sandboxing capabilities (`bwrap`, Landlock), initializes `config.toml`, `settings.json`, and starter `presets.json` before starting the daemon, and optionally registers a project and account.

```bash
ac init [OPTIONS]
```

* **Options:**
  * `--non-interactive`: Run without interactive stdin prompts using flags and detected defaults.
  * `-y, --yes`: Automatically confirm prompts and overwrite existing config/settings/presets files.
  * `--skip-auth`: Skip account onboarding during initialization.
  * `--workspace <PATH>`: Workspace or git repository path to register as a Project.
  * `--agent <TYPE>`: Default agent type (`agy`, `claude`, `pty`, `shell`).
  * `--sandbox <MODE>`: Kernel sandbox mode (`auto`, `bubblewrap`, `landlock`, `off`).
  * `--desktop-notifications <BOOL>`: Enable or disable OS desktop notifications (`true` or `false`).

### 3.2. `ac web`
Print (or open in your browser) the localhost Web Companion dashboard URL (requires `web_enabled = true` in `config.toml`, default `http://127.0.0.1:4243`). Auto-starts the daemon if needed.

```bash
ac web [--open]
```

* **Options:**
  * `--open`: Open the Web Companion URL in the system default browser.

---

## 4. Session Management (`ac session`)

The `ac session` command family manages the full lifecycle of coding agent sessions across all states: `Idle`, `Starting`, `Working`, `Paused`, `WaitingForHuman`, `RateLimited`, `Stopping`, `Stopped`, `Failed`, `Crashed`, and `HandedOff`.

```bash
ac session <COMMAND>
```

### 4.1. `ac session run`
Create and immediately start an agent session in a single operation.

```bash
ac session run [OPTIONS]
```

* **Options:**
  * `-t, --task <TASK>`: Natural language instruction or prompt for the agent (required unless `--preset` supplies a default task or instructions).
  * `-a, --agent-type <AGENT_TYPE>`: Agent adapter to use (`agy`, `claude`, `pty`, `shell`, `bash`, `zsh`). *Default: `agy` (or preset's `agent_type`).*
  * `--preset <PRESET>`: Preset name or ID to apply.
  * `--project-id <PROJECT_ID>`: Optional project ID to bind workspace and policies.
  * `--account-id <ACCOUNT>`: Explicit account ID.
  * `--from-account <ACCT>`: Source account ID or label when resuming/copying a conversation from another profile.
  * `--working-dir <DIR>`: Working directory (`~` and `~/` prefixes are expanded; relative paths are rejected by validation).
  * `-c, --conversation <CID>`: Optional conversation ID to resume.
* **Examples:**
  ```bash
  # Launch an Antigravity agent using a registered account ID
  ac session run --agent-type agy --account-id 01M35ZSYYCT1W74CP2ZHWTWAGF --working-dir ~/repo --task "Refactor auth middleware"

  # Launch from a saved preset
  ac session run --preset claude-safe --task "Add unit tests for parser"

  # Launch a generic PTY runner
  ac session run --agent-type pty --task "cargo test --workspace"
  ```

### 4.2. `ac session create`
Create a session in `Idle` state without immediately starting it.

```bash
ac session create [OPTIONS]
```

* **Options:** Same options as `ac session run`.
* **Example:**
  ```bash
  ac session create --agent-type agy --task "Run database migration benchmark"
  ```

### 4.3. `ac session start`
Transition a session from `Idle` → `Starting` → `Working`.

```bash
ac session start <SESSION_ID>
```

### 4.4. `ac session pause`
Temporarily freeze execution of a running (`Working` / `WaitingForHuman`) agent process (`SIGSTOP` on Unix).

```bash
ac session pause <SESSION_ID>
```

### 4.5. `ac session resume`
Resume execution of a `Paused` agent session (or restart a `Stopped` / `Crashed` session with its preserved launch context).

```bash
ac session resume <SESSION_ID>
```

### 4.6. `ac session stop`
Terminate an active session and transition it to `Stopped`.

```bash
ac session stop [OPTIONS] <SESSION_ID>
```

* **Options:**
  * `-r, --reason <REASON>`: Optional explanatory reason for stopping the session.

### 4.7. `ac session list`
Display all recorded sessions, their states, agent types, and task summaries.

```bash
ac session list
```

* **JSON Format:**
  ```bash
  ac --json session list | jq '.result.sessions[] | {id: .id, state: .state, account: .account_id}'
  ```

### 4.8. `ac session get`
Retrieve full metadata for a specific session including timestamps, attached accounts, workspaces, launch options, and restart counts.

```bash
ac session get <SESSION_ID>
```

### 4.9. `ac session steer`
Inject a human steer instruction into a running agent session without stopping or restarting it.

```bash
ac session steer <SESSION_ID> --message <MESSAGE>
```

* **Options:**
  * `-m, --message <MESSAGE>` *(Required)*: Instruction to send directly to the agent.

### 4.10. `ac session select-account`
Explicitly bind an account to an `Idle` session prior to starting.

```bash
ac session select-account <SESSION_ID> <ACCOUNT_ID>
```

### 4.11. `ac session switch-account`
Switch the account used by a session (`Idle` rebind or running controlled hand-off).

```bash
ac session switch-account <SESSION_ID> <ACCOUNT_ID>
```

### 4.12. `ac session snapshot`
Capture an immutable, secret-free context snapshot of a session.

```bash
ac session snapshot <SESSION_ID>
```

### 4.13. `ac session handoff`
Execute a controlled hand-off to another provider account, persisting workspace state and spawning a successor session.

```bash
ac session handoff [OPTIONS] <SESSION_ID>
```

* **Options:**
  * `-a, --account-id <ACCOUNT_ID>`: Target account ID. If omitted, the daemon automatically selects the least-loaded available account.

### 4.14. `ac session discover`
Discover existing Antigravity conversations across host (`~/.gemini/`) and isolated account profiles.

```bash
ac session discover
```

### 4.15. `ac session remove` (alias `delete`)
Permanently remove a terminal session record from the daemon.

```bash
ac session remove <SESSION_ID>
```

---

## 5. Conversation Inspection & Copy (`ac conversation`)

Discover, inspect, and copy Antigravity conversations between host storage and isolated account profiles.

```bash
ac conversation <COMMAND>
```

### 5.1. `ac conversation list`
List discovered conversations across host storage and isolated account profiles.

```bash
ac conversation list [--account <ACCOUNT_ID_OR_LABEL>]
```

* **Options:**
  * `--account <ACCT>`: Filter conversations belonging to a specific account ID or label.

### 5.2. `ac conversation show` (aliases `history`, `view`)
Inspect conversation metadata and step history.

```bash
ac conversation show <CONVERSATION_ID> [--account <ACCT>] [--limit <N>]
```

* **Options:**
  * `--account <ACCT>`: Optional account ID or label holding the conversation.
  * `--limit <N>`: Maximum number of history steps/entries to display.

### 5.3. `ac conversation copy` (aliases `share`, `import`)
Copy/import a conversation into an isolated target account profile.

```bash
ac conversation copy <CONVERSATION_ID> [--from <SRC_ACCT>] --to <DST_ACCT> [--overwrite]
```

* **Options:**
  * `--from <SRC>`: Optional source account ID or label (defaults to host or auto-detected source).
  * `--to <DST>` *(Required)*: Target account ID or label.
  * `--overwrite`: Overwrite an existing conversation in the target profile if present.

---

## 6. Account Management (`ac account` & `ac login`)

Agent Control tracks provider accounts (`agy`, `claude`, `pty`), concurrency capacities, cooldown periods, and rate limits.

```bash
ac account <COMMAND>
```

### 6.1. `ac account list`
List all configured accounts, states, providers, concurrency caps, and labels.

```bash
ac account list
```

### 6.2. `ac login` (and `ac account login` / `ac account add` / `ac account add-claude`)
Authenticate and add an Antigravity (`agy`) or Claude Code (`claude`) account.

```bash
ac login [OPTIONS]
```

* **Options:**
  * `--provider <PROVIDER>`: Provider to authenticate with: `agy` (default) or `claude`.
  * `-n, --name <NAME>`: Friendly label for the account (e.g. `"Personal Google"`, `"Work Claude"`).
  * `--cli`: *(Antigravity)* Don't open a browser; print the login URL and paste the redirect URL back.
  * `--api-key-env <VAR>`: *(Claude)* Read Anthropic API key from this environment variable (conflicts with `--api-key-stdin`).
  * `--api-key-stdin`: *(Claude)* Read Anthropic API key from standard input.
* **Subcommand shortcuts:**
  * `ac account add [-n <NAME>] [--cli]` (Antigravity)
  * `ac account add-claude [-n <NAME>] [--api-key-env <VAR> | --api-key-stdin]` (Claude Code)
  * `ac account login` (alias for `ac login`)

### 6.3. `ac account register`
Register a provider account with explicit parameters and credential reference.

```bash
ac account register [OPTIONS] --label <LABEL> --provider <PROVIDER>
```

* **Options:**
  * `-l, --label <LABEL>` *(Required)*: Friendly name.
  * `-p, --provider <PROVIDER>` *(Required)*: Provider identifier (`agy`, `claude`, `pty`, `mock`).
  * `--agent-types <TYPES>`: Comma-separated supported agent types (*default: `agy`*).
  * `--credential-ref <REF>`: Credential store reference, e.g. `ref:none` or `env:MY_VAR` (*default: `ref:none`*).
  * `--concurrency-cap <N>`: Maximum concurrent sessions (*default: `2`*).
  * `--tags <TAGS>`: Comma-separated tags for grouping/filtering.

### 6.4. `ac account availability`
Query live availability and concurrency load for an agent type and optional tags.

```bash
ac account availability [-a, --agent-type <AGENT_TYPE>] [--tags <TAGS>]
```

### 6.5. `ac account get`, `ac account disable`, and `ac account enable`
Inspect, disable, or re-enable an account by exact ID or unambiguous label.

```bash
ac account get <ACCOUNT_ID_OR_LABEL>
ac account disable <ACCOUNT_ID_OR_LABEL>
ac account enable <ACCOUNT_ID_OR_LABEL>
```

### 6.6. `ac account remove`
Remove an account (refused while any non-terminal session uses it). Removes saved credentials and isolated profile data (`~/.config/agentcontrol/profiles/<account-id>/`).

```bash
ac account remove <ACCOUNT_ID_OR_EXACT_NAME> [--yes]
```

* Asks for confirmation unless `--yes` (`-y`) is given (required when stdin is not a TTY).

---

## 7. Project & Workspace Management (`ac project`)

Projects define code repositories, workspace isolation policies, and account routing rules.

```bash
ac project <COMMAND>
```

### 7.1. `ac project register`
Register a project repository with Agent Control.

```bash
ac project register [OPTIONS] --name <NAME> --repo-path <PATH>
```

* **Options:**
  * `-n, --name <NAME>` *(Required)*: Friendly project name.
  * `-r, --repo-path <PATH>` *(Required)*: Path to the project repository root.
  * `--default-agent-type <TYPE>`: Default agent type for sessions in this project.
  * `--default-account-tags <TAGS>`: Comma-separated default account tags.
  * `--workspace-policy <POLICY>`: Workspace policy: `shared` (default) or `worktree_per_session`.

### 7.2. `ac project list`
List all registered projects and repository paths.

```bash
ac project list
```

### 7.3. `ac project get`
Retrieve full metadata for a registered project.

```bash
ac project get <PROJECT_ID>
```

### 7.4. `ac project workspaces`
List all workspaces allocated for a specific project.

```bash
ac project workspaces <PROJECT_ID>
```

### 7.5. `ac project remove`
Deregister a project (allowed only if no active sessions are bound to it).

```bash
ac project remove <PROJECT_ID>
```

---

## 8. Human Interaction & Approvals (`ac interaction`)

Inspect and resolve intercepted tool approval requests and agent questions.

```bash
ac interaction <COMMAND>
```

### 8.1. `ac interaction list-pending`
List all interactions currently waiting for human input.

```bash
ac interaction list-pending [-s, --session-id <SESSION_ID>]
```

### 8.2. `ac interaction list`
List interactions with optional session and state filters (`pending`, `auto_resolved`, `human_resolved`, `dismissed`, `expired`).

```bash
ac interaction list [-s, --session-id <SESSION_ID>] [--state <STATE>]
```

### 8.3. `ac interaction get`
Get details of a specific interaction.

```bash
ac interaction get <INTERACTION_ID>
```

### 8.4. `ac interaction approve`
Approve an intercepted tool call or permission request directly.

```bash
ac interaction approve <INTERACTION_ID> [-n, --note <TEXT>]
```

### 8.5. `ac interaction deny`
Deny an intercepted tool execution.

```bash
ac interaction deny <INTERACTION_ID> [-r, --reason <TEXT>]
```

### 8.6. `ac interaction reply`
Reply to an agent question or approval request with explicit decision and actor.

```bash
ac interaction reply <INTERACTION_ID> [-d, --decision <allow|deny|require_human>] [-r, --response <TEXT>] [--actor <NAME>]
```

### 8.7. `ac interaction dismiss`
Dismiss an interaction without recording a decision.

```bash
ac interaction dismiss <INTERACTION_ID> [--actor <NAME>]
```

---

## 9. Policy Engine (`ac policy`)

Configure automated rules that allow, deny, or escalate agent tool invocations.

```bash
ac policy <COMMAND>
```

### 9.1. `ac policy list`
List all installed policy rules in priority order.

```bash
ac policy list [-s, --scope <global|project:<id>>]
```

### 9.2. `ac policy get`
Get details of a specific policy rule.

```bash
ac policy get <POLICY_ID>
```

### 9.3. `ac policy upsert`
Create or update an automated policy rule.

```bash
ac policy upsert [OPTIONS] --name <NAME> --decision <DECISION>
```

* **Options:**
  * `--policy-id <ID>`: Existing policy ID to update (omit to create new).
  * `-n, --name <NAME>` *(Required)*: Rule name.
  * `-s, --scope <SCOPE>`: `"global"` (default) or `"project:<id>"`.
  * `-p, --priority <N>`: Evaluation priority (higher numbers evaluate first; default `0`).
  * `-d, --decision <DECISION>` *(Required)*: `allow`, `deny`, or `require_human`.
  * `-c, --conditions <JSON>`: JSON array of `PolicyCondition` objects (default `"[]"`). Malformed JSON fails with an error.
  * `--disabled`: Create or update the policy in disabled state.
* **Example:**
  ```bash
  ac policy upsert \
    --name "Allow Git Status" \
    --decision allow \
    --priority 100 \
    --conditions '[{"tool_name_equals":"read_file"}]'
  ```

### 9.4. `ac policy remove`
Remove a policy rule.

```bash
ac policy remove <POLICY_ID>
```

### 9.5. `ac policy test`
Dry-run policy evaluation without applying it.

```bash
ac policy test [-t, --tool-name <TOOL>] [-a, --agent-type <AGENT>] [-p, --project-id <PROJECT_ID>]
```

---

## 10. Session Presets (`ac preset`)

Manage and launch reusable session templates.

```bash
ac preset <COMMAND>
```

### 10.1. `ac preset list`
List all saved session presets.

```bash
ac preset list
```

### 10.2. `ac preset show`
Show details of a preset by name or ID.

```bash
ac preset show <NAME_OR_ID>
```

### 10.3. `ac preset create`
Create a new reusable session preset.

```bash
ac preset create <NAME> [OPTIONS]
```

* **Options:**
  * `-d, --description <TEXT>`: Optional description.
  * `-a, --agent-type <TYPE>`: Agent type (`agy`, `claude`, `pty`; default `agy`).
  * `--account <ACCOUNT>`: Default account label or ID.
  * `--account-tags <TAGS>`: Comma-separated account tags.
  * `--project <PROJECT>`: Default project name or ID.
  * `--working-dir <DIR>`: Default working directory.
  * `--model <MODEL>`: Default model ID.
  * `--execution-mode <MODE>`: `default`, `accept-edits`, or `plan` (default `default`).
  * `--permission-mode <MODE>`: `normal` or `dangerously-skip-permissions` (default `normal`).
  * `--sandbox`: Enable host filesystem sandbox for sessions launched from this preset.
  * `--sandbox-backend <BACKEND>`: `auto`, `bubblewrap`, `landlock`, or `off` (default `auto`).
  * `--system-instructions <TEXT>`: System instructions prepended to the session task.
  * `--default-task <TEXT>`: Default task description used when `--task` is omitted.

### 10.4. `ac preset run`
Create and immediately start a session from a preset.

```bash
ac preset run <NAME_OR_ID> [-t, --task <TASK>] [--working-dir <DIR>] [--account <ACCT>] [--project-id <PID>]
```

### 10.5. `ac preset remove` (alias `delete`)
Remove a preset by name or ID.

```bash
ac preset remove <NAME_OR_ID>
```

---

## 11. Notifications & Webhooks (`ac notify`)

Test desktop notification delivery and configured webhook endpoints.

```bash
ac notify test [--title <TITLE>] [--body <BODY>]
```

---

## 12. Audit Log Inspection (`ac audit`)

Inspect immutable audit log entries recorded by the policy engine and human resolutions.

```bash
ac audit list [-s, --session-id <SESSION_ID>] [-l, --limit <N>]
```

---

## 13. Event Log, Streaming & Integrity (`ac events`)

Query, stream, verify, and replay the SQLite event store.

```bash
ac events <COMMAND>
```

### 13.1. `ac events query`
Query historical events from the daemon event log.

```bash
ac events query [--session-id <SESSION_ID>] [--limit <N>]
```

### 13.2. `ac events subscribe`
Stream live events from the daemon in real time.

```bash
ac events subscribe
```

### 13.3. `ac events verify`
Verify sequence number continuity and integrity of the SQLite event store.

```bash
ac events verify [--db <PATH>]
```

### 13.4. `ac events replay`
Replay the entire recorded event log against the state machine to verify deterministic recovery.

```bash
ac events replay [--db <PATH>]
```

---

## 14. Daemon Status, Diagnostics & Daemon CLI

### 14.1. `ac status`
Check daemon status, version, PID, and detected kernel sandbox capabilities.

```bash
ac status
```

* **Sample `--json` Output:**
  ```json
  {
    "v": 1,
    "id": "cli-1",
    "ok": true,
    "result": {
      "version": "1.1.0",
      "status": "running",
      "pid": 12345,
      "sandbox_capabilities": {
        "landlock_abi": 4,
        "bwrap_path": "/usr/bin/bwrap",
        "bwrap_works": true,
        "platform": "linux"
      }
    }
  }
  ```

### 14.2. `agentcontroll doctor` / `ac doctor`
Run automated, non-destructive diagnostics across installation, configuration, SQLite stores, Antigravity/Claude accounts, isolated profiles, desktop keyring isolation, and external `agy` resolution.

```bash
agentcontroll doctor [--deep] [--json]
# or
ac doctor [--deep] [--json]
```

* Exit code `0` for Healthy/Warnings, `1` for Failures. OAuth tokens and API keys are never printed.

### 14.3. `agentcontrold`
Start or inspect the background supervisor daemon directly.

```bash
agentcontrold [OPTIONS]
```

* **Options:**
  * `--config <PATH>`: Path to `config.toml` (overrides `$AC_CONFIG` and default config path).
  * `--socket <PATH>`: Override IPC socket / Named Pipe path.
  * `-h, --help`: Print help information.
  * `-V, --version`: Print version information (`1.1.0`).

---

## 15. Interactive Terminal Dashboards (`agentcontroll` & `ac-tui`)

Launch the Ratatui TUI dashboard (auto-starts `agentcontrold` if needed):

```bash
agentcontroll
# or
agent-control
# or
ac tui        # (alias: ac dashboard)
```

For full keyboard navigation, virtual terminal controls, and keybinding remapping, see [`docs/TUI.md`](TUI.md).

---

## 16. JSON Scripting & Automation Examples

With `--json`, `ac` outputs the Control API v1 `ApiResponse` envelope (`{ "v": 1, "id": "...", "ok": true, "result": { ... } }`).

### Get all currently working session IDs:
```bash
ac --json session list | jq -r '.result.sessions[] | select(.state == "Working") | .id'
```

### Stop all sessions running under a specific account:
```bash
for sid in $(ac --json session list | jq -r '.result.sessions[] | select(.account_id == "01M35ZSYYCT1W74CP2ZHWTWAGF") | .id'); do
    ac session stop "$sid" --reason "Batch cleanup"
done
```

### Automated health check script:
```bash
if ac --json status | jq -e '.ok and .result.status == "running"' >/dev/null; then
    echo "AgentControll daemon is healthy"
else
    echo "Daemon is offline; starting agentcontrold..."
    agentcontrold &
fi
```

---

## 17. End-to-End Practical Recipes

### Recipe 1: Initialize, Authenticate & Start Coding
```bash
# 1. Optional guided setup
ac init --workspace ~/repos/my-app

# 2. Authenticate an Antigravity or Claude account
ac login --provider agy --name work-google
ac login --provider claude --name work-claude

# 3. Verify accounts
ac account list

# 4. Launch an autonomous task
ac session run --agent-type agy --working-dir ~/repos/my-app --task "Find and fix failing unit tests in crates/ac-core"

# 5. View live sessions
ac session list
```

### Recipe 2: Steer an Agent and Approve Tool Calls
```bash
# 1. Check pending interactions
ac interaction list-pending

# 2. Approve tool execution with note
ac interaction approve <INTERACTION_ID> --note "Approved to run cargo test"

# 3. Inject mid-flight steer guidance
ac session steer <SESSION_ID> --message "Ensure backwards compatibility with v1 API schemas"
```

### Recipe 3: Resume or Copy a Conversation Across Accounts
```bash
# 1. List discovered conversations
ac conversation list

# 2. Inspect conversation history
ac conversation show <CONVERSATION_ID> --limit 10

# 3. Copy conversation into another account profile and launch
ac conversation copy <CONVERSATION_ID> --to "Backup Google"
ac session run --agent-type agy --account-id <BACKUP_ACCOUNT_ID> --conversation <CONVERSATION_ID> --task "Continue debugging"
```

---

*(AgentControll version 1.1.0. Licensed under MIT.)*
