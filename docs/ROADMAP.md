# Agent Control — Roadmap

This roadmap documents shipped `v1.1.0` capabilities and future architectural initiatives planned beyond `v1.1.0`.

---

## Shipped in v1.1.0

### 1. Reusable Session Templates & Presets (`ac preset`, TUI `Shift+P`)
- Pre-configured profiles defining target agent (`agy`, `claude`, `pty`), account/tags, project, working directory, model, execution/permission modes, kernel sandbox policy, and default instructions.
- Launch standardized sessions with a single command (`ac preset run <name>`) or hotkey (`Shift+P`).

### 2. Claude Code Multi-Account Isolation (`ADR-014`)
- Isolated per-account profile directories (`~/.config/agentcontrol/profiles/<account-id>/` on Unix, `%APPDATA%\agentcontrol\profiles\<account-id>\` on Windows) using `CLAUDE_CONFIG_DIR` and `HOME` redirection.
- Manages multiple Anthropic API keys and OAuth profiles concurrently without environment bleed.

### 3. Kernel-Enforced Filesystem & Network Sandboxing (`[sandbox]`)
- Enforces strict filesystem and network boundaries on Linux via `bubblewrap` (`bwrap`) and Linux Landlock LSM (`--internal-landlock-exec` / `pre_exec`), complementing policy engine rules.

### 4. Desktop Notifications & Signed Webhook Triggers (`[notifications]`, `ac notify`)
- Configurable OS-native notifications (`notify-send`, `osascript`, Windows Toast) and HMAC-SHA256 signed webhooks (`generic_json`, `slack`, `discord`) for `human_intervention_required`, `session_crashed`, and `quota_exhausted`.

### 5. Localhost Web Companion (`ac web`)
- Embedded localhost HTTP/WebSocket dashboard (`http://127.0.0.1:4243`) for monitoring daemon health, session overviews, git diff inspection (`/api/diff`), and token-protected RPC (`/api/rpc`, `/ws`).

### 6. Native Windows Support (`x86_64-pc-windows-msvc`)
- Cross-platform `platform/` abstraction using Windows Named Pipes (`\\.\pipe\agentcontroll`), Windows ConPTY (`portable-pty`), `install.ps1`, WiX `.msi` installer, and `.zip` release archives.

---

## Future Initiatives (Post-v1.1.0)

### 7. Native Metrics & OpenTelemetry Export
- Expose Prometheus `/metrics` endpoint or OTLP stream over the local daemon.
- Track session durations, crash frequencies, interaction approval rates, and account quota exhaustion.

### 8. Dynamic Adapter Plugins
- Allow third-party agent adapters to be registered as external executables communicating over stdin/stdout JSON-RPC, without requiring recompilation of `agentcontrold`.

### 9. Remote Agent Execution & Multi-Node Clusters
- Manage agent sessions running across cloud VMs, build servers, or local dev containers from a single local TUI.
- Encrypted mTLS tunnel between the local CLI/TUI and remote `agentcontrold` instances.

---

## Capabilities Matrix

| Initiative | Status | Milestone | Tracking Reference |
|:---|:---|:---|:---|
| Reusable Session Presets | **Shipped** | v1.1.0 | F10 |
| Claude Multi-Account Isolation | **Shipped** | v1.1.0 | ADR-014 |
| Linux Landlock / `bubblewrap` Sandboxing | **Shipped** | v1.1.0 | F4 |
| Desktop Notifications & Webhook Dispatcher | **Shipped** | v1.1.0 | F8 |
| Localhost Web Companion Dashboard | **Shipped** | v1.1.0 | F3 |
| Native Windows Support | **Shipped** | v1.1.0 | — |
| OpenTelemetry Metrics Exporter | Planned | Future | F12 |
| Subprocess Adapter Plugins | Planned | Future | F5 / ADR-008 |
| Remote Cluster Execution | Planned | Future | F1 |
