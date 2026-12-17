# Configuration Guide

Agent Control operates with zero required configuration out of the box, using sensible defaults following the XDG Base Directory specification on Unix and standard AppData locations on Windows. For custom deployments, behavior can be customized using a TOML configuration file and environment variables.

---

## Configuration File & Data Locations

The background daemon (`agentcontrold`) searches for its configuration file in the following order:

1. **`--config <PATH>`** CLI flag on `agentcontrold`.
2. **`$AC_CONFIG`** environment variable (if set).
3. **Platform default config path:**
   - **Unix:** `$XDG_CONFIG_HOME/agentcontrol/config.toml` (typically `~/.config/agentcontrol/config.toml`).
   - **Windows:** `%APPDATA%\agentcontrol\config.toml`.
4. If no file exists, internal defaults are used automatically. (If `config.toml` exists but contains invalid TOML, startup fails with a parse error.)

Default data, cache, and IPC paths:
- **Data directory (`events.db`, `accounts.db`, `projects.db`, `policies.db`, `interactions.db`):**
  - Unix: `$XDG_DATA_HOME/agentcontrol/` (typically `~/.local/share/agentcontrol/`)
  - Windows: `%LOCALAPPDATA%\agentcontrol\`
- **IPC endpoint (`socket_path`):**
  - Unix: `$XDG_RUNTIME_DIR/agentcontrol.sock` (fallback `/tmp/agentcontrol.sock`)
  - Windows: `\\.\pipe\agentcontroll`

### Example `config.toml`

```toml
# Path to SQLite event store
db_path = "~/.local/share/agentcontrol/events.db"

# Path to IPC endpoint (Unix domain socket on Unix, Named Pipe on Windows)
socket_path = "/run/user/1000/agentcontrol.sock"

# Maximum restart attempts before marking a crashed session as Failed
max_restarts = 3

# Base exponential backoff delay (in milliseconds) for session restarts
restart_backoff_base_ms = 1000

# Daemon logging level: "error", "warn", "info", "debug", "trace"
log_level = "info"

# WebSocket server toggle (loopback only)
ws_enabled = true
ws_bind_addr = "127.0.0.1:4242"

# Optional path to token file for WebSocket / Web Companion authentication (<token>:<scope>)
# ws_auth_token_path = "~/.config/agentcontrol/ws_tokens.txt"

# Localhost Web Companion HTTP/WS server
web_enabled = true
web_bind_addr = "127.0.0.1:4243"

[sandbox]
enabled = false
backend = "auto"          # "auto", "bubblewrap", "landlock", or "off"
strict = false            # If true, fail launch when kernel sandbox is unavailable
allow_network = true
extra_ro_paths = []
extra_rw_paths = []

[notifications]
desktop_enabled = true
events = ["human_intervention_required", "session_crashed", "quota_exhausted"]
cooldown_secs = 10

