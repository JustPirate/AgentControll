//! Antigravity account onboarding (CLI front end).
//!
//! All authentication, validation and storage logic lives in
//! [`ac_core::agy_auth`] and is shared with the TUI. This module only handles
//! terminal prompts. An account is registered only after a real, validated
//! credential has been saved; a failed login never creates an account.

use anyhow::{Context, Result};
use std::io::{self, BufRead, Write};

use crate::client::DaemonClient;
use ac_core::{agy_auth, claude_auth, types::Id};

/// Read one line from stdin. Returns `None` on EOF.
pub fn read_line() -> Result<Option<String>> {
    let mut line = String::new();
    let n = io::stdin().lock().read_line(&mut line)?;
    Ok((n > 0).then(|| line.trim().to_string()))
}

/// One browser login attempt using the shared service. On success the
/// credential has been validated and saved; returns `(credential_ref, token)`.
///
/// Cross-device shareable link sign-in flow with QR code display and handoff.
pub async fn phone_or_link_login(
    login: &agy_auth::BrowserLogin,
    label: &str,
) -> std::result::Result<(String, agy_auth::AgyToken), agy_auth::AgyAuthError> {
    println!("\n========================================================");
    println!("  Antigravity Cross-Device Sign-in & Shareable Link");
    println!("========================================================\n");

    if let Some(portal_url) = login.portal_url().or_else(|| login.phone_url()) {
        println!("  Cross-Device Sign-in Portal (LAN/Remote):");
        println!("    {portal_url}\n");
        println!("  • Open this URL on any other device (laptop, desktop, tablet, phone)\n    connected to the network.\n");
        if let Some(qr) = agy_auth::qr_code_for(&portal_url) {
            println!("  Or scan with phone / tablet camera to sign in:\n");
            for line in qr.lines() {
                println!("    {line}");
            }
            println!();
        }
    } else if let Some(qr) = agy_auth::qr_code_for(login.authorization_url()) {
        println!("  Scan with phone / tablet camera to sign in:\n");
        for line in qr.lines() {
            println!("    {line}");
        }
        println!();
    }

    println!(
        "  Direct Google Sign-in Link (any browser worldwide):\n    {}\n",
        login.authorization_url()
    );
    println!("  Waiting for sign-in...");
    println!("  • If using another device on the portal, complete sign-in on that page.");
    println!("  • Or paste the final redirect address (http://127.0.0.1:...) below:\n");
    print!("> ");
    let _ = io::stdout().flush();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);

    #[cfg(unix)]
    let (cancel_tx, reader_handle) = {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            let cancel_rx = FdGuard(fds[0]);
            let cancel_tx = FdGuard(fds[1]);
            let handle = tokio::task::spawn_blocking(move || {
                read_lines_until_cancelled(libc::STDIN_FILENO, cancel_rx, tx);
            });
            (Some(cancel_tx), Some(handle))
        } else {
            (None, None)
        }
    };

    #[cfg(not(unix))]
    let reader_handle = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        while let Ok(n) = io::stdin().read_line(&mut line) {
            if n == 0 {
                break;
            }
            let trimmed = line.trim().to_string();
            line.clear();
            if !trimmed.is_empty() && tx.blocking_send(trimmed).is_err() {
                break;
            }
        }
    });

    let res = agy_auth::finish_login_with_handoff(
        login,
        label,
        agy_auth::LOGIN_TIMEOUT,
        &mut rx,
        |err| {
            eprintln!("\nNot accepted: {err}\nPlease try pasting again:\n> ");
            let _ = io::stdout().flush();
        },
    )
    .await;

    #[cfg(unix)]
    {
        drop(cancel_tx);
        if let Some(handle) = reader_handle {
            let _ = handle.await;
        }
    }
    #[cfg(not(unix))]
    reader_handle.abort();

    res
}

#[cfg(unix)]
struct FdGuard(libc::c_int);

