//! Claude Code multi-account authentication & profile isolation (`ADR-014`).
//!
//! Owns:
//!  - Provider & agent-type normalization (`"claude" | "claude-code" | "anthropic"`).
//!  - Credential storage (`credentials/claude_<id>.json`) and strict/legacy ref resolution.
//!  - Per-account isolated profile preparation (`~/.config/agentcontrol/profiles/<id>/`),
//!    with `.claude/` (`CLAUDE_CONFIG_DIR`), `HOME`, `DBUS_SESSION_BUS_ADDRESS=disabled:`,
//!    and ambient auth stripping (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`,
//!    `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CONFIG_DIR`).
//!  - Atomic staging & rollback for account removal.
//!
//! Secrets never appear in errors, `Debug` output, logs, or events.

use std::{
    collections::HashMap,
    fmt, fs,
    path::{Path, PathBuf},
};

use crate::{credentials::AccountCredential, types::Id};

/// Canonical provider identifier for Claude Code accounts.
pub const PROVIDER: &str = "claude";
/// Provider aliases recognized consistently across auth, IPC removal, and doctor.
pub const PROVIDER_ALIASES: [&str; 3] = ["claude", "claude-code", "anthropic"];
/// Agent types a Claude account may run.
pub const AGENT_TYPES: [&str; 2] = ["claude", "claude-code"];

/// Environment variables that could make `claude` authenticate as someone other
/// than the selected account; stripped from isolated child environments.
pub const AMBIENT_AUTH_ENV: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CONFIG_DIR",
];

/// Host home entries that must NEVER be symlinked/copied into an isolated Claude profile.
/// Prefer calling [`is_excluded_home_entry`] for full prefix/Windows coverage.
pub const EXCLUDED_HOME_ENTRIES: [&str; 4] = [
    ".claude",
    ".claude.json",
    ".claude.json.backup",
    ".anthropic",
];

/// Returns `true` if a host `$HOME` / `%USERPROFILE%` entry must NEVER be
/// symlinked or copied into an isolated Claude profile.
pub fn is_excluded_home_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(".claude")
        || lower.starts_with(".anthropic")
        || lower.starts_with("ntuser.")
        || matches!(
            lower.as_str(),
            "appdata"
                | "application data"
                | "local settings"
                | ".config"
                | ".ssh"
                | ".aws"
                | ".gnupg"
        )
}

/// Returns true if `provider` identifies a Claude / Anthropic account.
pub fn is_claude_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "claude" | "claude-code" | "anthropic"
    )
}

/// Returns true if `agent_type` identifies a Claude Code session.
pub fn is_claude_agent_type(agent_type: &str) -> bool {
    matches!(agent_type.trim(), "claude" | "claude-code")
}

// ── Errors ────────────────────────────────────────────────────────────────────

/// User-facing Claude authentication / profile errors. Never contains secrets.
#[derive(Debug, thiserror::Error)]
pub enum ClaudeAuthError {
    #[error("Claude account \"{label}\" cannot be started: no saved credential was found.")]
    NoCredential { label: String },
    #[error(
        "Claude account \"{label}\" cannot be started: saved credential is malformed ({detail})."
    )]
    MalformedCredential { label: String, detail: String },
    #[error(
        "Claude account \"{label}\" cannot be started: saved credential is invalid ({reason})."
    )]
    InvalidCredential { label: String, reason: String },
    #[error("Claude account \"{label}\" cannot be started: environment variable `{var_name}` is unset or empty.")]
    MissingEnvVar { label: String, var_name: String },
    #[error("Claude account \"{label}\" cannot be started: could not prepare profile at {path}: {reason}")]
    ProfileFailure {
        label: String,
        path: String,
        reason: String,
    },
    #[error("Failed to store Claude credential: {0}")]
    Storage(String),
}

pub type ClaudeAuthResult<T> = std::result::Result<T, ClaudeAuthError>;

// ── Paths & Credential Refs ───────────────────────────────────────────────────

fn agentcontrol_config_dir() -> PathBuf {
    crate::platform::paths::config_dir()
}