[[notifications.webhooks]]
name = "ops-slack"
url = "https://hooks.slack.com/services/..."
format = "slack"          # "generic_json", "slack", or "discord"
events = ["human_intervention_required", "session_crashed"]
secret = "optional-hmac-sha256-secret"
timeout_ms = 5000
enabled = true
```

---

## Settings Reference

### Core & Network Settings

| Key | Type | Default | Description |
|:---|:---|:---|:---|
| `db_path` | String (Path) | `~/.local/share/agentcontrol/events.db` (Windows: `%LOCALAPPDATA%\agentcontrol\events.db`) | SQLite event store database file path. |
| `socket_path` | String (Path) | `$XDG_RUNTIME_DIR/agentcontrol.sock` (Windows: `\\.\pipe\agentcontroll`) | IPC endpoint used between CLI/TUI and daemon. |
| `max_restarts` | Integer | `3` | Number of restart attempts before a crashing agent enters `Failed` state. |
| `restart_backoff_base_ms` | Integer | `1000` | Starting delay in ms for exponential backoff on crashes. |
| `log_level` | String | `"info"` | Tracing level filter (`error`, `warn`, `info`, `debug`, `trace`). |
| `ws_enabled` | Boolean | `true` | Enables loopback WebSocket server for Control API v1 streaming. |
| `ws_bind_addr` | String | `"127.0.0.1:4242"` | IP and port for the WebSocket server (loopback). |
| `ws_auth_token_path` | String (Path) | `None` | Path to optional file containing `<token>:<scope>` pairs (`read`, `write`, `admin`). |
| `web_enabled` | Boolean | `true` | Enables the localhost Web Companion HTTP/WS dashboard. |
| `web_bind_addr` | String | `"127.0.0.1:4243"` | IP and port for the Web Companion server. |

### `[sandbox]` Settings

| Key | Type | Default | Description |
|:---|:---|:---|:---|
| `enabled` | Boolean | `false` | Enables kernel-enforced filesystem/network sandboxing for spawned agents (Linux). |
| `backend` | String | `"auto"` | Backend selector: `"auto"`, `"bubblewrap"`, `"landlock"`, or `"off"`. |
| `strict` | Boolean | `false` | Reject session launch if no supported kernel sandbox backend is available. |
| `allow_network` | Boolean | `true` | Allow outbound network inside sandboxed processes (`false` uses `--unshare-net` / Landlock net). |
| `extra_ro_paths` | Array of Paths | `[]` | Additional host paths mounted read-only into sandboxed sessions. |
| `extra_rw_paths` | Array of Paths | `[]` | Additional host paths mounted read-write into sandboxed sessions. |

### `[notifications]` and `[[notifications.webhooks]]` Settings

| Key | Type | Default | Description |
|:---|:---|:---|:---|
| `desktop_enabled` | Boolean | `true` | Dispatch OS-native notifications (`notify-send`, `osascript`, Windows Toast). |
| `events` | Array of Strings | `["human_intervention_required", "session_crashed", "quota_exhausted"]` | Alert event kinds enabled for notification dispatch. |
| `cooldown_secs` | Integer | `10` | Per-`(kind, target)` deduplication cooldown window in seconds (`0` disables). |
| `webhooks[].name` | String | `""` | Friendly label for the webhook target. |
| `webhooks[].url` | String | `""` | Destination HTTP/HTTPS URL. |
| `webhooks[].format` | String | `"generic_json"` | Payload format: `"generic_json"`, `"slack"`, or `"discord"`. |
| `webhooks[].events` | Array of Strings | All alert kinds | Per-webhook event filter. |
| `webhooks[].secret` | String | `None` | Optional HMAC-SHA256 signing secret sent in `X-AgentControll-Signature` (`sha256=<hex>`). |
| `webhooks[].timeout_ms` | Integer | `5000` | Request timeout in milliseconds (minimum 100ms). |
| `webhooks[].enabled` | Boolean | `true` | Toggle this webhook target on or off. |

---

## Environment Variables

| Variable | Default | Purpose |
|:---|:---|:---|
| `AC_CONFIG` | None | Overrides the path to `config.toml`. |
| `AC_SOCKET` | Config `socket_path` | Overrides the IPC socket / Named Pipe path for `ac` and `agentcontroll`. |
| `AC_LOG` | Config `log_level` | Tracing filter string for daemon output (e.g. `debug,ac_core::pty=trace`). |
| `AC_WS_TOKEN` | None | Admin-scoped bearer token loaded into the shared WebSocket & Web Companion token registry. |
| `AC_AUTH_HOST` / `AGENTCONTROL_AUTH_HOST` | Auto-detected LAN IP | Hostname or IP advertised in the cross-device Antigravity login portal URL/QR code. |
| `AGENTCONTROL_BIN_DIR` | None | Override directory path to look for prebuilt binaries before downloading (npm wrapper). |
| `AGENTCONTROL_DOWNLOAD_URL_BASE` | GitHub Release URL | Override base URL for release archive and `SHA256SUMS` downloads (npm wrapper / installers). |
| `XDG_CONFIG_HOME` | `~/.config` | Base path for configuration files and profile credentials (Unix). |
| `XDG_DATA_HOME` | `~/.local/share` | Base path for persistent SQLite event databases (Unix). |
| `XDG_RUNTIME_DIR` | System temp dir | Directory for POSIX domain sockets (`mode 0600`) on Unix. |

---

## Precedence Order

When resolving configuration options, Agent Control applies precedence in the following descending order:

1. **CLI Flags** (e.g., `--socket <path>`, `--config <path>`)
2. **Environment Variables** (e.g., `AC_SOCKET`, `AC_LOG`, `AC_CONFIG`, `AC_WS_TOKEN`)
3. **Configuration File** (`config.toml`)
4. **Built-in Defaults**