#[cfg(unix)]
impl Drop for FdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(unix)]
fn read_lines_until_cancelled(
    input_fd: libc::c_int,
    cancel_rx: FdGuard,
    tx: tokio::sync::mpsc::Sender<String>,
) {
    const MAX_LINE_BYTES: usize = 64 * 1024;
    let mut buf = Vec::with_capacity(256);
    loop {
        let mut pollfds = [
            libc::pollfd {
                fd: input_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel_rx.0,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if pollfds[1].revents != 0 {
            break;
        }
        if pollfds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let mut byte = 0u8;
            let n =
                unsafe { libc::read(input_fd, (&mut byte as *mut u8).cast::<libc::c_void>(), 1) };
            if n == 0 {
                let trimmed = String::from_utf8_lossy(&buf).trim().to_string();
                if !trimmed.is_empty() {
                    let _ = tx.blocking_send(trimmed);
                }
                break;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if byte == b'\n' {
                let trimmed = String::from_utf8_lossy(&buf).trim().to_string();
                buf.clear();
                if !trimmed.is_empty() && tx.blocking_send(trimmed).is_err() {
                    break;
                }
            } else if buf.len() < MAX_LINE_BYTES {
                buf.push(byte);
            }
        } else if pollfds[0].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
    }
}

/// One browser login attempt using the shared service. On success the
/// credential has been validated and saved; returns `(credential_ref, token)`.
///
/// `paste_mode` (`--cli`) skips opening a browser and shows the shareable link + QR code.
pub async fn browser_login(
    label: &str,
    paste_mode: bool,
) -> std::result::Result<(String, agy_auth::AgyToken), agy_auth::AgyAuthError> {
    let login = agy_auth::begin_browser_login().await?;
    if paste_mode {
        return phone_or_link_login(&login, label).await;
    }
    if login.open_in_browser() {
        println!("Opening your default browser for Google sign-in...");
        println!(
            "Waiting for browser authentication (up to {} minutes; Ctrl+C to cancel)...",
            agy_auth::LOGIN_TIMEOUT.as_secs() / 60
        );
        agy_auth::finish_browser_login(&login, label, agy_auth::LOGIN_TIMEOUT).await
    } else {
        println!("Unable to open your default browser on this machine.\n");
        phone_or_link_login(&login, label).await
    }
}

/// Interactive "add Antigravity account" flow. Returns the new account ID.
pub async fn run_add_account_flow(
    client: &DaemonClient,
    suggested_label: Option<String>,
    paste_mode: bool,
) -> Result<Id> {
    println!("Add Antigravity Account\n");

    let label = match suggested_label {
        Some(l) if !l.trim().is_empty() => {
            ensure_label_unique(client, l.trim()).await?;
            l.trim().to_string()
        }
        _ => prompt_for_label(client).await?,
    };

    let detected = agy_auth::detect_local_login();
    println!("\nLogin to Antigravity:\n");
    println!("  1. Login with Browser (recommended)");
    println!("  2. Login with Cross-Device / Shareable Link (QR code)");
    if let Some((ident, _)) = &detected {
        println!("  3. Import existing agy login ({ident})");
    }
    let max = if detected.is_some() { 3 } else { 2 };
    let choice = prompt_choice(max)?.context("Cancelled. The account was not added.")?;

    let (credential_ref, token) = match choice {
        1 => loop {
            match browser_login(&label, paste_mode).await {
                Ok(r) => break r,
                Err(e) => {
                    eprintln!("\n{e}\n");
                    print!("[r] Retry   [Enter] Cancel: ");
                    io::stdout().flush()?;
                    if !matches!(read_line()?.as_deref(), Some("r" | "R")) {
                        anyhow::bail!("Cancelled. The account was not added.");
                    }
                }
            }
        },
        2 => loop {
            let login = match agy_auth::begin_browser_login().await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("\n{e}\n");
                    anyhow::bail!("Cancelled. The account was not added.");
                }
            };
            match phone_or_link_login(&login, &label).await {
                Ok(r) => break r,
                Err(e) => {
                    eprintln!("\n{e}\n");
                    print!("[r] Retry   [Enter] Cancel: ");
                    io::stdout().flush()?;
                    if !matches!(read_line()?.as_deref(), Some("r" | "R")) {
                        anyhow::bail!("Cancelled. The account was not added.");
                    }
                }
            }
        },
        3 => {
            let tok = detected
                .map(|(_, t)| t)
                .context("No local agy login found")?;
            (
                agy_auth::save_new_credential(&label, &tok, "local_import")?,
                tok,
            )
        }
        _ => unreachable!(),
    };

    let account_id = match client
        .register_account(
            &label,
            agy_auth::PROVIDER,
            &agy_auth::AGENT_TYPES,
            &credential_ref,
            2,
            &["google"],
        )
        .await
    {
        Ok(id) => id,
        Err(e) => {
            agy_auth::discard_credential(&credential_ref);
            return Err(e.context("The account was not added"));
        }
    };

    println!("\n✓ Login successful");
    println!("  Account:  {label}");
    if let Some(email) = token.email() {
        println!("  Google:   {email}");
    }
    println!("  Provider: Antigravity");
    println!("  Status:   ● Ready\n");
    Ok(account_id)
}