pub fn credentials_dir() -> PathBuf {
    agentcontrol_config_dir().join("credentials")
}

pub fn profiles_dir() -> PathBuf {
    agentcontrol_config_dir().join("profiles")
}

/// `~/.config/agentcontrol/profiles/<account-id>/`
pub fn profile_dir(account_id: &Id) -> ClaudeAuthResult<PathBuf> {
    let id = account_id.0.as_str();
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ClaudeAuthError::ProfileFailure {
            label: id.to_string(),
            path: profiles_dir().display().to_string(),
            reason: "invalid account id".into(),
        });
    }
    Ok(profiles_dir().join(id))
}

/// Parse `ref:claude:<id>` into `credentials/claude_<id>.json`.
/// Rejects traversal or invalid characters.
pub fn credential_path(cred_ref: &str) -> Option<PathBuf> {
    let id = cred_ref.strip_prefix("ref:claude:")?;
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(credentials_dir().join(format!("claude_{id}.json")))
}

// ── Credential Storage & Resolution ───────────────────────────────────────────

/// Resolved Claude credential material. `Debug` redacts API keys.
#[derive(Clone, PartialEq, Eq)]
pub enum ResolvedClaudeCredential {
    ApiKey(String),
    OAuthProfile,
    HostManaged,
}

impl fmt::Debug for ResolvedClaudeCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("ApiKey([REDACTED])"),
            Self::OAuthProfile => f.write_str("OAuthProfile"),
            Self::HostManaged => f.write_str("HostManaged"),
        }
    }
}

/// Save a Claude API key credential as `credentials/claude_<id>.json` (`0o600` on Unix).
pub fn save_claude_api_key(label: &str, api_key: &str) -> ClaudeAuthResult<String> {
    let label = label.trim();
    let api_key = api_key.trim();
    if label.is_empty() {
        return Err(ClaudeAuthError::Storage(
            "account label cannot be empty".into(),
        ));
    }
    if api_key.is_empty() {
        return Err(ClaudeAuthError::Storage("API key cannot be empty".into()));
    }
    let cred_id = ulid::Ulid::new().to_string();
    crate::credentials::save_credential(
        PROVIDER,
        &cred_id,
        label,
        "api_key",
        Some(api_key.to_string()),
    )
    .map_err(|e| ClaudeAuthError::Storage(e.to_string()))
}

/// Save a Claude OAuth-profile credential marker (`auth_mode = "oauth_profile"`)
/// as `credentials/claude_<id>.json` (`0o600` on Unix).
pub fn save_claude_oauth_profile(label: &str) -> ClaudeAuthResult<String> {
    let label = label.trim();
    if label.is_empty() {
        return Err(ClaudeAuthError::Storage(
            "account label cannot be empty".into(),
        ));
    }
    let cred_id = ulid::Ulid::new().to_string();
    crate::credentials::save_credential(PROVIDER, &cred_id, label, "oauth_profile", None)
        .map_err(|e| ClaudeAuthError::Storage(e.to_string()))
}

/// Delete a Claude credential file when rolling back a failed account registration.
pub fn discard_credential(cred_ref: &str) {
    if let Some(path) = credential_path(cred_ref) {
        let _ = fs::remove_file(path);
    }
}

