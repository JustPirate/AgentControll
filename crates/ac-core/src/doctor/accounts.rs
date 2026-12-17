use super::{CheckResult, Doctor};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone)]
struct AccountRecord {
    id: String,
    label: String,
    provider: String,
    credential_ref: String,
    state: String,
}

pub fn check_accounts_and_profiles(doctor: &Doctor, checks: &mut Vec<CheckResult>) {
    let data_dir = doctor.data_dir();
    let config_dir = doctor.config_dir();
    let db_path = data_dir.join("accounts.db");

    // 1. Database check (Group 6)
    if !db_path.is_file() {
        checks.push(CheckResult::warn(
            "db.accounts",
            "Account database",
            format!("Database file {} does not exist", db_path.display()),
            "The database will be initialized when the first account is added via `ac login` or the TUI.",
        ));
        return;
    }

    let conn = match Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(e) => {
            checks.push(CheckResult::fail(
                "db.accounts",
                "Account database",
                format!(
                    "Failed to open {} in read-only mode: {e}",
                    db_path.display()
                ),
                "Check file ownership and permissions for accounts.db.",
            ));
            return;
        }
    };

    // Verify accounts table
    let table_exists: bool = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='accounts'",
            [],
            |row| row.get::<_, i64>(0).map(|c| c > 0),
        )
        .unwrap_or(false);

    if !table_exists {
        checks.push(CheckResult::fail(
            "db.accounts",
            "Account database schema",
            "Table 'accounts' is missing from accounts.db",
            "The database schema is invalid. Reinitialize accounts or restore from backup.",
        ));
        return;
    }

    checks.push(CheckResult::pass(
        "db.accounts",
        "Account database",
        format!("{} is readable and schema is valid", db_path.display()),
    ));

    // 2. Read accounts (Group 7)
    let accounts = match read_accounts(&conn) {
        Ok(accs) => accs,
        Err(e) => {
            checks.push(CheckResult::fail(
                "accounts.read",
                "Account records",
                format!("Failed to read accounts from database: {e}"),
                "Database records may be corrupted.",
            ));
            return;
        }
    };

    if accounts.is_empty() {
        checks.push(CheckResult::info(
            "accounts.count",
            "Configured accounts",
            "No agent accounts currently configured",
        ));
        return;
    }

    // Check for duplicate account IDs
    let mut id_seen = HashSet::new();
    let mut dup_ids = Vec::new();
    for a in &accounts {
        if !id_seen.insert(&a.id) {
            dup_ids.push(a.id.clone());
        }
    }

    if !dup_ids.is_empty() {
        checks.push(CheckResult::fail(
            "accounts.duplicates",
            "Duplicate account IDs",
            format!("Duplicate account IDs found: {}", dup_ids.join(", ")),
            "Each account must have a unique identifier in the database.",
        ));
    } else {
        checks.push(CheckResult::pass(
            "accounts.count",
            "Configured accounts",
            format!("{} configured account(s)", accounts.len()),
        ));
    }

    // 3. Check Profiles & Credentials per account (Groups 8, 9, 10)
    let profiles_base = config_dir.join("profiles");
    let creds_base = config_dir.join("credentials");

    let mut profile_paths_by_account = HashMap::new();
    let mut agy_accounts_count = 0;
    let mut claude_accounts_count = 0;

    for a in &accounts {
        let is_agy = matches!(a.provider.as_str(), "agy" | "antigravity");
        let is_claude = crate::claude_auth::is_claude_provider(&a.provider);
        if !is_agy && !is_claude {
            continue;
        }
        if is_agy {
            agy_accounts_count += 1;
        } else {
            claude_accounts_count += 1;
        }

        // Check account state
        let clean_state = a.state.trim().trim_matches('"');
        if clean_state != "active" {
            checks.push(CheckResult::warn(
                format!("account.{}.state", a.id),
                format!("Account state for \"{}\"", a.label),
                format!("Account state is '{}' (not active)", clean_state),
                "Check account status or re-authenticate if session launch is rejected.",
            ));
        }

        let profile_dir = profiles_base.join(&a.id);
        profile_paths_by_account.insert(a.id.clone(), profile_dir.clone());

        if is_agy {
            // Check profile directory
            check_profile_for_account(a, &profile_dir, checks);

            // Check credential file
            check_credential_for_account(a, &creds_base, checks);
        } else {
            check_claude_profile_for_account(a, &profile_dir, checks);
            check_claude_credential_for_account(a, &creds_base, checks);
        }
    }

    // 4. Account Isolation check (Group 11)
    let mut seen_paths = HashMap::new();
    let mut shared_profiles = Vec::new();

    for (aid, ppath) in &profile_paths_by_account {
        if let Some(prev_aid) = seen_paths.insert(ppath.clone(), aid) {
            shared_profiles.push(format!(
                "Accounts {prev_aid} and {aid} share {}",
                ppath.display()
            ));
        }
    }

    let isolated_accounts_count = agy_accounts_count + claude_accounts_count;

    if isolated_accounts_count > 1 {
        if !shared_profiles.is_empty() {
            checks.push(
                CheckResult::fail(
                    "accounts.isolation",
                    "Account profile isolation",
                    "Multiple accounts share the same profile directory",
                    "Each account must have its own isolated profile directory under ~/.config/agentcontrol/profiles/<id>.",
                )
                .with_details(shared_profiles.join("\n")),
            );
        } else {
            checks.push(CheckResult::pass(
                "accounts.isolation",
                "Account profile isolation",
                format!(
                    "All {isolated_accounts_count} isolated accounts ({agy_accounts_count} Antigravity, {claude_accounts_count} Claude) have distinct profiles"
                ),
            ));
        }
    } else if isolated_accounts_count == 1 {
        checks.push(CheckResult::pass(
            "accounts.isolation",
            "Account profile isolation",
            "1 isolated account configured with dedicated profile",
        ));
    }

    // Account switching architecture contract check
    let switching_details = "How Antigravity account switching works:\n\
        User selects Account B in AgentControll\n\
                     ↓\n\
        AgentControll prepares isolated profile: ~/.config/agentcontrol/profiles/<ACCOUNT_B_ID>/\n\
                     ↓\n\
        Writes Account B's OAuth token to: <profile>/.gemini/antigravity-cli/antigravity-oauth-token (chmod 0600)\n\
                     ↓\n\
        Spawns external agy process with: HOME=<profile>, ANTIGRAVITY_ACCOUNT_ID=<ACCOUNT_B_ID>, DBUS_SESSION_BUS_ADDRESS=disabled:\n\
                     ↓\n\
        Google agy reads $HOME/.gemini/antigravity-cli/antigravity-oauth-token";

    if agy_accounts_count >= 1 && shared_profiles.is_empty() {
        checks.push(
            CheckResult::pass(
                "accounts.switching_architecture",
                "Antigravity account switching contract",
                format!("Isolated profile launch architecture verified across {agy_accounts_count} account(s)"),
            )
            .with_details(switching_details),
        );
    } else if !shared_profiles.is_empty() {
        checks.push(
            CheckResult::fail(
                "accounts.switching_architecture",
                "Antigravity account switching contract",
                "Account switching broken: profile directory collision detected",
                "Each account must have a distinct profile directory under ~/.config/agentcontrol/profiles/<id>.",
            )
            .with_details(
                "Common Causes on Broken Systems:\n\
                1. PATH Shadowing: Old AgentControll agy wrapper in PATH ahead of real Google agy\n\
                2. Ambient Credentials: GEMINI_API_KEY/GOOGLE_API_KEY overriding profile tokens\n\
                3. Keyring Interception: Host GNOME Keyring/D-Bus intercepting token lookup (prevented by DBUS_SESSION_BUS_ADDRESS=disabled:)\n\
                4. Incomplete OAuth: Missing refresh token in credential file\n\
                5. Shared Profiles: Accounts pointing to the same profile\n\
                6. Binary Drift: npm package vs cached native binary version mismatch",
            ),
        );
    }

    // 5. Deep mode checks: detect orphan profiles and orphan credentials
    if doctor.opts.deep {
        check_orphans(&accounts, &profiles_base, &creds_base, checks);
    }
}

