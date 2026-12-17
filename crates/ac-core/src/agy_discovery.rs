//! Antigravity conversation discovery and profile synchronization.
//!
//! Discovers existing Antigravity (`agy`) conversations created both inside
//! Agent Control account profiles and externally through the host `agy` CLI
//! (`~/.gemini/antigravity-cli/`).
//!
//! External conversations are indexed without modifying Antigravity's original
//! database records. Resumption utilizes Antigravity's supported CLI flag
//! `--conversation <id>` while maintaining account profile and workspace isolation.

use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use rusqlite::{types::Value, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::types::Id;

/// Represents a discovered conversation from Antigravity storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredConversation {
    /// Canonical Antigravity conversation identifier (UUID string).
    pub conversation_id: String,
    /// User-visible title (if empty, preview or default is used).
    pub title: String,
    /// Conversation preview text snippet.
    pub preview: String,
    /// Total interaction step count in the conversation trajectory.
    pub step_count: u32,
    /// ISO 8601 / RFC 3339 timestamp of last modification.
    pub last_modified_time: String,
    /// Associated workspace directory (if resolved and existing on disk).
    pub workspace_path: Option<String>,
    /// Whether this conversation originated outside Agent Control.
    pub is_external: bool,
    /// Associated account ID (if discovered from an Agent Control profile).
    pub account_id: Option<Id>,
    /// Path to the underlying conversation database file.
    pub conversation_db_path: PathBuf,
    /// Human-friendly account label (populated by callers with AccountManager).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
}

/// Result of importing a conversation's allowlisted data into a target account profile.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportConversationResult {
    pub conversation_id: String,
    pub target_account_id: Id,
    pub source_account_id: Option<Id>,
    pub source_is_external: bool,
    pub already_present: bool,
    pub copied_brain_files: usize,
    pub copied_annotations: bool,
}

/// One conversational turn (user prompt + agent response) from history storage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationTurn {
    pub chunk_index: i64,
    pub user_body: String,
    pub agent_body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_step: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_step: Option<i64>,
}

/// Read-only view of a conversation's metadata and transcript turns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationHistory {
    pub conversation_id: String,
    pub title: String,
    pub preview: String,
    pub step_count: u32,
    pub last_modified_time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_account_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_account_label: Option<String>,
    pub is_external: bool,
    pub turns: Vec<ConversationTurn>,
}

/// Fallback or default home directory.
fn home_dir() -> PathBuf {
    crate::platform::paths::home_dir()
}

/// Default host `~/.gemini` directory.
pub fn default_host_gemini_dir() -> PathBuf {
    home_dir().join(".gemini")
}

fn strip_leading_slash_before_windows_drive(path: &str) -> &str {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
    {
        &path[1..]
    } else {
        path
    }
}

fn parse_workspace_uri_str(uri: &str, strip_windows_drive_slash: bool) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }

    let path_str = if let Some(rest) = trimmed.strip_prefix("file://") {
        rest
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return None;
    };

    let decoded = percent_decode_path(path_str);
    if strip_windows_drive_slash {
        Some(strip_leading_slash_before_windows_drive(&decoded).to_string())
    } else {
        Some(decoded)
    }
}

/// Decode a `file:///...` URI string to a normalised absolute `PathBuf`.
pub fn parse_workspace_uri(uri: &str) -> Option<PathBuf> {
    let normalized = parse_workspace_uri_str(uri, cfg!(windows))?;
    let p = PathBuf::from(normalized);
    if p.is_absolute() {
        Some(p)
    } else {
        None
    }
}

/// Helper to percent-decode URL path components.
/// Strictly decodes `%XX` hex sequences while preserving `+` and literal path chars.
pub fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                decoded.push(byte);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Validate that a conversation `.db` file exists, is non-empty, and has a SQLite header.
pub fn validate_conversation_db(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("Conversation database does not exist: {}", path.display());
    }
    let metadata =
        fs::metadata(path).with_context(|| format!("Reading metadata for {}", path.display()))?;
    if metadata.len() < 100 {
        bail!(
            "Conversation database is empty or truncated (size={} bytes): {}",
            metadata.len(),
            path.display()
        );
    }

    // Check first 16 bytes for standard SQLite 3 header: "SQLite format 3\0"
    let mut header = [0u8; 16];
    let mut file = fs::File::open(path)
        .with_context(|| format!("Opening conversation db: {}", path.display()))?;
    use std::io::Read;
    if file.read_exact(&mut header).is_err() || &header != b"SQLite format 3\0" {
        bail!(
            "Conversation database is corrupted or invalid SQLite: {}",
            path.display()
        );
    }

    Ok(())
}

/// Read conversation records from a specific `conversation_summaries.db` file.
/// Never mutates the source database; uses read-only SQLite access.
pub fn read_conversations_from_db(
    db_path: &Path,
    conversations_dir: &Path,
    is_external: bool,
    account_id: Option<Id>,
) -> Result<Vec<DiscoveredConversation>> {
    if !db_path.is_file() {
        return Ok(Vec::new());
    }

    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("Opening read-only SQLite database at {}", db_path.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));

    // Check if the expected table exists
    let table_exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'conversation_summaries'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    if !table_exists {
        return Ok(Vec::new());
    }

    let mut stmt = conn.prepare(
        "SELECT conversation_id, title, preview, step_count, last_modified_time, workspace_uris
         FROM conversation_summaries
         ORDER BY last_modified_time DESC",
    )?;

    let rows = stmt.query_map([], |row| {
        let cid: String = row.get(0)?;
        let title: String = row.get(1).unwrap_or_default();
        let preview: String = row.get(2).unwrap_or_default();
        let step_count: u32 = row.get(3).unwrap_or(0);
        let last_modified_time: String = row.get(4).unwrap_or_default();
        let workspace_uris: String = row.get(5).unwrap_or_default();
        Ok((
            cid,
            title,
            preview,
            step_count,
            last_modified_time,
            workspace_uris,
        ))
    })?;

    let mut results = Vec::new();
    for item in rows.flatten() {
        let (cid, title, preview, step_count, last_modified_time, workspace_uris) = item;
        let cid = cid.trim().to_string();
        if !crate::agy_launch::is_valid_conversation_id(&cid) {
            continue;
        }

        // Verify that the conversation trajectory db actually exists on disk and is valid
        let conv_file = conversations_dir.join(format!("{cid}.db"));
        if !conv_file.is_file() || validate_conversation_db(&conv_file).is_err() {
            tracing::debug!(
                "Skipping conversation {} because db file does not exist or is invalid: {}",
                cid,
                conv_file.display()
            );
            continue;
        }

        // Resolve workspace path from JSON array in workspace_uris
        let mut resolved_workspace = None;
        if let Ok(uris) = serde_json::from_str::<Vec<String>>(&workspace_uris) {
            for u in uris {
                if let Some(p) = parse_workspace_uri(&u) {
                    resolved_workspace = Some(p.to_string_lossy().to_string());
                    break;
                }
            }
        }

        results.push(DiscoveredConversation {
            conversation_id: cid,
            title,
            preview,
            step_count,
            last_modified_time,
            workspace_path: resolved_workspace,
            is_external,
            account_id: account_id.clone(),
            conversation_db_path: conv_file,
            account_label: None,
        });
    }

    Ok(results)
}

