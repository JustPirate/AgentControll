# Quick Start Guide

Get started with AgentControll in under two minutes.

---

## 1. Initialize & Launch AgentControll

Run the optional first-time onboarding wizard to configure sandboxing, starter presets, and a workspace project, or launch the interactive terminal environment directly:

```bash
# Optional guided setup
ac init

# Start the TUI dashboard
agentcontroll
```

*(Or `npx agentcontroll` if running via npm.)*

On initial launch, if the background daemon (`agentcontrold`) is not running, AgentControll starts it automatically and opens the dashboard.

---

## 2. Connect an Agent Account (`agy` or `claude`)

Autonomous agents like Antigravity and Claude Code require authenticated accounts. AgentControll isolates credentials per profile:

1. Press **`a`** in the TUI (Dashboard or Accounts tab), or run from the CLI:
   ```bash
   # Antigravity (Google OAuth)
   ac login --provider agy --name "Work Google"

   # Claude Code (isolated CLAUDE_CONFIG_DIR profile or API key)
   ac login --provider claude --name "Work Claude"
   ```
2. For Antigravity (`agy`), choose your authentication method:
   - **Login with Browser:** AgentControll prints a secure authorization link and listens on a local `127.0.0.1` loopback port for the OAuth callback.
   - **Generate Login Link (`--cli`):** For headless servers or SSH sessions without a browser. Open the printed authorization link (or QR portal) on another device, complete sign-in, and paste the redirect URL back into AgentControll.
   - **Import Existing Credentials:** Imports existing credentials from `~/.gemini/antigravity-cli/antigravity-oauth-token`.
3. AgentControll validates the credential and creates an isolated profile at `~/.config/agentcontrol/profiles/<account-id>/` (or `%APPDATA%\agentcontrol\profiles\<account-id>\` on Windows).


---

## 3. Starting an Agent Session

Press **`n`** from the Dashboard or Sessions tab to open the **Start Session** form, or press **`Shift+P`** anywhere to launch from a saved preset.

### Step 3.1: Choose the Agent (or Preset)
Select a preset or launch from the **Agents** tab (`5`) for:
- **`agy`**: Google Antigravity (`agy` CLI)
- **`claude`**: Anthropic Claude Code (`claude` CLI)
- **`pty`**: Generic Shell / PTY session

### Step 3.2: Select Working Directory
Use the interactive path input with tab-completion:
- Type `~` or an absolute path (e.g. `~/projects/my-api`).
- Press **Tab** for real-time filesystem directory completion.

### Step 3.3: Select Provider Account
Choose from your connected accounts. AgentControll displays account status, quota health, and concurrency limits.

### Step 3.4: Choose Execution Mode
Select the agent execution mode:
- **`Default`:** Standard interactive agent loop with user prompts.
- **`Accept Edits` (`--mode=accept-edits`):** Automatically accepts file edits while prompting before shell commands.
- **`Plan` (`--mode=plan`):** Read-only codebase exploration and planning mode.

### Step 3.5: Configure Permission & Access Mode
Set the autonomy level for tool usage and command execution:
- **`Normal` (Default):** Standard safety boundaries and confirmation prompts for sensitive operations.
- **`Dangerously Skip Permissions`:** Auto-approves tool calls and commands (requires explicit confirmation in the TUI warning dialog).

Press **Enter** on **`[ Start Session ]`**. AgentControll spawns the isolated PTY process, applies environment/sandbox isolation, and opens the terminal view.

---

## 4. TUI Navigation & Control

| Key | Action |
|:---|:---|
| **`1`–`6`** / **`Tab` / `BackTab`** | Switch between tabs (`Dashboard`, `Sessions`, `Accounts`, `Activity`, `Agents`, `Settings`) |
| **`a`** | Add a new account (Dashboard / Accounts) |
| **`n`** | Open Start Session form |
| **`Shift+P`** | Open Session Presets picker |
| **`Enter`** / **`t`** | Attach to the currently selected session PTY |
| **`Ctrl+Q`** / **`Ctrl+]`** | Detach from the active session back to the supervisor dashboard |
| **`p`** | Pause the running agent session (`SIGSTOP` on Unix) |
| **`Space`** | Resume a paused session or re-run a stopped/crashed session |
| **`x`** | Stop a running agent session gracefully |
| **`d`** / **`Delete`** | Remove a session or account (with confirmation) |
| **`r`** | Refresh state from the daemon |
| **`?`** | Toggle Help & Keybinding reference modal |
| **`q`** | Exit the TUI (all background agent sessions continue executing) |

---

## 5. Next Steps

- Consult [TUI Guide](TUI.md) for full keyboard navigation and multi-session management.
- Read [Configuration Guide](CONFIGURATION.md) to customize ports, paths, and policy rules.
- Review [Architecture Guide](ARCHITECTURE.md) to understand how PTY multiplexing and daemon isolation work.