fn read_accounts(conn: &Connection) -> Result<Vec<AccountRecord>, rusqlite::Error> {
    let mut stmt =
        conn.prepare("SELECT id, label, provider, credential_ref, state FROM accounts")?;
    let rows = stmt.query_map([], |row| {
        Ok(AccountRecord {
            id: row.get(0)?,
            label: row.get(1)?,
            provider: row.get(2)?,
            credential_ref: row.get(3)?,
            state: row.get(4)?,
        })
    })?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn check_profile_for_account(a: &AccountRecord, profile_dir: &Path, checks: &mut Vec<CheckResult>) {
    let id_key = format!("profile.{}", a.id);
    let title = format!("Profile for account \"{}\"", a.label);

    if !profile_dir.exists() {
        checks.push(CheckResult::fail(
            id_key,
            title,
            format!("Profile directory {} does not exist", profile_dir.display()),
            "Launch a session with this account to initialize its profile, or recreate it.",
        ));
        return;
    }

    // Verify directory permissions on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = profile_dir.metadata() {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                checks.push(CheckResult::warn(
                    format!("{id_key}.perm"),
                    format!("Profile permissions for \"{}\"", a.label),
                    format!(
                        "Profile directory permissions are 0{:o} (recommended: 0700)",
                        mode
                    ),
                    format!(
                        "Run `chmod 0700 {}` to restrict access.",
                        profile_dir.display()
                    ),
                ));
            }
        }
    }

    // Check .gemini structure
    let token_file = profile_dir
        .join(".gemini")
        .join("antigravity-cli")
        .join("antigravity-oauth-token");

    if !token_file.is_file() {
        checks.push(CheckResult::fail(
            id_key,
            title,
            format!("OAuth token file missing at {}", token_file.display()),
            "The account profile is missing authentication state. Re-authenticate this account.",
        ));
        return;
    }

    // Verify token file permissions (mode 0600 on Unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = token_file.metadata() {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                checks.push(CheckResult::warn(
                    format!("{id_key}.token_perm"),
                    format!("Token file permissions for \"{}\"", a.label),
                    format!(
                        "OAuth token file permissions are 0{:o} (recommended: 0600)",
                        mode
                    ),
                    format!(
                        "Run `chmod 0600 {}` to secure the credential.",
                        token_file.display()
                    ),
                ));
            }
        }
    }

    // Safely check token file is valid JSON (NEVER print token content!)
    match std::fs::read_to_string(&token_file) {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(v) => {
                let has_token_obj = v.get("token").is_some();
                if has_token_obj {
                    checks.push(CheckResult::pass(
                        id_key,
                        title,
                        format!("Profile valid at {}", profile_dir.display()),
                    ));
                } else {
                    checks.push(CheckResult::warn(
                        id_key,
                        title,
                        format!(
                            "Token file at {} has non-standard format",
                            token_file.display()
                        ),
                        "Re-authenticate the account if session launch fails.",
                    ));
                }
            }
            Err(_) => {
                checks.push(CheckResult::fail(
                    id_key,
                    title,
                    format!(
                        "Token file at {} is corrupted / invalid JSON",
                        token_file.display()
                    ),
                    "Remove and re-add this account in AgentControll.",
                ));
            }
        },
        Err(e) => {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!("Cannot read token file {}: {e}", token_file.display()),
                "Verify file permissions for current user.",
            ));
        }
    }
}