/// Discover conversations created in the host Antigravity directory outside Agent Control.
pub fn discover_external_conversations(
    host_gemini: Option<&Path>,
) -> Result<Vec<DiscoveredConversation>> {
    let base = host_gemini
        .map(PathBuf::from)
        .unwrap_or_else(default_host_gemini_dir);
    let agy_dir = base.join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");
    if reject_if_symlink(&agy_dir).is_err()
        || reject_if_symlink(&conv_dir).is_err()
        || reject_if_symlink(&summaries_db).is_err()
    {
        return Ok(Vec::new());
    }

    read_conversations_from_db(&summaries_db, &conv_dir, true, None)
}

/// Discover conversations stored in Agent Control isolated account profiles.
pub fn discover_profile_conversations(
    profiles_base: Option<&Path>,
) -> Result<Vec<DiscoveredConversation>> {
    let base = profiles_base
        .map(PathBuf::from)
        .unwrap_or_else(crate::agy_auth::profiles_dir);

    if !base.is_dir() {
        return Ok(Vec::new());
    }

    let mut all = Vec::new();
    for (account_id, path) in sorted_profile_dirs(&base) {
        let gemini_dir = path.join(".gemini");
        let agy_dir = gemini_dir.join("antigravity-cli");
        let summaries_db = agy_dir.join("conversation_summaries.db");
        let conv_dir = agy_dir.join("conversations");
        if reject_if_symlink(&gemini_dir).is_err()
            || reject_if_symlink(&agy_dir).is_err()
            || reject_if_symlink(&conv_dir).is_err()
            || reject_if_symlink(&summaries_db).is_err()
        {
            continue;
        }

        match read_conversations_from_db(&summaries_db, &conv_dir, false, Some(account_id.clone()))
        {
            Ok(convos) => all.extend(convos),
            Err(e) => {
                tracing::warn!(
                    "Skipping conversation index for profile {}: {e}",
                    account_id.0
                );
            }
        }
    }

    Ok(all)
}

/// Discover all conversations (both profile and external), avoiding duplicates.
/// Profile conversations take priority over external host conversations.
pub fn discover_all_conversations(
    host_gemini: Option<&Path>,
    profiles_base: Option<&Path>,
) -> Result<Vec<DiscoveredConversation>> {
    let mut seen = HashSet::new();
    let mut combined = Vec::new();

    // 1. Profile conversations take priority (already associated with specific accounts)
    let profile_convos = discover_profile_conversations(profiles_base)
        .context("Discovering conversations in Agent Control profiles")?;
    for c in profile_convos {
        if seen.insert(c.conversation_id.clone()) {
            combined.push(c);
        }
    }

    // 2. External conversations
    let ext_convos = discover_external_conversations(host_gemini)
        .context("Discovering external Antigravity conversations")?;
    for c in ext_convos {
        if seen.insert(c.conversation_id.clone()) {
            combined.push(c);
        }
    }

    // Sort by last_modified_time descending (newest first)
    combined.sort_by(|a, b| b.last_modified_time.cmp(&a.last_modified_time));

    Ok(combined)
}

/// Find the source conversation trajectory file across profile and host storage.
///
/// Resolution order (aligned with `discover_all_conversations` and `read_conversation_history`):
/// 1. Isolated account profiles in deterministic sorted ID order.
/// 2. External host storage.
pub fn find_conversation_file(
    conversation_id: &str,
    host_gemini: Option<&Path>,
    profiles_base: Option<&Path>,
) -> Option<PathBuf> {
    let cid = conversation_id.trim();
    if !crate::agy_launch::is_valid_conversation_id(cid) {
        return None;
    }

    // 1. Check profile storage first (deterministic order, rejecting symlinked dirs/files)
    let prof_base = profiles_base
        .map(PathBuf::from)
        .unwrap_or_else(crate::agy_auth::profiles_dir);
    for (_id, prof_dir) in sorted_profile_dirs(&prof_base) {
        let gemini_dir = prof_dir.join(".gemini");
        let agy_dir = gemini_dir.join("antigravity-cli");
        let conv_dir = agy_dir.join("conversations");
        if !is_real_non_symlink_dir(&gemini_dir)
            || !is_real_non_symlink_dir(&agy_dir)
            || !is_real_non_symlink_dir(&conv_dir)
        {
            continue;
        }
        let candidate = conv_dir.join(format!("{cid}.db"));
        if is_regular_non_symlink_file(&candidate) && validate_conversation_db(&candidate).is_ok() {
            return Some(candidate);
        }
    }

    // 2. Check external host storage
    let host_base = host_gemini
        .map(PathBuf::from)
        .unwrap_or_else(default_host_gemini_dir);
    let host_agy = host_base.join("antigravity-cli");
    let host_conv = host_agy.join("conversations");
    if is_real_non_symlink_dir(&host_agy) && is_real_non_symlink_dir(&host_conv) {
        let host_file = host_conv.join(format!("{cid}.db"));
        if is_regular_non_symlink_file(&host_file) && validate_conversation_db(&host_file).is_ok() {
            return Some(host_file);
        }
    }

    None
}

/// Target-first and explicit-source-aware conversation trajectory lookup.
///
/// Resolution order:
/// 1. If `target_account_id` is `Some`, check the target profile's `conversations/<cid>.db`.
/// 2. If `source_account_id` is `Some`, check ONLY that source profile (no fallback to host/others).
/// 3. Otherwise, fall back to `find_conversation_file(cid, host_gemini, profiles_base)` (profiles first, then host).
pub fn find_conversation_file_for(
    conversation_id: &str,
    target_account_id: Option<&Id>,
    source_account_id: Option<&Id>,
    host_gemini: Option<&Path>,
    profiles_base: Option<&Path>,
) -> Option<PathBuf> {
    let cid = conversation_id.trim();
    if !crate::agy_launch::is_valid_conversation_id(cid) {
        return None;
    }

    if let Some(tid) = target_account_id {
        if let Ok(prof) = resolve_profile_dir(tid, profiles_base) {
            let gemini_dir = prof.join(".gemini");
            let agy_dir = gemini_dir.join("antigravity-cli");
            let conv_dir = agy_dir.join("conversations");
            if is_real_non_symlink_dir(&prof)
                && is_real_non_symlink_dir(&gemini_dir)
                && is_real_non_symlink_dir(&agy_dir)
                && is_real_non_symlink_dir(&conv_dir)
            {
                let candidate = conv_dir.join(format!("{cid}.db"));
                if is_regular_non_symlink_file(&candidate)
                    && validate_conversation_db(&candidate).is_ok()
                {
                    return Some(candidate);
                }
            }
        }
    }

    if let Some(src) = source_account_id {
        if let Ok(prof) = resolve_profile_dir(src, profiles_base) {
            let gemini_dir = prof.join(".gemini");
            let agy_dir = gemini_dir.join("antigravity-cli");
            let conv_dir = agy_dir.join("conversations");
            if is_real_non_symlink_dir(&prof)
                && is_real_non_symlink_dir(&gemini_dir)
                && is_real_non_symlink_dir(&agy_dir)
                && is_real_non_symlink_dir(&conv_dir)
            {
                let candidate = conv_dir.join(format!("{cid}.db"));
                if is_regular_non_symlink_file(&candidate)
                    && validate_conversation_db(&candidate).is_ok()
                {
                    return Some(candidate);
                }
            }
        }
        return None;
    }

    find_conversation_file(cid, host_gemini, profiles_base)
}