/// Add a Claude Code account via API key (`--api-key-env`, `--api-key-stdin`, or interactive)
/// or isolated OAuth profile (`CLAUDE_CONFIG_DIR`).
pub async fn run_add_claude_account_flow(
    client: &DaemonClient,
    suggested_label: Option<String>,
    api_key_env: Option<String>,
    api_key_stdin: bool,
) -> Result<Id> {
    println!("Add Claude Code Account\n");

    let label = match suggested_label {
        Some(l) if !l.trim().is_empty() => {
            ensure_label_unique(client, l.trim()).await?;
            l.trim().to_string()
        }
        _ if api_key_stdin => {
            anyhow::bail!("--name is required when reading the API key from --api-key-stdin.");
        }
        _ => prompt_for_label(client).await?,
    };

    let (credential_ref, auth_mode_label) = if let Some(var_name) = api_key_env {
        let var_name = var_name.trim();
        let val = std::env::var(var_name)
            .with_context(|| format!("Environment variable `{var_name}` is not set"))?;
        let trimmed = val.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Environment variable `{var_name}` is empty");
        }
        let cref = claude_auth::save_claude_api_key(&label, trimmed)?;
        (cref, format!("API key (from ${var_name})"))
    } else if api_key_stdin {
        let mut buf = String::new();
        io::Read::read_to_string(&mut io::stdin().lock(), &mut buf)?;
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            anyhow::bail!("No API key was provided on stdin");
        }
        let cref = claude_auth::save_claude_api_key(&label, trimmed)?;
        (cref, "API key (from stdin)".to_string())
    } else {
        println!("\nClaude Code authentication mode:\n");
        println!("  1. Anthropic API key");
        println!("  2. Isolated OAuth profile (sign in with `claude /login` inside profile)");
        let choice = prompt_choice(2)?.context("Cancelled. The account was not added.")?;
        match choice {
            1 => {
                print!("\nEnter Anthropic API key:\n> ");
                io::stdout().flush()?;
                let key = read_line()?.context("Cancelled. The account was not added.")?;
                if key.trim().is_empty() {
                    anyhow::bail!("API key cannot be empty. The account was not added.");
                }
                let cref = claude_auth::save_claude_api_key(&label, key.trim())?;
                (cref, "API key".to_string())
            }
            2 => {
                let cref = claude_auth::save_claude_oauth_profile(&label)?;
                (cref, "Isolated OAuth profile".to_string())
            }
            _ => unreachable!(),
        }
    };

    let account_id = match client
        .register_account(
            &label,
            claude_auth::PROVIDER,
            &claude_auth::AGENT_TYPES,
            &credential_ref,
            2,
            &["anthropic"],
        )
        .await
    {
        Ok(id) => id,
        Err(e) => {
            claude_auth::discard_credential(&credential_ref);
            return Err(e.context("The account was not added"));
        }
    };

    let profile_info = match claude_auth::prepare_claude_profile(&account_id, Some(&credential_ref))
    {
        Ok(p) => Some(p.claude_config_dir),
        Err(e) => {
            eprintln!("Warning: could not pre-create Claude profile directory: {e}");
            None
        }
    };

    println!("\n✓ Claude account added");
    println!("  Account:  {label}");
    println!("  Provider: Claude Code");
    println!("  Auth:     {auth_mode_label}");
    if let Some(cfg_dir) = profile_info {
        println!("  Config:   {}", cfg_dir.display());
    }
    println!("  Status:   ● Ready\n");
    Ok(account_id)
}