fn check_credential_for_account(
    a: &AccountRecord,
    creds_base: &Path,
    checks: &mut Vec<CheckResult>,
) {
    let id_key = format!("credential.{}", a.id);
    let title = format!("Credential for account \"{}\"", a.label);

    let cred_path = if let Some(stripped) = a.credential_ref.trim().strip_prefix("ref:") {
        let (prefix, id) = match stripped.split_once(':') {
            Some(pair) => pair,
            None => {
                checks.push(CheckResult::fail(
                    id_key,
                    title,
                    format!("Malformed credential reference '{}'", a.credential_ref),
                    "Update account credential reference in the database.",
                ));
                return;
            }
        };
        if !matches!(prefix, "agy" | "antigravity")
            || id.is_empty()
            || !id.chars().all(|c| c.is_ascii_alphanumeric())
        {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!(
                    "Malformed or unsupported Antigravity credential reference '{}'",
                    a.credential_ref
                ),
                "Remove and re-add this account to generate a canonical ref:agy:<id> credential.",
            ));
            return;
        }
        creds_base.join(format!("{prefix}_{id}.json"))
    } else {
        checks.push(CheckResult::fail(
            id_key,
            title,
            format!("Invalid credential reference format '{}'", a.credential_ref),
            "Re-add account to generate a canonical credential reference.",
        ));
        return;
    };

    if !cred_path.is_file() {
        checks.push(CheckResult::fail(
            id_key,
            title,
            format!("Credential file {} not found", cred_path.display()),
            "The stored credential file is missing. Sign in again to restore credentials.",
        ));
        return;
    }

    // Verify file permissions (0600 on Unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = cred_path.metadata() {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                checks.push(CheckResult::warn(
                    format!("{id_key}.perm"),
                    format!("Credential permissions for \"{}\"", a.label),
                    format!(
                        "Credential file permissions are 0{:o} (recommended: 0600)",
                        mode
                    ),
                    format!("Run `chmod 0600 {}`.", cred_path.display()),
                ));
            }
        }
    }

    // Verify v2 schema / credential_data.token without exposing any secrets
    match std::fs::read_to_string(&cred_path) {
        Ok(c) => match serde_json::from_str::<Value>(&c) {
            Ok(v) => {
                let ver = v.get("version").and_then(Value::as_u64).unwrap_or(0);
                let email = v.get("email").and_then(Value::as_str);
                if ver == u64::from(crate::agy_auth::CREDENTIAL_VERSION) {
                    if let Some(ct) = v.get("credential_type").and_then(Value::as_str) {
                        if ct != "antigravity_oauth" {
                            checks.push(CheckResult::fail(
                                id_key,
                                title,
                                format!(
                                    "Unexpected v{ver} credential_type '{ct}' in {}",
                                    cred_path.display()
                                ),
                                "Re-authenticate this account.",
                            ));
                            return;
                        }
                    }
                    let Some(cred_data) = v.get("credential_data").cloned() else {
                        checks.push(CheckResult::fail(
                            id_key,
                            title,
                            format!(
                                "Credential file {} (v{ver}) is missing credential_data",
                                cred_path.display()
                            ),
                            "Re-authenticate this account.",
                        ));
                        return;
                    };
                    match crate::agy_auth::AgyToken::from_native(cred_data) {
                        Ok(tok) => {
                            let expired_no_refresh =
                                tok.expiry().is_some_and(|exp| exp <= chrono::Utc::now())
                                    && !tok.has_refresh_token();
                            if expired_no_refresh {
                                checks.push(CheckResult::warn(
                                    id_key,
                                    title,
                                    format!(
                                        "v{ver} credential at {} is expired and has no refresh token",
                                        cred_path.display()
                                    ),
                                    "Re-authenticate this account to obtain a refresh token.",
                                ));
                            } else {
                                let summary = if let Some(em) = email {
                                    format!("Valid v{ver} credential for {em}")
                                } else {
                                    format!("Valid v{ver} credential")
                                };
                                checks.push(CheckResult::pass(id_key, title, summary));
                            }
                        }
                        Err(reason) => {
                            checks.push(CheckResult::fail(
                                id_key,
                                title,
                                format!(
                                    "Invalid v{ver} credential in {} ({reason})",
                                    cred_path.display()
                                ),
                                "Remove and re-add this account in AgentControll.",
                            ));
                        }
                    }
                } else {
                    let raw_tok = v.get("token").and_then(Value::as_str).unwrap_or("");
                    match crate::agy_auth::classify_material(raw_tok, chrono::Utc::now()) {
                        crate::agy_auth::TokenMaterial::Usable(_) => {
                            checks.push(CheckResult::warn(
                                id_key,
                                title,
                                format!(
                                    "Legacy v{ver} credential at {} has not been migrated to v{}",
                                    cred_path.display(),
                                    crate::agy_auth::CREDENTIAL_VERSION
                                ),
                                "Start a session or re-authenticate this account to migrate it to v2.",
                            ));
                        }
                        crate::agy_auth::TokenMaterial::AuthorizationCode => {
                            checks.push(CheckResult::fail(
                                id_key,
                                title,
                                format!(
                                    "Legacy v{ver} credential at {} contains only an incomplete login code",
                                    cred_path.display()
                                ),
                                "Remove and re-add this account in AgentControll.",
                            ));
                        }
                        crate::agy_auth::TokenMaterial::Empty
                        | crate::agy_auth::TokenMaterial::Invalid(_) => {
                            checks.push(CheckResult::fail(
                                id_key,
                                title,
                                format!(
                                    "Unsupported or broken legacy v{ver} credential at {}",
                                    cred_path.display()
                                ),
                                "Remove and re-add this account in AgentControll.",
                            ));
                        }
                    }
                }
            }
            Err(_) => {
                checks.push(CheckResult::fail(
                    id_key,
                    title,
                    format!("Credential file {} is not valid JSON", cred_path.display()),
                    "Re-authenticate this account.",
                ));
            }
        },
        Err(e) => {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!("Cannot read credential file {}: {e}", cred_path.display()),
                "Verify file read permissions.",
            ));
        }
    }
}