fn validate_account_id(account_id: &Id) -> Result<&str> {
    let id = account_id.0.as_str();
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("ValidationError: invalid account id '{}'", account_id.0);
    }
    Ok(id)
}

fn resolve_profile_dir(account_id: &Id, profiles_base_override: Option<&Path>) -> Result<PathBuf> {
    let id = validate_account_id(account_id)?;
    match profiles_base_override {
        Some(base) => Ok(base.join(id)),
        None => crate::agy_auth::profile_dir(account_id)
            .map_err(|e| anyhow::anyhow!("Profile directory error: {e}")),
    }
}

fn sorted_profile_dirs(prof_base: &Path) -> Vec<(Id, PathBuf)> {
    let Ok(entries) = fs::read_dir(prof_base) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_real_non_symlink_dir(&path) {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_string();
            if name.is_empty() || name.starts_with('.') {
                return None;
            }
            let id = Id(name.clone());
            if validate_account_id(&id).is_err() {
                return None;
            }
            Some((name, path))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.into_iter().map(|(n, p)| (Id(n), p)).collect()
}

fn is_regular_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

fn reject_if_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("Refusing to traverse symlink path: {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Inspecting path {}", path.display())),
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut cur = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("Refusing to traverse symlink directory: {}", cur.display());
                }
                if !meta.is_dir() {
                    bail!("Expected directory, found non-directory: {}", cur.display());
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                    bail!("Cannot create directory without root: {}", dir.display());
                };
                missing.push(name);
                let Some(parent) = cur.parent() else {
                    bail!("Cannot resolve parent directory for {}", dir.display());
                };
                cur = parent.to_path_buf();
            }
            Err(e) => {
                return Err(e).with_context(|| format!("Inspecting directory {}", cur.display()));
            }
        }
    }

    for seg in missing.into_iter().rev() {
        cur.push(seg);
        fs::create_dir(&cur)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists && is_real_non_symlink_dir(&cur) {
                    Ok(())
                } else {
                    Err(e)
                }
            })
            .with_context(|| format!("Creating directory at {}", cur.display()))?;
        crate::platform::paths::set_private_dir(&cur)
            .with_context(|| format!("Setting 0700 permissions on {}", cur.display()))?;
    }

    crate::platform::paths::set_private_dir(dir)
        .with_context(|| format!("Setting 0700 permissions on {}", dir.display()))?;
    Ok(())
}

fn set_private_file_perms(path: &Path) -> Result<()> {
    crate::platform::paths::set_private_file(path)
        .with_context(|| format!("Setting 0600 permissions on {}", path.display()))?;
    Ok(())
}

fn remove_if_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("Removing existing symlink at {}", path.display())
                    });
                }
            }
        }
    }
    Ok(())
}

fn copy_file_private(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("Inspecting source file {}", src.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("Refusing non-regular source file: {}", src.display());
    }
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Destination has no parent: {}", dst.display()))?;
    ensure_private_dir(parent)?;
    remove_if_symlink(dst)?;

    let file_name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = parent.join(format!(".{file_name}.tmp-{}", ulid::Ulid::new()));

    let res = (|| -> Result<()> {
        let mut src_file = fs::File::open(src)
            .with_context(|| format!("Opening source file {}", src.display()))?;
        let mut dst_file = crate::platform::paths::open_private_create_new(&tmp)
            .with_context(|| format!("Creating staging file {}", tmp.display()))?;
        std::io::copy(&mut src_file, &mut dst_file)?;
        dst_file.sync_all()?;
        drop(dst_file);
        set_private_file_perms(&tmp)?;
        fs::rename(&tmp, dst)
            .with_context(|| format!("Moving {} -> {}", tmp.display(), dst.display()))?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn remove_sqlite_sidecars(db_path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        let sidecar = PathBuf::from(os);
        match fs::symlink_metadata(&sidecar) {
            Ok(_) => match fs::remove_file(&sidecar) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("Removing stale SQLite sidecar {}", sidecar.display())
                    });
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Inspecting SQLite sidecar {}", sidecar.display()));
            }
        }
    }
    Ok(())
}

fn backup_sqlite_db_private(src_db: &Path, dst_db: &Path, cid: &str) -> Result<()> {
    let meta = fs::symlink_metadata(src_db)
        .with_context(|| format!("Inspecting source db {}", src_db.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "Refusing symlinked conversation database: {}",
            src_db.display()
        );
    }
    validate_conversation_db(src_db)?;

    let parent = dst_db
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Destination DB has no parent: {}", dst_db.display()))?;
    ensure_private_dir(parent)?;
    remove_if_symlink(dst_db)?;

    let tmp_db = parent.join(format!(".{cid}.db.tmp-{}", ulid::Ulid::new()));
    let res = (|| -> Result<()> {
        let src_conn = Connection::open_with_flags(
            src_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("Opening source SQLite DB {}", src_db.display()))?;
        let mut dst_conn = Connection::open(&tmp_db)
            .with_context(|| format!("Creating staging SQLite DB {}", tmp_db.display()))?;
        {
            let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn)
                .context("Initializing SQLite backup")?;
            backup
                .run_to_completion(100, Duration::from_millis(5), None)
                .context("Running WAL-safe SQLite backup")?;
        }
        // Convert staged DB from WAL (copied from source header) to DELETE journal mode
        // so leftover target -wal/-shm sidecars can never replay over newly imported data.
        dst_conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
            .context("Switching staged SQLite DB to DELETE journal mode")?;
        drop(dst_conn);
        drop(src_conn);

        remove_sqlite_sidecars(&tmp_db)?;
        set_private_file_perms(&tmp_db)?;
        validate_conversation_db(&tmp_db)?;
        remove_sqlite_sidecars(dst_db)?;
        fs::rename(&tmp_db, dst_db)
            .with_context(|| format!("Moving {} -> {}", tmp_db.display(), dst_db.display()))?;
        remove_sqlite_sidecars(dst_db)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_db);
        let _ = remove_sqlite_sidecars(&tmp_db);
    }
    res
}