/// Resolve and validate a Claude `credential_ref`.
///
/// Rules (`SPEC.md` 3.3):
/// - `ref:claude:<id>` -> must exist in `credentials/claude_<id>.json` and parse cleanly;
///   if `auth_mode == "api_key"`, `token` must be non-empty.
/// - `env:<VAR_NAME>` -> resolves `std::env::var(VAR_NAME)` (must be set and non-empty).
/// - `None`, `""`, `"ref:none"`, or legacy non-`ref:claude:` refs -> `HostManaged`
///   (never treats literal `"ref:..."` as an API key).
pub fn resolve_credential(
    cred_ref: Option<&str>,
    label_hint: &str,
) -> ClaudeAuthResult<ResolvedClaudeCredential> {
    let label = label_hint.to_string();
    let Some(raw) = cred_ref.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ResolvedClaudeCredential::HostManaged);
    };

    if raw == "ref:none" {
        return Ok(ResolvedClaudeCredential::HostManaged);
    }

    if raw.starts_with("ref:claude:") {
        let path = credential_path(raw).ok_or_else(|| ClaudeAuthError::MalformedCredential {
            label: label.clone(),
            detail: "invalid Claude credential reference".into(),
        })?;
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ClaudeAuthError::NoCredential { label });
            }
            Err(e) => {
                return Err(ClaudeAuthError::MalformedCredential {
                    label,
                    detail: format!("unreadable credential file: {}", e.kind()),
                });
            }
        };
        let cred: AccountCredential =
            serde_json::from_str(&content).map_err(|_| ClaudeAuthError::MalformedCredential {
                label: label.clone(),
                detail: "credential file is not valid JSON".into(),
            })?;
        let lbl = if cred.label.trim().is_empty() {
            label
        } else {
            cred.label.clone()
        };
        return match cred.auth_mode.as_str() {
            "api_key" => {
                let tok = cred
                    .token
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| ClaudeAuthError::InvalidCredential {
                        label: lbl,
                        reason: "API key credential has an empty token".into(),
                    })?;
                Ok(ResolvedClaudeCredential::ApiKey(tok.to_string()))
            }
            "oauth_profile" => Ok(ResolvedClaudeCredential::OAuthProfile),
            other => Err(ClaudeAuthError::MalformedCredential {
                label: lbl,
                detail: format!("unsupported auth_mode '{other}'"),
            }),
        };
    }

    if let Some(var_name) = raw.strip_prefix("env:") {
        let var_name = var_name.trim();
        if var_name.is_empty() {
            return Err(ClaudeAuthError::MalformedCredential {
                label,
                detail: "empty environment variable name in env: reference".into(),
            });
        }
        let val = std::env::var(var_name)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| ClaudeAuthError::MissingEnvVar {
                label,
                var_name: var_name.to_string(),
            })?;
        return Ok(ResolvedClaudeCredential::ApiKey(val));
    }

    // Legacy non-ref:claude: refs (e.g. `ref:ipc1`) or other host-managed refs:
    // preserve backward compatibility without ever treating literal `ref:...` as an API key.
    Ok(ResolvedClaudeCredential::HostManaged)
}

/// Validate a Claude credential reference without touching any profile directory.
pub fn validate_credential(
    cred_ref: Option<&str>,
    label_hint: &str,
) -> ClaudeAuthResult<ResolvedClaudeCredential> {
    resolve_credential(cred_ref, label_hint)
}

// ── Profile Isolation ─────────────────────────────────────────────────────────

/// Prepared isolated environment and directories for a Claude Code session.
#[derive(Debug, Clone)]
pub struct PreparedClaudeProfile {
    pub profile_dir: PathBuf,
    pub claude_config_dir: PathBuf,
    pub envs: HashMap<String, String>,
    pub env_remove: Vec<String>,
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    crate::platform::paths::set_private_dir(dir)
}

fn link_or_copy_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        crate::platform::paths::link_or_copy_dir(src, dst)
    } else {
        crate::platform::paths::link_or_copy_file(src, dst)
    }
}

fn link_safe_home_entries(real_home: &Path, profile_home: &Path) {
    let Ok(entries) = fs::read_dir(real_home) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_excluded_home_entry(name_str) {
            continue;
        }
        let dst = profile_home.join(&name);
        if fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        let _ = link_or_copy_entry(&entry.path(), &dst);
    }
}

/// Ensure any excluded Claude/Anthropic or sensitive host state path inside
/// `profile_home` is never a symlink pointing back to the host user's credentials.
fn purge_excluded_symlinks(profile_home: &Path) -> std::io::Result<()> {
    let entries = match fs::read_dir(profile_home) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_excluded_home_entry(name_str) {
            continue;
        }
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_symlink() {
                fs::remove_file(&p)?;
            }
        }
    }
    Ok(())
}

