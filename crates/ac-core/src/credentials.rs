//! Secure Local Credential Management for Provider Accounts.
//!
//! Stores credentials securely on disk with restricted permissions (0700/0600)
//! under ~/.config/agentcontrol/credentials/ so that secrets are never stored
//! in SQLite databases, logs, or UI history.
//!
//! Antigravity (`agy`) credentials are handled exclusively by
//! [`crate::agy_auth`], which owns the typed credential format, validation,
//! browser login and per-account profiles.

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountCredential {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub auth_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub created_at: String,
}

pub fn credentials_dir() -> PathBuf {
    crate::agy_auth::credentials_dir()
}

pub fn ensure_credentials_dir() -> Result<PathBuf> {
    let dir = credentials_dir();
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating credentials dir at {}", dir.display()))?;
        let _ = crate::platform::paths::set_private_dir(&dir);
    }
    Ok(dir)
}

/// Validate an identifier component used in credential filenames.
fn validate_cred_component(s: &str, kind: &str) -> Result<()> {
    if s.is_empty()
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("invalid {kind} for credential storage");
    }
    Ok(())
}

/// Read and parse a generic credential file from disk.
pub fn load_credential(path: &std::path::Path) -> Result<AccountCredential> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("reading credential file {}", path.display()))?;
    let cred: AccountCredential = serde_json::from_str(&content)
        .with_context(|| format!("parsing credential file {}", path.display()))?;
    Ok(cred)
}

/// Save a generic (non-Antigravity) provider credential atomically with private permissions.
pub fn save_credential(
    provider: &str,
    cred_id: &str,
    label: &str,
    auth_mode: &str,
    token: Option<String>,
) -> Result<String> {
    if matches!(provider, "agy" | "antigravity") {
        anyhow::bail!("Antigravity credentials must be saved through agy_auth");
    }
    validate_cred_component(provider, "provider")?;
    validate_cred_component(cred_id, "credential id")?;

    let dir = ensure_credentials_dir()?;
    let path = dir.join(format!("{provider}_{cred_id}.json"));

    let cred = AccountCredential {
        id: cred_id.to_string(),
        provider: provider.to_string(),
        label: label.to_string(),
        auth_mode: auth_mode.to_string(),
        token,
        created_at: Utc::now().to_rfc3339(),
    };

    let content = serde_json::to_vec_pretty(&cred)?;
    let tmp = dir.join(format!(".{provider}_{cred_id}.tmp-{}", ulid::Ulid::new()));
    {
        let mut f = crate::platform::paths::open_private_create_new(&tmp)?;
        std::io::Write::write_all(&mut f, &content)?;
        f.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    let _ = crate::platform::paths::set_private_file(&path);

    Ok(format!("ref:{provider}:{cred_id}"))
}