/// Copy the selected conversation's summary row into the isolated profile.
/// Antigravity resolves `--conversation` through this index as well as the
/// trajectory database, so linking only `<id>.db` is insufficient.
fn sync_conversation_summary(
    source_db: &Path,
    target_db: &Path,
    conversation_id: &str,
) -> Result<()> {
    if !source_db.is_file() {
        bail!(
            "Conversation summary database does not exist: {}",
            source_db.display()
        );
    }
    if let Some(parent) = target_db.parent() {
        fs::create_dir_all(parent)?;
    }
    let source = Connection::open_with_flags(
        source_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    let create_sql: String = source
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='conversation_summaries'",
            [],
            |row| row.get(0),
        )
        .context("Host conversation summary table is missing")?;
    let source_columns = table_columns(&source, "conversation_summaries")?;
    if !source_columns
        .iter()
        .any(|column| column == "conversation_id")
    {
        bail!("Conversation summary table has no conversation_id column");
    }
    let source_values: Vec<Value> = {
        let sql = "SELECT * FROM conversation_summaries WHERE conversation_id = ?1".to_string();
        let mut statement = source.prepare(&sql)?;
        let count = statement.column_count();
        let mut rows = statement.query([conversation_id])?;
        let Some(row) = rows.next()? else {
            bail!("Conversation {conversation_id} is missing from host summary index");
        };
        (0..count)
            .map(|index| row.get(index))
            .collect::<rusqlite::Result<_>>()?
    };

    let target = Connection::open(target_db)?;
    let target_table_exists: bool = target.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_summaries')",
        [],
        |row| row.get(0),
    )?;
    if !target_table_exists {
        target.execute_batch(&create_sql)?;
    }
    let target_columns = table_columns(&target, "conversation_summaries")?;
    let columns: Vec<String> = source_columns
        .iter()
        .filter(|column| target_columns.contains(column))
        .cloned()
        .collect();
    if !columns.iter().any(|column| column == "conversation_id") {
        bail!("Profile conversation summary table has no conversation_id column");
    }
    let indexes: Vec<usize> = columns
        .iter()
        .map(|column| {
            source_columns
                .iter()
                .position(|source| source == column)
                .unwrap()
        })
        .collect();
    let quoted = columns
        .iter()
        .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql =
        format!("INSERT OR IGNORE INTO conversation_summaries ({quoted}) VALUES ({placeholders})");
    let values: Vec<Value> = indexes
        .iter()
        .map(|index| source_values[*index].clone())
        .collect();
    target.execute(&sql, rusqlite::params_from_iter(values))?;
    Ok(())
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<String>> {
    let mut statement = connection.prepare(&format!(
        "PRAGMA table_info(\"{}\")",
        table.replace('"', "\"\"")
    ))?;
    let rows = statement.query_map([], |row| row.get(1))?;
    Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
}

/// Ensure a conversation file is accessible inside the given account profile.
///
/// If the file is not already in the profile's `.gemini/antigravity-cli/conversations/`
/// Link (or copy on Windows without symlink privileges) an external conversation
/// into the profile so `agy --conversation <id>` can open and resume it natively.
/// Conversations belonging to other account profiles are strictly rejected to enforce
/// account profile isolation.
pub fn link_conversation_to_profile(
    account_id: &Id,
    conversation_id: &str,
    host_gemini: Option<&Path>,
) -> Result<PathBuf> {
    let cid = conversation_id.trim();
    if !crate::agy_launch::is_valid_conversation_id(cid) {
        bail!("ValidationError: invalid conversation id: {conversation_id}");
    }
    let home = crate::agy_auth::profile_dir(account_id)
        .map_err(|e| anyhow::anyhow!("Profile directory error: {e}"))?;
    let target_dir = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversations");
    fs::create_dir_all(&target_dir)
        .with_context(|| format!("Creating conversations dir at {}", target_dir.display()))?;

    let target_file = target_dir.join(format!("{cid}.db"));
    let host_base = host_gemini
        .map(PathBuf::from)
        .unwrap_or_else(default_host_gemini_dir);
    let host_agy_dir = host_base.join("antigravity-cli");
    let host_file = host_agy_dir.join("conversations").join(format!("{cid}.db"));
    let profile_agy_dir = home.join(".gemini").join("antigravity-cli");
    if target_file.is_file() {
        validate_conversation_db(&target_file)?;
        if host_file.is_file() {
            sync_conversation_summary(
                &host_agy_dir.join("conversation_summaries.db"),
                &profile_agy_dir.join("conversation_summaries.db"),
                cid,
            )?;
        }
        return Ok(target_file);
    }

    // 1. Check external host storage
    let source_file = if host_file.is_file() && validate_conversation_db(&host_file).is_ok() {
        host_file.clone()
    } else {
        // Check if it belongs to another account profile (account isolation violation)
        let prof_base = crate::agy_auth::profiles_dir();
        let mut in_other_profile = false;
        if let Ok(entries) = fs::read_dir(&prof_base) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p != home {
                    let candidate = p
                        .join(".gemini")
                        .join("antigravity-cli")
                        .join("conversations")
                        .join(format!("{cid}.db"));
                    if candidate.is_file() && validate_conversation_db(&candidate).is_ok() {
                        in_other_profile = true;
                        break;
                    }
                }
            }
        }

        if in_other_profile {
            bail!(
                "Conversation '{}' belongs to another account profile; cannot resume across account boundaries",
                cid
            );
        }

        bail!(
            "Conversation '{}' not found in external Antigravity storage",
            cid
        );
    };

    validate_conversation_db(&source_file)?;

    // Create symlink (or copy on Windows if unprivileged) into the profile
    if target_file.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&target_file);
    }
    crate::platform::paths::link_or_copy_file(&source_file, &target_file).with_context(|| {
        format!(
            "Linking conversation {} -> {}",
            source_file.display(),
            target_file.display()
        )
    })?;

    if source_file == host_file {
        if let Err(error) = sync_conversation_summary(
            &host_agy_dir.join("conversation_summaries.db"),
            &profile_agy_dir.join("conversation_summaries.db"),
            cid,
        ) {
            let _ = fs::remove_file(&target_file);
            return Err(error).context("Importing external conversation into profile index");
        }
    }

    tracing::info!(
        "Linked external conversation {} into profile {}",
        cid,
        account_id.0
    );

    Ok(target_file)
}

/// Copy allowlisted summary tables (`conversation_summaries`, `conversations_fts`,
/// `conversation_parents`) for a single `conversation_id` from `source_db` to `target_db`.
/// Gracefully succeeds when `source_db` or the matching row does not exist.
fn sync_conversation_summary_allowlisted(
    source_db: &Path,
    target_db: &Path,
    conversation_id: &str,
    overwrite: bool,
) -> Result<()> {
    if !is_regular_non_symlink_file(source_db) {
        return Ok(());
    }

    let source = Connection::open_with_flags(
        source_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("Opening source summaries DB {}", source_db.display()))?;

    let has_summaries: bool = source
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_summaries')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    let has_fts: bool = source
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversations_fts')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    let has_parents: bool = source
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_parents')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);

    if !has_summaries && !has_fts && !has_parents {
        return Ok(());
    }

    if let Some(parent) = target_db.parent() {
        ensure_private_dir(parent)?;
    }
    remove_if_symlink(target_db)?;

    let mut target = Connection::open(target_db)
        .with_context(|| format!("Opening target summaries DB {}", target_db.display()))?;
    target
        .busy_timeout(Duration::from_secs(5))
        .with_context(|| format!("Configuring busy_timeout on {}", target_db.display()))?;

    let tx = target
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .with_context(|| {
            format!(
                "Starting IMMEDIATE transaction on target summaries DB {}",
                target_db.display()
            )
        })?;

    if has_summaries {
        copy_table_rows_for_cid(
            &source,
            &tx,
            "conversation_summaries",
            conversation_id,
            overwrite,
            false,
        )?;
    }
    if has_fts {
        copy_table_rows_for_cid(
            &source,
            &tx,
            "conversations_fts",
            conversation_id,
            overwrite,
            true,
        )?;
    }
    if has_parents {
        copy_table_rows_for_cid(
            &source,
            &tx,
            "conversation_parents",
            conversation_id,
            overwrite,
            false,
        )?;
    }

    tx.commit().with_context(|| {
        format!(
            "Committing target summaries DB transaction on {}",
            target_db.display()
        )
    })?;

    drop(target);
    if target_db.is_file() {
        set_private_file_perms(target_db)?;
    }
    Ok(())
}