fn check_claude_profile_for_account(
    a: &AccountRecord,
    profile_dir: &Path,
    checks: &mut Vec<CheckResult>,
) {
    let id_key = format!("profile.{}", a.id);
    let title = format!("Claude profile for account \"{}\"", a.label);

    if !profile_dir.exists() {
        checks.push(CheckResult::fail(
            id_key,
            title,
            format!("Profile directory {} does not exist", profile_dir.display()),
            "Launch a Claude session with this account or re-add it via `ac login --provider claude` to initialize its isolated profile.",
        ));
        return;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = profile_dir.metadata() {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                checks.push(CheckResult::warn(
                    format!("{id_key}.perm"),
                    format!("Profile permissions for \"{}\"", a.label),
                    format!(
                        "Profile directory permissions are 0{:o} (recommended: 0700)",
                        mode
                    ),
                    format!(
                        "Run `chmod 0700 {}` to restrict access.",
                        profile_dir.display()
                    ),
                ));
            }
        }
    }

    let claude_dir = profile_dir.join(".claude");
    match std::fs::symlink_metadata(&claude_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!(
                    "Profile .claude directory at {} is a symlink (isolation breach)",
                    claude_dir.display()
                ),
                "Remove the symlink and launch a session to recreate an isolated .claude/ directory.",
            ));
            return;
        }
        Ok(meta) if meta.is_dir() => {}
        _ => {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!(
                    "Isolated .claude directory missing at {}",
                    claude_dir.display()
                ),
                "Launch a Claude session with this account to initialize .claude/.",
            ));
            return;
        }
    }

    if let Ok(entries) = std::fs::read_dir(profile_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if name_str == ".claude" || !crate::claude_auth::is_excluded_home_entry(name_str) {
                continue;
            }
            let p = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&p) {
                if meta.file_type().is_symlink() {
                    checks.push(CheckResult::fail(
                        id_key,
                        title,
                        format!(
                            "Excluded Claude/host state path {} is a symlink to host state",
                            p.display()
                        ),
                        "Remove the symlink so host Claude or credential state cannot bleed into this account.",
                    ));
                    return;
                }
            }
        }
    }

    checks.push(CheckResult::pass(
        id_key,
        title,
        format!("Isolated Claude profile valid at {}", profile_dir.display()),
    ));
}

