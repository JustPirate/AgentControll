//! Reusable Session Presets (`v1.1.0` F10).
//!
//! Stores named session templates in `config_dir().join("presets.json")`
//! with atomic writes and owner-only (`0o600` on Unix) permissions.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::agy_launch::{AgyExecutionMode, AgyPermissionMode};
use crate::platform::paths::{
    config_dir, open_private_create_new, set_private_dir, set_private_file,
};
use crate::sandbox::{SandboxBackend, SandboxPolicy};
use crate::types::Id;

fn default_agent_type() -> String {
    "agy".to_string()
}

/// Reusable session configuration template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionPreset {
    pub id: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_agent_type")]
    pub agent_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub execution_mode: AgyExecutionMode,
    #[serde(default)]
    pub permission_mode: AgyPermissionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_task: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_ids: Vec<Id>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Default for SessionPreset {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            id: Id::new(),
            name: String::new(),
            description: None,
            agent_type: default_agent_type(),
            account: None,
            account_tags: Vec::new(),
            project: None,
            working_dir: None,
            model: None,
            execution_mode: AgyExecutionMode::Default,
            permission_mode: AgyPermissionMode::Normal,
            sandbox: None,
            system_instructions: None,
            default_task: None,
            policy_ids: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }
}

impl SessionPreset {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Normalize and validate preset fields.
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            bail!("ValidationError: preset name cannot be empty");
        }
        if self.name.chars().any(|c| c.is_control()) {
            bail!("ValidationError: preset name cannot contain control characters");
        }

        let agent = self.agent_type.trim().to_string();
        self.agent_type = if agent.is_empty() {
            default_agent_type()
        } else {
            agent
        };

        self.description = normalize_opt_string(self.description.take());
        self.account = normalize_opt_string(self.account.take());
        self.project = normalize_opt_string(self.project.take());
        self.working_dir = normalize_opt_string(self.working_dir.take());
        self.model = normalize_opt_string(self.model.take());
        self.system_instructions = normalize_opt_string(self.system_instructions.take());
        self.default_task = normalize_opt_string(self.default_task.take());
        self.account_tags = self
            .account_tags
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();

        if let Some(ref m) = self.model {
            if m.starts_with('-')
                || m.len() > 128
                || !m
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
            {
                bail!("ValidationError: invalid model id '{m}'");
            }
        }

        Ok(())
    }

    /// Compose a final task description by resolving `task_override` (falling back to
    /// `default_task`) and prepending `system_instructions` if present.
    pub fn compose_task_description(&self, task_override: Option<&str>) -> String {
        compose_task_description(
            self.system_instructions.as_deref(),
            task_override,
            self.default_task.as_deref(),
        )
    }
}