fn ensure_create_if_not_exists(sql: &str) -> String {
    let trimmed = sql.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["create virtual table", "create table"] {
        if let Some(after_prefix) = lower.strip_prefix(prefix) {
            if after_prefix.starts_with(char::is_whitespace) {
                let rest = trimmed[prefix.len()..].trim_start();
                if rest.to_ascii_lowercase().starts_with("if not exists") {
                    return trimmed.to_string();
                }
                return format!("{} IF NOT EXISTS {}", &trimmed[..prefix.len()], rest);
            }
        }
    }
    sql.to_string()
}

fn copy_table_rows_for_cid(
    source: &Connection,
    target: &Connection,
    table_name: &str,
    conversation_id: &str,
    overwrite: bool,
    is_fts: bool,
) -> Result<()> {
    let create_sql: Option<String> = source
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            [table_name],
            |row| row.get(0),
        )
        .ok();
    let Some(create_sql) = create_sql else {
        return Ok(());
    };

    let source_columns = table_columns(source, table_name)?;
    if !source_columns.iter().any(|c| c == "conversation_id") {
        return Ok(());
    }

    let select_sql = format!(
        "SELECT * FROM \"{}\" WHERE conversation_id = ?1",
        table_name.replace('"', "\"\"")
    );
    let mut stmt = source.prepare(&select_sql)?;
    let col_count = stmt.column_count();
    let mut rows = stmt.query([conversation_id])?;
    let mut fetched_rows: Vec<Vec<Value>> = Vec::new();
    while let Some(row) = rows.next()? {
        let vals = (0..col_count)
            .map(|idx| row.get(idx))
            .collect::<rusqlite::Result<Vec<Value>>>()?;
        fetched_rows.push(vals);
    }

    if fetched_rows.is_empty() {
        return Ok(());
    }

    let target_exists: bool = target.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table_name],
        |row| row.get(0),
    )?;
    if !target_exists {
        let safe_create_sql = ensure_create_if_not_exists(&create_sql);
        target.execute_batch(&safe_create_sql)?;
    }

    let target_columns = table_columns(target, table_name)?;
    let columns: Vec<String> = source_columns
        .iter()
        .filter(|col| target_columns.contains(col))
        .cloned()
        .collect();
    if !columns.iter().any(|col| col == "conversation_id") {
        return Ok(());
    }

    let indexes: Vec<usize> = columns
        .iter()
        .map(|col| source_columns.iter().position(|s| s == col).unwrap())
        .collect();

    let quoted_table = format!("\"{}\"", table_name.replace('"', "\"\""));
    let quoted_cols = columns
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (1..=columns.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");

    if is_fts {
        let target_has_rows: bool = target
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {quoted_table} WHERE conversation_id = ?1)"),
                [conversation_id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if target_has_rows {
            if overwrite {
                target.execute(
                    &format!("DELETE FROM {quoted_table} WHERE conversation_id = ?1"),
                    [conversation_id],
                )?;
            } else {
                return Ok(());
            }
        }
        let insert_sql =
            format!("INSERT INTO {quoted_table} ({quoted_cols}) VALUES ({placeholders})");
        for row_vals in fetched_rows {
            let projected: Vec<Value> = indexes.iter().map(|&idx| row_vals[idx].clone()).collect();
            target.execute(&insert_sql, rusqlite::params_from_iter(projected))?;
        }
    } else {
        let verb = if overwrite {
            "INSERT OR REPLACE"
        } else {
            "INSERT OR IGNORE"
        };
        let insert_sql =
            format!("{verb} INTO {quoted_table} ({quoted_cols}) VALUES ({placeholders})");
        for row_vals in fetched_rows {
            let projected: Vec<Value> = indexes.iter().map(|&idx| row_vals[idx].clone()).collect();
            target.execute(&insert_sql, rusqlite::params_from_iter(projected))?;
        }
    }

    Ok(())
}