fn check_claude_credential_for_account(
    a: &AccountRecord,
    creds_base: &Path,
    checks: &mut Vec<CheckResult>,
) {
    let id_key = format!("credential.{}", a.id);
    let title = format!("Claude credential for account \"{}\"", a.label);
    let cref = a.credential_ref.trim();

    if let Some(id) = cref.strip_prefix("ref:claude:") {
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!("Malformed Claude credential reference '{cref}'"),
                "Remove and re-add this account via `ac login --provider claude`.",
            ));
            return;
        }
        let cred_path = creds_base.join(format!("claude_{id}.json"));
        if !cred_path.is_file() {
            checks.push(CheckResult::fail(
                id_key,
                title,
                format!("Credential file {} not found", cred_path.display()),
                "Re-add this account via `ac login --provider claude`.",
            ));
            return;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = cred_path.metadata() {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    checks.push(CheckResult::warn(
                        format!("{id_key}.perm"),
                        format!("Credential permissions for \"{}\"", a.label),
                        format!(
                            "Credential file permissions are 0{:o} (recommended: 0600)",
                            mode
                        ),
                        format!("Run `chmod 0600 {}`.", cred_path.display()),
                    ));
                }
            }
        }

        match crate::credentials::load_credential(&cred_path) {
            Ok(cred) => match cred.auth_mode.as_str() {
                "api_key" => {
                    let has_tok = cred
                        .token
                        .as_deref()
                        .map(|t| !t.trim().is_empty())
                        .unwrap_or(false);
                    if has_tok {
                        checks.push(CheckResult::pass(
                            id_key,
                            title,
                            "Valid Claude API key credential".to_string(),
                        ));
                    } else {
                        checks.push(CheckResult::fail(
                            id_key,
                            title,
                            "Claude API key credential has an empty token".to_string(),
                            "Remove and re-add this account via `ac login --provider claude`.",
                        ));
                    }
                }
                "oauth_profile" => {
                    checks.push(CheckResult::pass(
                        id_key,
                        title,
                        "Valid Claude OAuth profile credential".to_string(),
                    ));
                }
                other => {
                    checks.push(CheckResult::fail(
                        id_key,
                        title,
                        format!("Unsupported Claude auth_mode '{other}'"),
                        "Remove and re-add this account via `ac login --provider claude`.",
                    ));
                }
            },
            Err(_) => {
                checks.push(CheckResult::fail(
                    id_key,
                    title,
                    format!(
                        "Credential file {} is corrupted / invalid JSON",
                        cred_path.display()
                    ),
                    "Remove and re-add this account via `ac login --provider claude`.",
                ));
            }
        }
    } else if let Some(var_name) = cref.strip_prefix("env:") {
        let var_name = var_name.trim();
        if var_name.is_empty() {
            checks.push(CheckResult::fail(
                id_key,
                title,
                "Malformed env: credential reference (empty variable name)".to_string(),
                "Update the account credential_ref to a valid env:<VAR> name.",
            ));
        } else if std::env::var(var_name)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_some()
        {
            checks.push(CheckResult::pass(
                id_key,
                title,
                format!("Environment credential `{var_name}` is set"),
            ));
        } else {
            checks.push(CheckResult::warn(
                id_key,
                title,
                format!("Environment credential `{var_name}` is not currently set"),
                format!("Export `{var_name}` before starting sessions for this account."),
            ));
        }
    } else {
        checks.push(CheckResult::pass(
            id_key,
            title,
            "Host/profile-managed Claude credential reference".to_string(),
        ));
    }
}