/// Prepare `~/.config/agentcontrol/profiles/<account-id>/` and `.claude/` for an
/// isolated Claude Code session.
pub fn prepare_claude_profile(
    account_id: &Id,
    cred_ref: Option<&str>,
) -> ClaudeAuthResult<PreparedClaudeProfile> {
    let home = profile_dir(account_id)?;
    let resolved = resolve_credential(cred_ref, &account_id.0)?;

    let profile_err = |reason: String| ClaudeAuthError::ProfileFailure {
        label: account_id.0.clone(),
        path: home.display().to_string(),
        reason,
    };

    ensure_private_dir(&home).map_err(|e| profile_err(e.to_string()))?;
    purge_excluded_symlinks(&home).map_err(|e| profile_err(e.to_string()))?;

    let claude_dir = home.join(".claude");
    ensure_private_dir(&claude_dir).map_err(|e| profile_err(e.to_string()))?;

    let real_home = crate::platform::paths::home_dir();
    link_safe_home_entries(&real_home, &home);

    let mut envs = HashMap::new();
    envs.insert("HOME".into(), home.to_string_lossy().into_owned());
    #[cfg(windows)]
    envs.insert("USERPROFILE".into(), home.to_string_lossy().into_owned());
    envs.insert(
        "CLAUDE_CONFIG_DIR".into(),
        claude_dir.to_string_lossy().into_owned(),
    );
    envs.insert("AGENTCONTROL_ACCOUNT_ID".into(), account_id.0.clone());
    #[cfg(unix)]
    envs.insert("DBUS_SESSION_BUS_ADDRESS".into(), "disabled:".into());

    if let ResolvedClaudeCredential::ApiKey(key) = resolved {
        envs.insert("ANTHROPIC_API_KEY".into(), key);
    }

    let env_remove = AMBIENT_AUTH_ENV.iter().map(|s| s.to_string()).collect();

    tracing::info!(
        "Prepared isolated Claude profile for account {}: profile_dir={}, claude_config_dir={}",
        account_id,
        home.display(),
        claude_dir.display()
    );

    Ok(PreparedClaudeProfile {
        profile_dir: home,
        claude_config_dir: claude_dir,
        envs,
        env_remove,
    })
}

// ── Atomic Removal Staging ────────────────────────────────────────────────────

/// Staged file/directory moves for atomic Claude account removal with rollback.
#[derive(Debug, Default)]
pub struct RemovalStaging {
    staged: Vec<(PathBuf, PathBuf)>,
}

/// Step 1 of removal: atomically move the Claude profile directory and
/// `credentials/claude_<id>.json` (if present) into a `.removing/` staging dir.
pub fn stage_account_removal(account_id: &Id, cred_ref: &str) -> ClaudeAuthResult<RemovalStaging> {
    let trash = agentcontrol_config_dir().join(".removing").join(format!(
        "{}-{}",
        account_id.0,
        ulid::Ulid::new()
    ));
    let mut staging = RemovalStaging::default();
    let mut targets = vec![profile_dir(account_id)?];
    if let Some(p) = credential_path(cred_ref) {
        targets.push(p);
    }
    for src in targets {
        if src.symlink_metadata().is_err() {
            continue;
        }
        let dst = trash.join(src.file_name().unwrap_or_default());
        let res = fs::create_dir_all(&trash).and_then(|_| fs::rename(&src, &dst));
        if let Err(e) = res {
            staging.rollback();
            return Err(ClaudeAuthError::Storage(format!(
                "could not remove {}: {e}",
                src.display()
            )));
        }
        staging.staged.push((src, dst));
    }
    Ok(staging)
}

impl RemovalStaging {
    /// Undo staging when database removal fails.
    pub fn rollback(&mut self) {
        for (src, dst) in self.staged.drain(..).rev() {
            let _ = fs::rename(&dst, &src);
        }
    }