/// Recursively copy regular files and real subdirectories from `src_agy_dir/brain/<cid>`
/// to `dst_agy_dir/brain/<cid>`, strictly skipping all leaf symlinks and refusing symlinked
/// `brain/` parent directories.
fn copy_brain_dir(
    src_agy_dir: &Path,
    dst_agy_dir: &Path,
    cid: &str,
    overwrite: bool,
) -> Result<usize> {
    let src_brain_root = src_agy_dir.join("brain");
    reject_if_symlink(&src_brain_root)?;
    let dst_brain_root = dst_agy_dir.join("brain");
    reject_if_symlink(&dst_brain_root)?;

    let src_brain = src_brain_root.join(cid);
    if !is_real_non_symlink_dir(&src_brain) {
        return Ok(0);
    }
    ensure_private_dir(&dst_brain_root)?;
    let dst_brain = dst_brain_root.join(cid);
    remove_if_symlink(&dst_brain)?;
    ensure_private_dir(&dst_brain)?;

    let mut copied = 0usize;
    let mut stack = vec![(src_brain, dst_brain)];

    while let Some((src_dir, dst_dir)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&src_dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for src_path in children {
            let Ok(meta) = fs::symlink_metadata(&src_path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(name) = src_path.file_name() else {
                continue;
            };
            let dst_path = dst_dir.join(name);
            if meta.is_dir() {
                remove_if_symlink(&dst_path)?;
                ensure_private_dir(&dst_path)?;
                stack.push((src_path, dst_path));
            } else if meta.is_file() {
                let dst_is_symlink = fs::symlink_metadata(&dst_path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if overwrite || dst_is_symlink || !dst_path.exists() {
                    copy_file_private(&src_path, &dst_path)?;
                    copied += 1;
                }
            }
        }
    }

    Ok(copied)
}

fn copy_annotations_file(
    src_agy_dir: &Path,
    dst_agy_dir: &Path,
    cid: &str,
    overwrite: bool,
) -> Result<bool> {
    let src_ann_dir = src_agy_dir.join("annotations");
    reject_if_symlink(&src_ann_dir)?;
    let dst_ann_dir = dst_agy_dir.join("annotations");
    reject_if_symlink(&dst_ann_dir)?;

    let src_ann = src_ann_dir.join(format!("{cid}.pbtxt"));
    if !is_regular_non_symlink_file(&src_ann) {
        return Ok(false);
    }
    ensure_private_dir(&dst_ann_dir)?;
    let dst_ann = dst_ann_dir.join(format!("{cid}.pbtxt"));
    let dst_is_symlink = fs::symlink_metadata(&dst_ann)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if overwrite || dst_is_symlink || !dst_ann.exists() {
        copy_file_private(&src_ann, &dst_ann)?;
        return Ok(true);
    }
    Ok(false)
}

/// Import a single conversation's allowlisted data into `target_account_id`'s isolated profile.
///
/// Resolution order when `source_account_id` is `None`:
/// 1. Target profile first (returns `already_present: true` if `!overwrite` and valid DB exists).
/// 2. Other isolated account profiles in deterministic sorted ID order.
/// 3. External host storage (`~/.gemini/antigravity-cli/`).
///
/// Allowlist ONLY:
/// 1. `conversations/<cid>.db` (WAL-safe `rusqlite::backup::Backup` normalized to `DELETE` mode, mode `0600`)
/// 2. `conversation_summaries.db` rows for `<cid>` (`conversation_summaries`,
///    `conversations_fts` if present, `conversation_parents` if present, mode `0600`)
/// 3. `brain/<cid>/` (regular files `0600` & real subdirs `0700`, skipping all symlinks)
/// 4. `annotations/<cid>.pbtxt` (regular file `0600`, skipping symlinks)
///
/// NEVER reads, copies, or symlinks credentials, tokens, caches, settings, or logs.
/// NEVER creates cross-profile symlinks or traverses symlinked intermediate directories.
pub fn import_conversation_to_profile(
    target_account_id: &Id,
    conversation_id: &str,
    source_account_id: Option<&Id>,
    host_gemini_override: Option<&Path>,
    profiles_base_override: Option<&Path>,
    overwrite: bool,
) -> Result<ImportConversationResult> {
    let cid = conversation_id.trim();
    if !crate::agy_launch::is_valid_conversation_id(cid) {
        bail!("ValidationError: invalid conversation id: {conversation_id}");
    }

    let target_profile_dir = resolve_profile_dir(target_account_id, profiles_base_override)?;
    let target_gemini_dir = target_profile_dir.join(".gemini");
    let target_agy_dir = target_gemini_dir.join("antigravity-cli");
    let target_conv_dir = target_agy_dir.join("conversations");
    let target_db = target_conv_dir.join(format!("{cid}.db"));

    reject_if_symlink(&target_profile_dir)?;
    reject_if_symlink(&target_gemini_dir)?;
    reject_if_symlink(&target_agy_dir)?;
    reject_if_symlink(&target_conv_dir)?;
    reject_if_symlink(&target_agy_dir.join("brain"))?;
    reject_if_symlink(&target_agy_dir.join("annotations"))?;

    let host_base = host_gemini_override
        .map(PathBuf::from)
        .unwrap_or_else(default_host_gemini_dir);
    let prof_base = profiles_base_override
        .map(PathBuf::from)
        .unwrap_or_else(crate::agy_auth::profiles_dir);

    let (src_agy_dir, resolved_source_id, source_is_external) = if let Some(src_id) =
        source_account_id
    {
        validate_account_id(src_id)?;
        if src_id == target_account_id {
            if is_regular_non_symlink_file(&target_db)
                && validate_conversation_db(&target_db).is_ok()
            {
                return Ok(ImportConversationResult {
                    conversation_id: cid.to_string(),
                    target_account_id: target_account_id.clone(),
                    source_account_id: Some(src_id.clone()),
                    source_is_external: false,
                    already_present: true,
                    copied_brain_files: 0,
                    copied_annotations: false,
                });
            }
            bail!(
                "Conversation '{}' not found in account profile '{}'",
                cid,
                src_id.0
            );
        }

        let src_profile = resolve_profile_dir(src_id, profiles_base_override)?;
        let src_gemini = src_profile.join(".gemini");
        let src_agy = src_gemini.join("antigravity-cli");
        let src_conv_dir = src_agy.join("conversations");
        reject_if_symlink(&src_profile)?;
        reject_if_symlink(&src_gemini)?;
        reject_if_symlink(&src_agy)?;
        reject_if_symlink(&src_conv_dir)?;

        let src_db = src_conv_dir.join(format!("{cid}.db"));
        if !is_regular_non_symlink_file(&src_db) || validate_conversation_db(&src_db).is_err() {
            bail!(
                "Conversation '{}' not found in source account profile '{}'",
                cid,
                src_id.0
            );
        }

        if !overwrite
            && is_regular_non_symlink_file(&target_db)
            && validate_conversation_db(&target_db).is_ok()
        {
            return Ok(ImportConversationResult {
                conversation_id: cid.to_string(),
                target_account_id: target_account_id.clone(),
                source_account_id: Some(src_id.clone()),
                source_is_external: false,
                already_present: true,
                copied_brain_files: 0,
                copied_annotations: false,
            });
        }

        (src_agy, Some(src_id.clone()), false)
    } else {
        // Auto-resolve: target profile first
        if !overwrite
            && is_regular_non_symlink_file(&target_db)
            && validate_conversation_db(&target_db).is_ok()
        {
            return Ok(ImportConversationResult {
                conversation_id: cid.to_string(),
                target_account_id: target_account_id.clone(),
                source_account_id: Some(target_account_id.clone()),
                source_is_external: false,
                already_present: true,
                copied_brain_files: 0,
                copied_annotations: false,
            });
        }

        // Next search other profiles in profiles_base (aligned with discover_all_conversations
        // and read_conversation_history: profiles take priority over external host storage)
        let mut found = None;
        for (other_id, other_prof) in sorted_profile_dirs(&prof_base) {
            if other_id == *target_account_id {
                continue;
            }
            let candidate_gemini = other_prof.join(".gemini");
            let candidate_agy = candidate_gemini.join("antigravity-cli");
            let candidate_conv_dir = candidate_agy.join("conversations");
            if !is_real_non_symlink_dir(&candidate_gemini)
                || !is_real_non_symlink_dir(&candidate_agy)
                || !is_real_non_symlink_dir(&candidate_conv_dir)
            {
                continue;
            }
            let candidate_db = candidate_conv_dir.join(format!("{cid}.db"));
            if is_regular_non_symlink_file(&candidate_db)
                && validate_conversation_db(&candidate_db).is_ok()
            {
                found = Some((candidate_agy, Some(other_id), false));
                break;
            }
        }

        if let Some(hit) = found {
            hit
        } else {
            // Fall back to external host storage
            let host_agy = host_base.join("antigravity-cli");
            let host_conv_dir = host_agy.join("conversations");
            reject_if_symlink(&host_agy)?;
            reject_if_symlink(&host_conv_dir)?;
            let host_db = host_conv_dir.join(format!("{cid}.db"));
            if is_regular_non_symlink_file(&host_db) && validate_conversation_db(&host_db).is_ok() {
                (host_agy, None, true)
            } else {
                bail!(
                    "Conversation '{}' not found in host or profile Antigravity storage",
                    cid
                );
            }
        }
    };

    ensure_private_dir(&target_profile_dir)?;
    ensure_private_dir(&target_gemini_dir)?;
    ensure_private_dir(&target_agy_dir)?;
    ensure_private_dir(&target_conv_dir)?;

    let src_db = src_agy_dir.join("conversations").join(format!("{cid}.db"));
    backup_sqlite_db_private(&src_db, &target_db, cid)?;

    sync_conversation_summary_allowlisted(
        &src_agy_dir.join("conversation_summaries.db"),
        &target_agy_dir.join("conversation_summaries.db"),
        cid,
        overwrite,
    )?;

    let copied_brain_files = copy_brain_dir(&src_agy_dir, &target_agy_dir, cid, overwrite)?;

    let copied_annotations = copy_annotations_file(&src_agy_dir, &target_agy_dir, cid, overwrite)?;

    Ok(ImportConversationResult {
        conversation_id: cid.to_string(),
        target_account_id: target_account_id.clone(),
        source_account_id: resolved_source_id,
        source_is_external,
        already_present: false,
        copied_brain_files,
        copied_annotations,
    })
}

/// Read-only conversation history reader.
///
/// Reads metadata from `conversation_summaries` and turns from `conversations_fts`,
/// falling back to symlink-checked `brain/<cid>` JSONL transcript parsing when FTS has no
/// non-empty turns. When `limit` is `Some(n)`, keeps up to the most recent `n` turns in
/// chronological order (`Some(0)` returns an empty turn list).
pub fn read_conversation_history(
    conversation_id: &str,
    source_account_id: Option<&Id>,
    host_gemini_override: Option<&Path>,
    profiles_base_override: Option<&Path>,
    limit: Option<usize>,
) -> Result<ConversationHistory> {
    let cid = conversation_id.trim();
    if !crate::agy_launch::is_valid_conversation_id(cid) {
        bail!("ValidationError: invalid conversation id: {conversation_id}");
    }

    let host_base = host_gemini_override
        .map(PathBuf::from)
        .unwrap_or_else(default_host_gemini_dir);
    let prof_base = profiles_base_override
        .map(PathBuf::from)
        .unwrap_or_else(crate::agy_auth::profiles_dir);

    let (src_agy_dir, resolved_source_id, is_external) = if let Some(src_id) = source_account_id {
        let prof = resolve_profile_dir(src_id, profiles_base_override)?;
        let gemini_dir = prof.join(".gemini");
        let agy_dir = gemini_dir.join("antigravity-cli");
        let conv_dir = agy_dir.join("conversations");
        reject_if_symlink(&prof)?;
        reject_if_symlink(&gemini_dir)?;
        reject_if_symlink(&agy_dir)?;
        reject_if_symlink(&conv_dir)?;
        let conv_db = conv_dir.join(format!("{cid}.db"));
        if !is_regular_non_symlink_file(&conv_db) || validate_conversation_db(&conv_db).is_err() {
            bail!(
                "Conversation '{}' not found in account profile '{}'",
                cid,
                src_id.0
            );
        }
        (agy_dir, Some(src_id.clone()), false)
    } else {
        let mut found = None;
        for (aid, prof) in sorted_profile_dirs(&prof_base) {
            let gemini_dir = prof.join(".gemini");
            let agy_dir = gemini_dir.join("antigravity-cli");
            let conv_dir = agy_dir.join("conversations");
            if !is_real_non_symlink_dir(&gemini_dir)
                || !is_real_non_symlink_dir(&agy_dir)
                || !is_real_non_symlink_dir(&conv_dir)
            {
                continue;
            }
            let conv_db = conv_dir.join(format!("{cid}.db"));
            if is_regular_non_symlink_file(&conv_db) && validate_conversation_db(&conv_db).is_ok() {
                found = Some((agy_dir, Some(aid), false));
                break;
            }
        }
        if let Some(hit) = found {
            hit
        } else {
            let host_agy = host_base.join("antigravity-cli");
            let host_conv = host_agy.join("conversations");
            reject_if_symlink(&host_agy)?;
            reject_if_symlink(&host_conv)?;
            let host_db = host_conv.join(format!("{cid}.db"));
            if is_regular_non_symlink_file(&host_db) && validate_conversation_db(&host_db).is_ok() {
                (host_agy, None, true)
            } else {
                bail!("Conversation '{}' not found", cid);
            }
        }
    };

    let mut title = String::new();
    let mut preview = String::new();
    let mut step_count = 0u32;
    let mut last_modified_time = String::new();
    let mut workspace_path = None;
    let mut turns = Vec::new();

    let summaries_db = src_agy_dir.join("conversation_summaries.db");
    if is_regular_non_symlink_file(&summaries_db) {
        let conn = Connection::open_with_flags(
            &summaries_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("Opening read-only summaries DB {}", summaries_db.display()))?;

        let has_summaries: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_summaries')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if has_summaries {
            if let Ok(meta) = conn.query_row(
                "SELECT title, preview, step_count, last_modified_time, workspace_uris
                 FROM conversation_summaries WHERE conversation_id = ?1",
                [cid],
                |row| {
                    let t: String = row.get(0).unwrap_or_default();
                    let p: String = row.get(1).unwrap_or_default();
                    let s: u32 = row.get(2).unwrap_or(0);
                    let l: String = row.get(3).unwrap_or_default();
                    let w: String = row.get(4).unwrap_or_default();
                    Ok((t, p, s, l, w))
                },
            ) {
                title = meta.0;
                preview = meta.1;
                step_count = meta.2;
                last_modified_time = meta.3;
                if let Ok(uris) = serde_json::from_str::<Vec<String>>(&meta.4) {
                    for u in uris {
                        if let Some(p) = parse_workspace_uri(&u) {
                            workspace_path = Some(p.to_string_lossy().to_string());
                            break;
                        }
                    }
                }
            }
        }

        let has_fts: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversations_fts')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if has_fts {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT chunk_index, user_body, agent_body, chunk_first_step, chunk_last_step
                 FROM conversations_fts
                 WHERE conversation_id = ?1
                   AND (chunk_index >= 0 OR length(trim(user_body)) > 0 OR length(trim(agent_body)) > 0)
                 ORDER BY chunk_index ASC",
            ) {
                if let Ok(rows) = stmt.query_map([cid], |row| {
                    let chunk_index: i64 = row.get(0).unwrap_or(0);
                    let user_body: String = row.get(1).unwrap_or_default();
                    let agent_body: String = row.get(2).unwrap_or_default();
                    let first_step: Option<i64> = row.get(3).ok().flatten();
                    let last_step: Option<i64> = row.get(4).ok().flatten();
                    Ok(ConversationTurn {
                        chunk_index,
                        user_body,
                        agent_body,
                        first_step,
                        last_step,
                    })
                }) {
                    for turn in rows.flatten() {
                        if !turn.user_body.trim().is_empty() || !turn.agent_body.trim().is_empty() {
                            turns.push(turn);
                        }
                    }
                }
            }
        }
    }

    if turns.is_empty() {
        turns = read_brain_transcript_turns(&src_agy_dir, cid);
    }

    if let Some(max_turns) = limit {
        if max_turns == 0 {
            turns.clear();
        } else if turns.len() > max_turns {
            let skip = turns.len() - max_turns;
            turns.drain(..skip);
        }
    }

    Ok(ConversationHistory {
        conversation_id: cid.to_string(),
        title,
        preview,
        step_count,
        last_modified_time,
        workspace_path,
        source_account_id: resolved_source_id,
        source_account_label: None,
        is_external,
        turns,
    })
}