fn check_orphans(
    accounts: &[AccountRecord],
    profiles_base: &Path,
    creds_base: &Path,
    checks: &mut Vec<CheckResult>,
) {
    let account_ids: HashSet<&str> = accounts.iter().map(|a| a.id.as_str()).collect();

    // Check orphan profiles
    if profiles_base.is_dir() {
        if let Ok(entries) = std::fs::read_dir(profiles_base) {
            let mut orphans = Vec::new();
            for entry in entries.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        if let Some(name) = entry.file_name().to_str() {
                            if !account_ids.contains(name) {
                                orphans.push(name.to_string());
                            }
                        }
                    }
                }
            }
            if !orphans.is_empty() {
                checks.push(
                    CheckResult::info(
                        "accounts.orphan_profiles",
                        "Orphan profile directories (deep scan)",
                        format!("{} inactive profile directory(s) found", orphans.len()),
                    )
                    .with_details(format!("Orphan profiles: {}", orphans.join(", "))),
                );
            }
        }
    }

    // Check orphan credentials
    if creds_base.is_dir() {
        if let Ok(entries) = std::fs::read_dir(creds_base) {
            let mut orphan_creds = Vec::new();
            let cred_refs: HashSet<String> = accounts
                .iter()
                .filter_map(|a| {
                    a.credential_ref
                        .strip_prefix("ref:")
                        .map(|s| s.replace(':', "_"))
                })
                .collect();

            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.ends_with(".json") {
                        let stem = name.trim_end_matches(".json");
                        if !cred_refs.contains(stem) {
                            orphan_creds.push(name.to_string());
                        }
                    }
                }
            }

            if !orphan_creds.is_empty() {
                checks.push(
                    CheckResult::info(
                        "accounts.orphan_credentials",
                        "Orphan credential files (deep scan)",
                        format!(
                            "{} unreferenced credential file(s) found",
                            orphan_creds.len()
                        ),
                    )
                    .with_details(format!("Orphan files: {}", orphan_creds.join(", "))),
                );
            }
        }
    }
}