fn normalize_opt_string(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Compose a task description from optional `system_instructions`, an explicit
/// `task_override`, and an optional `default_task`.
pub fn compose_task_description(
    system_instructions: Option<&str>,
    task_override: Option<&str>,
    default_task: Option<&str>,
) -> String {
    let explicit = task_override.map(str::trim).filter(|s| !s.is_empty());
    let base = explicit.or_else(|| default_task.map(str::trim).filter(|s| !s.is_empty()));
    let sys = system_instructions.map(str::trim).filter(|s| !s.is_empty());

    match (sys, base) {
        (Some(s), Some(b)) => format!("{s}\n\n{b}"),
        (Some(s), None) => s.to_string(),
        (None, Some(b)) => b.to_string(),
        (None, None) => String::new(),
    }
}

/// JSON file store for `SessionPreset` entries.
#[derive(Debug, Clone)]
pub struct PresetStore {
    path: PathBuf,
    presets: Vec<SessionPreset>,
}

impl PresetStore {
    /// Default path: `<config_dir>/presets.json`.
    pub fn default_path() -> PathBuf {
        config_dir().join("presets.json")
    }

    /// Open a `PresetStore` at `path`. If the file does not exist, starts empty.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let presets = if path.exists() {
            Self::read_file(&path)?
        } else {
            Vec::new()
        };
        Ok(Self { path, presets })
    }

    /// Open a `PresetStore` at `path`, seeding `starter_presets()` in memory when
    /// the file does not yet exist on disk.
    pub fn open_with_starters(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let presets = if path.exists() {
            Self::read_file(&path)?
        } else {
            Self::starter_presets()
        };
        Ok(Self { path, presets })
    }

    /// Load the default preset store (`config_dir().join("presets.json")`),
    /// falling back to `starter_presets()` if the file does not exist yet.
    pub fn load_default() -> Result<Self> {
        Self::open_with_starters(Self::default_path())
    }

    fn read_file(path: &Path) -> Result<Vec<SessionPreset>> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading presets file: {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut presets: Vec<SessionPreset> = serde_json::from_str(&text)
            .with_context(|| format!("parsing presets file: {}", path.display()))?;
        for p in &mut presets {
            p.name = p.name.trim().to_string();
        }
        Ok(presets)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Built-in starter presets for first-time users and onboarding (`ac init`).
    pub fn starter_presets() -> Vec<SessionPreset> {
        let now = Utc::now();
        vec![
            SessionPreset {
                id: Id::from("starter-safe-review"),
                name: "safe-review".into(),
                description: Some(
                    "Read-only plan and code review session inside a network-isolated sandbox"
                        .into(),
                ),
                agent_type: "agy".into(),
                account: None,
                account_tags: Vec::new(),
                project: None,
                working_dir: None,
                model: None,
                execution_mode: AgyExecutionMode::Plan,
                permission_mode: AgyPermissionMode::Normal,
                sandbox: Some(SandboxPolicy {
                    enabled: true,
                    backend: SandboxBackend::Auto,
                    strict: false,
                    allow_network: false,
                    ..Default::default()
                }),
                system_instructions: Some(
                    "Review only: inspect code and report findings without modifying files.".into(),
                ),
                default_task: Some("Review recent changes and report findings".into()),
                policy_ids: Vec::new(),
                created_at: now,
                updated_at: now,
            },
            SessionPreset {
                id: Id::from("starter-claude-sandboxed"),
                name: "claude-sandboxed".into(),
                description: Some(
                    "Claude Code session isolated inside kernel filesystem sandbox".into(),
                ),
                agent_type: "claude".into(),
                account: None,
                account_tags: Vec::new(),
                project: None,
                working_dir: None,
                model: None,
                execution_mode: AgyExecutionMode::Default,
                permission_mode: AgyPermissionMode::Normal,
                sandbox: Some(SandboxPolicy {
                    enabled: true,
                    backend: SandboxBackend::Auto,
                    strict: false,
                    allow_network: true,
                    ..Default::default()
                }),
                system_instructions: Some(
                    "Work strictly within the assigned workspace directory.".into(),
                ),
                default_task: None,
                policy_ids: Vec::new(),
                created_at: now,
                updated_at: now,
            },
            SessionPreset {
                id: Id::from("starter-agy-accept-edits"),
                name: "agy-accept-edits".into(),
                description: Some(
                    "Antigravity session auto-approving file edits while prompting for commands"
                        .into(),
                ),
                agent_type: "agy".into(),
                account: None,
                account_tags: Vec::new(),
                project: None,
                working_dir: None,
                model: None,
                execution_mode: AgyExecutionMode::AcceptEdits,
                permission_mode: AgyPermissionMode::Normal,
                sandbox: Some(SandboxPolicy {
                    enabled: true,
                    backend: SandboxBackend::Auto,
                    strict: false,
                    allow_network: true,
                    ..Default::default()
                }),
                system_instructions: None,
                default_task: None,
                policy_ids: Vec::new(),
                created_at: now,
                updated_at: now,
            },
        ]
    }

    /// Seed any missing starter presets (case-insensitive by name) and persist if changed.
    /// Returns the number of newly added presets.
    pub fn seed_starters(&mut self) -> Result<usize> {
        let mut added = 0;
        for starter in Self::starter_presets() {
            if !self
                .presets
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(&starter.name))
            {
                self.presets.push(starter);
                added += 1;
            }
        }
        if added > 0 || !self.path.exists() {
            self.save()?;
        }
        Ok(added)
    }

    /// List all stored presets.
    pub fn list(&self) -> &[SessionPreset] {
        &self.presets
    }

    /// Look up a preset by exact `id` or case-insensitive `name`.
    pub fn get(&self, name_or_id: &str) -> Option<&SessionPreset> {
        let needle = name_or_id.trim();
        if needle.is_empty() {
            return None;
        }
        self.presets.iter().find(|p| p.id.0 == needle).or_else(|| {
            self.presets
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(needle))
        })
    }

    /// Create a new preset, rejecting duplicate names (case-insensitively).
    pub fn create(&mut self, mut preset: SessionPreset) -> Result<SessionPreset> {
        preset.normalize_and_validate()?;
        if self
            .presets
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(&preset.name))
        {
            bail!("AlreadyExists: preset '{}' already exists", preset.name);
        }
        if self.presets.iter().any(|p| p.id == preset.id) {
            preset.id = Id::new();
        }
        let now = Utc::now();
        preset.created_at = now;
        preset.updated_at = now;
        self.presets.push(preset.clone());
        self.save()?;
        Ok(preset)
    }

    /// Insert or update a preset.
    ///
    /// Matches an existing entry by `preset.id`, or (when `match_by_name` is true)
    /// by case-insensitive `preset.name`. Rejects name collisions with other entries.
    pub fn upsert(
        &mut self,
        mut preset: SessionPreset,
        match_by_name: bool,
    ) -> Result<SessionPreset> {
        preset.normalize_and_validate()?;

        let existing_idx = self
            .presets
            .iter()
            .position(|p| p.id == preset.id)
            .or_else(|| {
                if match_by_name {
                    self.presets
                        .iter()
                        .position(|p| p.name.eq_ignore_ascii_case(&preset.name))
                } else {
                    None
                }
            });

        if let Some(idx) = existing_idx {
            let target_id = self.presets[idx].id.clone();
            if self
                .presets
                .iter()
                .enumerate()
                .any(|(i, p)| i != idx && p.name.eq_ignore_ascii_case(&preset.name))
            {
                bail!(
                    "ValidationError: another preset already uses name '{}'",
                    preset.name
                );
            }
            preset.id = target_id;
            preset.created_at = self.presets[idx].created_at;
            preset.updated_at = Utc::now();
            self.presets[idx] = preset.clone();
        } else {
            if self
                .presets
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(&preset.name))
            {
                bail!("ValidationError: preset '{}' already exists", preset.name);
            }
            let now = Utc::now();
            preset.created_at = now;
            preset.updated_at = now;
            self.presets.push(preset.clone());
        }

        self.save()?;
        Ok(preset)
    }

    /// Remove a preset by exact `id` or case-insensitive `name`.
    pub fn remove(&mut self, name_or_id: &str) -> Result<SessionPreset> {
        let needle = name_or_id.trim();
        let idx = self
            .presets
            .iter()
            .position(|p| p.id.0 == needle)
            .or_else(|| {
                self.presets
                    .iter()
                    .position(|p| p.name.eq_ignore_ascii_case(needle))
            })
            .ok_or_else(|| anyhow::anyhow!("NotFound: preset '{}' not found", name_or_id))?;
        let removed = self.presets.remove(idx);
        self.save()?;
        Ok(removed)
    }

    /// Persist presets atomically (`temp` + `rename`) with `0o600` permissions on Unix.
    pub fn save(&self) -> Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Invalid presets path: {}", self.path.display()))?;
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating preset directory {}", parent.display()))?;
            let _ = set_private_dir(parent);
        }

        let json = serde_json::to_string_pretty(&self.presets)?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            self.path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("presets.json"),
            Ulid::new()
        );
        let tmp_path = parent.join(tmp_name);

        let write_res = (|| -> Result<()> {
            let mut f = open_private_create_new(&tmp_path)
                .with_context(|| format!("creating temp preset file {}", tmp_path.display()))?;
            f.write_all(json.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            drop(f);
            set_private_file(&tmp_path)?;
            fs::rename(&tmp_path, &self.path).with_context(|| {
                format!(
                    "renaming temp preset file {} -> {}",
                    tmp_path.display(),
                    self.path.display()
                )
            })?;
            set_private_file(&self.path)?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn preset_store_crud_and_case_insensitive_uniqueness() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("presets.json");
        let mut store = PresetStore::open(&path).unwrap();
        assert!(store.list().is_empty());

        let mut p = SessionPreset::new("  Safe-Dev  ");
        p.agent_type = "claude".into();
        p.system_instructions = Some("Be careful.".into());
        p.default_task = Some("Audit src/".into());
        let created = store.create(p).unwrap();
        assert_eq!(created.name, "Safe-Dev");
        assert_eq!(
            created.compose_task_description(None),
            "Be careful.\n\nAudit src/"
        );
        assert_eq!(
            created.compose_task_description(Some("Check auth")),
            "Be careful.\n\nCheck auth"
        );

        // Case-insensitive duplicate create fails
        let dup = SessionPreset::new("safe-dev");
        assert!(store.create(dup).is_err());

        // Case-insensitive lookup works
        assert!(store.get("SAFE-DEV").is_some());
        assert!(store.get(&created.id.0).is_some());

        // Reload from disk preserves data
        let reloaded = PresetStore::open(&path).unwrap();
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.get("safe-dev").unwrap().agent_type, "claude");

        // Upsert updates existing by id
        let mut updated = created.clone();
        updated.description = Some("Updated".into());
        let saved = store.upsert(updated, false).unwrap();
        assert_eq!(saved.description.as_deref(), Some("Updated"));

        // Remove works case-insensitively
        let removed = store.remove("SAFE-DEV").unwrap();
        assert_eq!(removed.id, created.id);
        assert!(store.list().is_empty());
    }

    #[test]
    fn starter_presets_contain_expected_entries() {
        let starters = PresetStore::starter_presets();
        let names: Vec<&str> = starters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["safe-review", "claude-sandboxed", "agy-accept-edits"]
        );
        assert!(starters[0].sandbox.as_ref().unwrap().enabled);
        assert!(!starters[0].sandbox.as_ref().unwrap().allow_network);
        assert_eq!(starters[1].agent_type, "claude");
        assert_eq!(starters[2].execution_mode, AgyExecutionMode::AcceptEdits);
    }
}