fn read_brain_transcript_turns(agy_dir: &Path, cid: &str) -> Vec<ConversationTurn> {
    let brain_root = agy_dir.join("brain");
    let brain_dir = brain_root.join(cid);
    let sys_dir = brain_dir.join(".system_generated");
    let logs_dir = sys_dir.join("logs");
    if !is_real_non_symlink_dir(&brain_root)
        || !is_real_non_symlink_dir(&brain_dir)
        || !is_real_non_symlink_dir(&sys_dir)
        || !is_real_non_symlink_dir(&logs_dir)
    {
        return Vec::new();
    }

    let mut files = Vec::new();
    let transcript = logs_dir.join("transcript.jsonl");
    let transcript_full = logs_dir.join("transcript_full.jsonl");
    if is_regular_non_symlink_file(&transcript) {
        files.push(transcript);
    } else if is_regular_non_symlink_file(&transcript_full) {
        files.push(transcript_full);
    } else {
        let chunks_dir = logs_dir.join("chunks");
        let tx_chunks_dir = chunks_dir.join("transcript");
        if is_real_non_symlink_dir(&chunks_dir) && is_real_non_symlink_dir(&tx_chunks_dir) {
            if let Ok(entries) = fs::read_dir(&tx_chunks_dir) {
                let mut chunk_files: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension().and_then(|s| s.to_str()) == Some("jsonl")
                            && is_regular_non_symlink_file(p)
                    })
                    .collect();
                chunk_files.sort();
                files = chunk_files;
            }
        }
    }

    if files.is_empty() {
        return Vec::new();
    }

    const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
    const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

    let mut total_bytes = 0usize;
    let mut turns = Vec::new();
    let mut current: Option<ConversationTurn> = None;

    for file_path in files {
        let Ok(file) = fs::File::open(&file_path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();

        loop {
            if total_bytes >= MAX_TOTAL_BYTES {
                break;
            }
            buf.clear();
            let Ok(n) = reader
                .by_ref()
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut buf)
            else {
                break;
            };
            if n == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(n);
            if buf.len() > MAX_LINE_BYTES {
                // Skip oversized line safely by draining until the next newline
                let mut discard = Vec::new();
                while buf.last() != Some(&b'\n') {
                    discard.clear();
                    let Ok(extra) = reader
                        .by_ref()
                        .take(MAX_LINE_BYTES as u64)
                        .read_until(b'\n', &mut discard)
                    else {
                        break;
                    };
                    if extra == 0 {
                        break;
                    }
                    total_bytes = total_bytes.saturating_add(extra);
                    if total_bytes >= MAX_TOTAL_BYTES || discard.last() == Some(&b'\n') {
                        break;
                    }
                }
                continue;
            }
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(&buf) else {
                continue;
            };

            let entry_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let source = val.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let step_index = val.get("step_index").and_then(|v| v.as_i64());
            let content = val.get("content").and_then(|v| v.as_str()).unwrap_or("");

            if content.trim().is_empty() {
                continue;
            }

            let is_user = entry_type == "USER_INPUT" || matches!(source, "USER_EXPLICIT" | "USER");
            let is_agent =
                entry_type == "PLANNER_RESPONSE" || (source == "MODEL" && entry_type != "GENERIC");

            if is_user {
                let cleaned = clean_user_transcript_content(content);
                if cleaned.is_empty() {
                    continue;
                }
                if let Some(prev) = current.take() {
                    turns.push(prev);
                }
                current = Some(ConversationTurn {
                    chunk_index: 0,
                    user_body: cleaned,
                    agent_body: String::new(),
                    first_step: step_index,
                    last_step: step_index,
                });
            } else if is_agent {
                let cleaned = content.trim();
                if cleaned.is_empty() {
                    continue;
                }
                if let Some(ref mut turn) = current {
                    if !turn.agent_body.is_empty() {
                        turn.agent_body.push_str("\n\n");
                    }
                    turn.agent_body.push_str(cleaned);
                    if turn.first_step.is_none() {
                        turn.first_step = step_index;
                    }
                    if step_index.is_some() {
                        turn.last_step = step_index;
                    }
                } else {
                    current = Some(ConversationTurn {
                        chunk_index: 0,
                        user_body: String::new(),
                        agent_body: cleaned.to_string(),
                        first_step: step_index,
                        last_step: step_index,
                    });
                }
            }
        }
    }

    if let Some(last) = current.take() {
        turns.push(last);
    }

    for (idx, turn) in turns.iter_mut().enumerate() {
        turn.chunk_index = idx as i64;
    }

    turns
}