/// Prompt for a numbered choice in `1..=max`. Re-prompts on invalid input;
/// returns `None` on EOF or `q`. Never defaults to an option.
pub fn prompt_choice(max: usize) -> Result<Option<usize>> {
    loop {
        print!("\nSelect [1-{max}] (q to cancel): ");
        io::stdout().flush()?;
        let Some(line) = read_line()? else {
            return Ok(None);
        };
        match crate::launcher::parse_selection(&line, max) {
            Ok(Some(n)) => return Ok(Some(n)),
            Ok(None) => return Ok(None),
            Err(msg) => println!("{msg}"),
        }
    }
}

async fn ensure_label_unique(client: &DaemonClient, label: &str) -> Result<()> {
    let existing = client.list_accounts().await?;
    if existing.iter().any(|a| a.label.eq_ignore_ascii_case(label)) {
        anyhow::bail!("You already have an account named \"{label}\". Choose another name.");
    }
    Ok(())
}

/// Prompt for a unique account label, checking for duplicates.
async fn prompt_for_label(client: &DaemonClient) -> Result<String> {
    let existing_accounts = client.list_accounts().await?;

    loop {
        print!("Account name:\n> ");
        io::stdout().flush()?;
        let label = read_line()?.context("Cancelled. Account was NOT added.")?;

        if label.is_empty() {
            println!("Account name cannot be empty. Please enter a valid name.\n");
            continue;
        }
        if existing_accounts
            .iter()
            .any(|a| a.label.eq_ignore_ascii_case(&label))
        {
            println!("\nYou already have an account named \"{label}\".\n\nChoose another name:");
            continue;
        }
        return Ok(label);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellable_fd_reader_exits_promptly_without_deadlocking_stdin() {
        let mut in_fds = [0 as libc::c_int; 2];
        let mut cancel_fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(in_fds.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::pipe(cancel_fds.as_mut_ptr()) }, 0);

        let _in_w = FdGuard(in_fds[1]);
        let in_r = FdGuard(in_fds[0]);
        let cancel_w = FdGuard(cancel_fds[1]);
        let cancel_r = FdGuard(cancel_fds[0]);

        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
        let in_fd = in_r.0;
        let handle = tokio::task::spawn_blocking(move || {
            let _keep_in = in_r;
            read_lines_until_cancelled(in_fd, cancel_r, tx);
        });

        // Write a line, confirm delivery
        let line = b"http://127.0.0.1:1/oauth2callback?code=abc\n";
        assert_eq!(
            unsafe { libc::write(in_fds[1], line.as_ptr().cast(), line.len()) },
            line.len() as isize
        );
        let got = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, "http://127.0.0.1:1/oauth2callback?code=abc");

        // Cancel while input_fd is still open and idle -> reader thread must exit promptly
        drop(cancel_w);
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("reader did not exit promptly after cancellation")
            .unwrap();
    }
}