    /// Permanently delete staged Claude profile and credential data.
    pub fn commit(mut self) -> Vec<String> {
        let mut errors = Vec::new();
        let mut parent = None;
        for (_, dst) in self.staged.drain(..) {
            parent = dst.parent().map(Path::to_path_buf);
            let res = if dst.is_dir()
                && !dst
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
            {
                fs::remove_dir_all(&dst)
            } else {
                fs::remove_file(&dst)
            };
            if let Err(e) = res {
                errors.push(format!("{}: {e}", dst.display()));
            }
        }
        if let Some(p) = parent {
            let _ = fs::remove_dir(p);
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_and_agent_type_aliases() {
        for p in ["claude", "claude-code", "anthropic", "CLAUDE", "Anthropic"] {
            assert!(is_claude_provider(p), "expected {p} to match");
        }
        assert!(!is_claude_provider("agy"));
        assert!(is_claude_agent_type("claude"));
        assert!(is_claude_agent_type("claude-code"));
        assert!(!is_claude_agent_type("agy"));
    }

    #[test]
    fn credential_path_validates_id() {
        assert!(credential_path("ref:claude:01ABC_def-1").is_some());
        assert!(credential_path("ref:claude:../etc").is_none());
        assert!(credential_path("ref:claude:").is_none());
        assert!(credential_path("ref:agy:01ABC").is_none());
    }

    #[test]
    fn debug_redacts_api_key() {
        let r = ResolvedClaudeCredential::ApiKey("sk-ant-super-secret".into());
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("sk-ant-super-secret"));
        assert!(dbg.contains("REDACTED"));
    }

    #[test]
    fn legacy_and_none_refs_are_host_managed() {
        assert_eq!(
            resolve_credential(None, "c").unwrap(),
            ResolvedClaudeCredential::HostManaged
        );
        assert_eq!(
            resolve_credential(Some("ref:none"), "c").unwrap(),
            ResolvedClaudeCredential::HostManaged
        );
        assert_eq!(
            resolve_credential(Some("ref:ipc1"), "c").unwrap(),
            ResolvedClaudeCredential::HostManaged
        );
    }

    #[test]
    fn excluded_home_entries_cover_variants_and_windows_paths() {
        for excluded in [
            ".claude",
            ".claude.json",
            ".claude.json.backup",
            ".claude.json.backup.1734000000",
            ".claude.json.tmp",
            ".claude-server",
            ".CLAUDE_LOCAL",
            ".anthropic",
            ".anthropic_history",
            ".AnthropicConfig",
            "AppData",
            "appdata",
            "Application Data",
            "Local Settings",
            ".config",
            ".ssh",
            ".aws",
            ".gnupg",
            "NTUSER.DAT",
            "ntuser.dat.LOG1",
        ] {
            assert!(
                is_excluded_home_entry(excluded),
                "expected '{excluded}' to be excluded"
            );
        }

        for allowed in [".gitconfig", ".bashrc", ".zshrc", ".vimrc", "projects"] {
            assert!(
                !is_excluded_home_entry(allowed),
                "expected '{allowed}' to be allowed"
            );
        }
    }

    #[test]
    fn purge_excluded_symlinks_removes_variant_symlinks_only() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("host_secret");
        fs::write(&target, "secret").unwrap();

        let prof = tmp.path().join("profile");
        fs::create_dir_all(&prof).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, prof.join(".claude.json.backup.1734")).unwrap();
            std::os::unix::fs::symlink(&target, prof.join(".anthropic_history")).unwrap();
            std::os::unix::fs::symlink(&target, prof.join(".ssh")).unwrap();
            std::os::unix::fs::symlink(&target, prof.join(".gitconfig")).unwrap();
        }
        fs::write(prof.join(".claude.json"), "local-profile-state").unwrap();

        purge_excluded_symlinks(&prof).unwrap();

        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(prof.join(".claude.json.backup.1734")).is_err());
            assert!(fs::symlink_metadata(prof.join(".anthropic_history")).is_err());
            assert!(fs::symlink_metadata(prof.join(".ssh")).is_err());
            assert!(fs::symlink_metadata(prof.join(".gitconfig")).is_ok());
        }
        assert!(prof.join(".claude.json").is_file());
    }
}