fn clean_user_transcript_content(raw: &str) -> String {
    if let Some(start_idx) = raw.find("<USER_REQUEST>") {
        let after_start = &raw[start_idx + "<USER_REQUEST>".len()..];
        if let Some(end_idx) = after_start.find("</USER_REQUEST>") {
            return after_start[..end_idx].trim().to_string();
        }
    }
    let mut cleaned = raw.to_string();
    for tag in ["ADDITIONAL_METADATA", "USER_SETTINGS_CHANGE"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(start) = cleaned.find(&open) {
            if let Some(rel_end) = cleaned[start..].find(&close) {
                cleaned.replace_range(start..start + rel_end + close.len(), "");
            } else {
                cleaned.truncate(start);
                break;
            }
        }
    }
    cleaned.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_workspace_uri_handles_windows_drive_paths() {
        assert_eq!(
            parse_workspace_uri_str("file:///C:/Users/test/repo", true).as_deref(),
            Some("C:/Users/test/repo")
        );
        assert_eq!(
            parse_workspace_uri_str("file:///C%3A/Users/my%20repo", true).as_deref(),
            Some("C:/Users/my repo")
        );
        assert_eq!(
            parse_workspace_uri_str("file:///d:/", true).as_deref(),
            Some("d:/")
        );
        // Unix-style paths keep their leading slash even when Windows drive stripping is enabled.
        assert_eq!(
            parse_workspace_uri_str("file:///home/user/repo", true).as_deref(),
            Some("/home/user/repo")
        );
        #[cfg(unix)]
        assert_eq!(
            parse_workspace_uri("file:///home/user/repo"),
            Some(PathBuf::from("/home/user/repo"))
        );
        #[cfg(windows)]
        assert_eq!(
            parse_workspace_uri("file:///C:/Users/test/repo"),
            Some(PathBuf::from("C:/Users/test/repo"))
        );
    }

    #[test]
    fn read_conversations_handles_uri_special_chars_and_discover_skips_corrupt_profile() {
        let dir = tempfile::tempdir().unwrap();
        let prof_dir = dir.path().join("profiles");

        // Profile 1 has a corrupt SQLite DB
        let p_bad = prof_dir
            .join("acct-bad")
            .join(".gemini")
            .join("antigravity-cli");
        std::fs::create_dir_all(&p_bad).unwrap();
        std::fs::write(
            p_bad.join("conversation_summaries.db"),
            b"not a sqlite file",
        )
        .unwrap();

        // Profile 2 has a valid DB
        let p_good = prof_dir
            .join("acct-good")
            .join(".gemini")
            .join("antigravity-cli");
        let conv_dir = p_good.join("conversations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        let good_db = p_good.join("conversation_summaries.db");
        {
            let conn = Connection::open(&good_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    step_count INTEGER,
                    last_modified_time TEXT,
                    workspace_uris TEXT
                );
                INSERT INTO conversation_summaries VALUES ('c1', 'T1', 'P1', 1, '2026-01-01T00:00:00Z', '[]');",
            )
            .unwrap();
        }
        std::fs::copy(&good_db, conv_dir.join("c1.db")).unwrap();

        let convos = discover_profile_conversations(Some(&prof_dir)).unwrap();
        assert_eq!(convos.len(), 1);
        assert_eq!(convos[0].conversation_id, "c1");

        // Direct DB path containing URI-reserved special characters must also open cleanly.
        // (`?` is disallowed in Windows filenames, so test space + `#` across all OSes.)
        let special_name = if cfg!(windows) {
            "dir with#chars"
        } else {
            "dir?with#chars"
        };
        let special_dir = dir.path().join(special_name);
        std::fs::create_dir_all(&special_dir).unwrap();
        let special_db = special_dir.join("summaries.db");
        std::fs::copy(&good_db, &special_db).unwrap();
        std::fs::copy(&good_db, special_dir.join("c1.db")).unwrap();
        let direct = read_conversations_from_db(&special_db, &special_dir, false, None).unwrap();
        assert_eq!(direct.len(), 1);
    }
}
