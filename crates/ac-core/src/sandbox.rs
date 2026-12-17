//! Kernel-enforced filesystem and network sandboxing (`bwrap` / Linux Landlock).
//!
//! Wraps spawned agent processes (`claude`, `agy`, `pty` / `shell`) without adding
//! external crates:
//! - Bubblewrap (`bwrap`) subprocess isolation on Linux.
//! - Linux Landlock LSM via direct `libc::syscall`:
//!   - `pre_exec` hook on `tokio::process::Command` (`claude.rs`).
//!   - `<agentcontrold> --internal-landlock-exec <base64-spec> -- <program> <args...>`
//!     on `portable_pty::CommandBuilder` (`pty.rs`), intercepted in synchronous
//!     `main()` before Tokio/SQLite/IPC startup.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};
#[cfg(target_os = "linux")]
use std::{ffi::CString, process::Stdio};

use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::process::Command as TokioCommand;
use tracing::warn;

use crate::types::{Id, SessionContext};

/// Sandbox enforcement backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    Off,
    #[default]
    Auto,
    Bubblewrap,
    Landlock,
}

/// Host kernel sandboxing policy for spawned agent processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxPolicy {
    pub enabled: bool,
    pub backend: SandboxBackend,
    pub strict: bool,
    pub allow_network: bool,
    pub extra_ro_paths: Vec<PathBuf>,
    pub extra_rw_paths: Vec<PathBuf>,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: SandboxBackend::Auto,
            strict: false,
            allow_network: true,
            extra_ro_paths: Vec::new(),
            extra_rw_paths: Vec::new(),
        }
    }
}

/// Errors returned when strict sandboxing cannot be satisfied or configured.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("Kernel sandbox unavailable: {0}")]
    Unavailable(String),
    #[error("Sandbox path/configuration error: {0}")]
    Config(String),
    #[error("Sandbox execution setup failed: {0}")]
    Execution(String),
}

/// Detected host sandboxing capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub landlock_abi: Option<i32>,
    pub bwrap_path: Option<PathBuf>,
    pub bwrap_works: bool,
    pub platform: String,
}

impl SandboxCapabilities {
    /// Probe the current host for Linux Landlock ABI version and working `bwrap`.
    pub fn detect() -> Self {
        let landlock_abi = landlock_abi_version();
        let bwrap_path = bwrap_available();
        let bwrap_works = bwrap_path.is_some();
        Self {
            landlock_abi,
            bwrap_path,
            bwrap_works,
            platform: std::env::consts::OS.to_string(),
        }
    }

    pub fn any_available(&self) -> bool {
        self.landlock_abi.is_some() || self.bwrap_works
    }
}

/// Query the Linux kernel's highest supported Landlock ABI version (1+).
pub fn landlock_abi_version() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
        let ver = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if ver >= 1 {
            Some(ver as i32)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Locate `bwrap` (`BWRAP_BIN` or `PATH`) and verify `bwrap --ro-bind / / -- true` works.
pub fn bwrap_available() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let candidate = std::env::var_os("BWRAP_BIN")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| crate::platform::paths::is_executable_file(p))
            .or_else(|| {
                crate::platform::paths::find_executable_in_path("bwrap")
                    .into_iter()
                    .next()
            })?;

        let status = std::process::Command::new(&candidate)
            .args(["--ro-bind", "/", "/", "--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;

        if status.success() {
            Some(candidate)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// ── Path Scoping ──────────────────────────────────────────────────────────────

const SYSTEM_RO_DIRS: [&str; 8] = [
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/nix",
];

const LINUX_DEV_RW_NODES: [&str; 5] = [
    "/dev/null",
    "/dev/zero",
    "/dev/tty",
    "/dev/pts",
    "/dev/ptmx",
];

const SHARED_GEMINI: [&str; 4] = [
    "settings.json",
    "trustedFolders.json",
    "config",
    "installation_id",
];

const SHARED_AGY_CLI: [&str; 6] = [
    "bin",
    "builtin",
    "settings.json",
    "keybindings.json",
    "updater",
    "installation_id",
];

/// Concrete, canonicalized filesystem scope resolved for one sandboxed session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSandboxPaths {
    pub effective_cwd: PathBuf,
    pub session_tmp_dir: PathBuf,
    pub ro_paths: Vec<PathBuf>,
    pub rw_paths: Vec<PathBuf>,
    pub dev_rw_paths: Vec<PathBuf>,
    pub env_overrides: HashMap<String, String>,
}

fn push_unique(list: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        list.push(path);
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn path_starts_with_any(candidate: &Path, prefixes: &[PathBuf]) -> bool {
    let cand_canon = canonical_or_self(candidate);
    prefixes.iter().any(|p| {
        let p_canon = canonical_or_self(p);
        candidate.starts_with(p)
            || cand_canon.starts_with(p)
            || candidate.starts_with(&p_canon)
            || cand_canon.starts_with(&p_canon)
    })
}

fn path_overlaps_any(candidate: &Path, excluded_paths: &[PathBuf]) -> bool {
    let cand_canon = canonical_or_self(candidate);
    excluded_paths.iter().any(|excluded| {
        let excl_canon = canonical_or_self(excluded);
        candidate.starts_with(excluded)
            || excluded.starts_with(candidate)
            || cand_canon.starts_with(excluded)
            || excluded.starts_with(&cand_canon)
            || candidate.starts_with(&excl_canon)
            || excl_canon.starts_with(candidate)
            || cand_canon.starts_with(&excl_canon)
            || excl_canon.starts_with(&cand_canon)
    })
}

fn is_explicitly_excluded(
    candidate: &Path,
    config_dir: &Path,
    home_dir: &Path,
    active_account_id: Option<&Id>,
) -> bool {
    let creds = config_dir.join("credentials");
    if path_overlaps_any(candidate, &[creds]) {
        return true;
    }

    let profiles = config_dir.join("profiles");
    let prof_canon = canonical_or_self(&profiles);
    let cand_canon = canonical_or_self(candidate);
    if cand_canon == prof_canon || cand_canon.starts_with(&prof_canon) {
        let allowed_profile =
            active_account_id.map(|aid| canonical_or_self(&profiles.join(&aid.0)));
        let is_in_active = allowed_profile
            .as_ref()
            .is_some_and(|ap| cand_canon == *ap || cand_canon.starts_with(ap));
        if !is_in_active {
            return true;
        }
    } else if prof_canon.starts_with(&cand_canon) {
        // Candidate is an ancestor of `profiles/` (e.g. `config_dir` or `$HOME`),
        // which would expose all account profiles.
        return true;
    }

    let sensitive_home = [
        home_dir.join(".ssh"),
        home_dir.join(".aws"),
        home_dir.join(".gnupg"),
    ];
    if path_overlaps_any(candidate, &sensitive_home) {
        return true;
    }

    // Never expose the real host Antigravity OAuth token file.
    let host_agy_token = home_dir
        .join(".gemini")
        .join("antigravity-cli")
        .join("antigravity-oauth-token");
    path_overlaps_any(candidate, &[host_agy_token])
}

/// If `<ws>/.git` is a `gitdir:` pointer file (from `WorktreePerSession`), return
/// the canonical gitdir and the parent `<repo>/.git` common directory.
fn resolve_worktree_git_dirs(ws: &Path) -> Vec<PathBuf> {
    let dot_git = ws.join(".git");
    if !dot_git.is_file() {
        return Vec::new();
    }
    let Ok(content) = fs::read_to_string(&dot_git) else {
        return Vec::new();
    };
    let Some(raw_gitdir) = content
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_prefix("gitdir:")
                .or_else(|| trimmed.strip_prefix("GITDIR:"))
                .map(str::trim)
        })
        .filter(|s| !s.is_empty())
    else {
        return Vec::new();
    };

    let gitdir_path = {
        let p = Path::new(raw_gitdir);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            ws.join(p)
        }
    };
    let mut out = Vec::new();
    if let Ok(canon_gitdir) = fs::canonicalize(&gitdir_path) {
        // Check `commondir` file (standard git worktree layout)
        let commondir_file = canon_gitdir.join("commondir");
        if let Ok(rel_common) = fs::read_to_string(&commondir_file) {
            let trimmed = rel_common.trim();
            if !trimmed.is_empty() {
                let common_path = {
                    let p = Path::new(trimmed);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        canon_gitdir.join(p)
                    }
                };
                if let Ok(canon_common) = fs::canonicalize(&common_path) {
                    out.push(canon_common);
                }
            }
        }
        // Also handle `<repo>/.git/worktrees/<name>` directly when `commondir` is absent
        if let Some(parent) = canon_gitdir.parent() {
            if parent.file_name().and_then(|n| n.to_str()) == Some("worktrees") {
                if let Some(repo_git) = parent.parent() {
                    if let Ok(canon_repo_git) = fs::canonicalize(repo_git) {
                        if !out.contains(&canon_repo_git) {
                            out.push(canon_repo_git);
                        }
                    }
                }
            }
        }
        if !out.iter().any(|p| canon_gitdir.starts_with(p)) {
            out.push(canon_gitdir);
        }
    }
    out
}

fn collect_allowlisted_targets(
    entry: &Path,
    depth: usize,
    config_dir: &Path,
    home_dir: &Path,
    active_account_id: Option<&Id>,
    ro_paths: &mut Vec<PathBuf>,
    ro_seen: &mut HashSet<PathBuf>,
) {
    if depth > 4 {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(entry) else {
        return;
    };
    if meta.file_type().is_symlink() {
        if let Ok(target) = fs::canonicalize(entry) {
            if !is_explicitly_excluded(&target, config_dir, home_dir, active_account_id) {
                push_unique(ro_paths, ro_seen, target);
            }
        }
        return;
    }
    if meta.is_dir() {
        if let Ok(rd) = fs::read_dir(entry) {
            for child in rd.flatten() {
                collect_allowlisted_targets(
                    &child.path(),
                    depth + 1,
                    config_dir,
                    home_dir,
                    active_account_id,
                    ro_paths,
                    ro_seen,
                );
            }
        }
    }
}

fn resolve_program_paths(program: &str) -> Option<(PathBuf, PathBuf)> {
    let raw = Path::new(program);
    let located = if program.contains('/') || program.contains('\\') {
        if raw.exists() {
            Some(raw.to_path_buf())
        } else {
            None
        }
    } else {
        crate::platform::paths::find_executable_in_path(program)
            .into_iter()
            .next()
    }?;
    let canon = fs::canonicalize(&located).ok()?;
    Some((located, canon))
}

impl ResolvedSandboxPaths {
    /// Resolve sandbox paths using standard platform directories.
    pub fn resolve(
        session_id: &Id,
        workspace_path: Option<&Path>,
        account_id: Option<&Id>,
        program: &str,
        policy: &SandboxPolicy,
    ) -> Result<Self, SandboxError> {
        Self::resolve_with_dirs(
            session_id,
            workspace_path,
            account_id,
            program,
            policy,
            &crate::platform::paths::config_dir(),
            &crate::platform::paths::cache_dir(),
            &crate::platform::paths::home_dir(),
        )
    }

    /// Resolve sandbox paths against explicit `config_dir`, `cache_dir`, and `home_dir`.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_with_dirs(
        session_id: &Id,
        workspace_path: Option<&Path>,
        account_id: Option<&Id>,
        program: &str,
        policy: &SandboxPolicy,
        config_dir: &Path,
        cache_dir: &Path,
        home_dir: &Path,
    ) -> Result<Self, SandboxError> {
        let sid = validate_sandbox_id("session id", session_id)?;

        let tmp_dir = cache_dir.join("sandbox-tmp").join(sid);
        fs::create_dir_all(&tmp_dir).map_err(|e| {
            SandboxError::Execution(format!(
                "failed to create sandbox temp dir {}: {e}",
                tmp_dir.display()
            ))
        })?;
        let _ = crate::platform::paths::set_private_dir(&tmp_dir);
        let session_tmp_dir = canonical_or_self(&tmp_dir);

        let mut rw_paths = Vec::new();
        let mut rw_seen = HashSet::new();
        let mut ro_paths = Vec::new();
        let mut ro_seen = HashSet::new();
        let mut dev_rw_paths = Vec::new();
        let mut dev_seen = HashSet::new();

        // 1. Workspace & worktree .git handling
        let effective_cwd = if let Some(ws) = workspace_path {
            let canon_ws = fs::canonicalize(ws).map_err(|e| {
                SandboxError::Config(format!(
                    "workspace path {} does not exist or cannot be canonicalized: {e}",
                    ws.display()
                ))
            })?;
            push_unique(&mut rw_paths, &mut rw_seen, canon_ws.clone());
            for git_dir in resolve_worktree_git_dirs(&canon_ws) {
                if !is_explicitly_excluded(&git_dir, config_dir, home_dir, account_id) {
                    push_unique(&mut rw_paths, &mut rw_seen, git_dir);
                }
            }
            canon_ws
        } else {
            session_tmp_dir.clone()
        };

        // 2. Session temporary directory (always writable)
        push_unique(&mut rw_paths, &mut rw_seen, session_tmp_dir.clone());

        // 3. Account isolated profile directory (if bound) + allowlisted shared RO targets
        if let Some(aid) = account_id {
            let id_str = validate_sandbox_id("account id", aid)?;
            let profiles_root = config_dir.join("profiles");
            let prof = profiles_root.join(id_str);
            if let Ok(meta) = fs::symlink_metadata(&prof) {
                if meta.file_type().is_symlink() {
                    return Err(SandboxError::Config(format!(
                        "Account profile directory cannot be a symlink: {}",
                        prof.display()
                    )));
                }
                let canon_profiles = canonical_or_self(&profiles_root);
                let canon_prof = canonical_or_self(&prof);
                if !canon_prof.starts_with(&canon_profiles)
                    || is_explicitly_excluded(&canon_prof, config_dir, home_dir, account_id)
                {
                    return Err(SandboxError::Config(format!(
                        "Account profile directory escaped sandbox root: {}",
                        prof.display()
                    )));
                }
                push_unique(&mut rw_paths, &mut rw_seen, canon_prof.clone());

                collect_allowlisted_targets(
                    &canon_prof.join(".gitconfig"),
                    0,
                    config_dir,
                    home_dir,
                    account_id,
                    &mut ro_paths,
                    &mut ro_seen,
                );
                let gemini = canon_prof.join(".gemini");
                for entry in SHARED_GEMINI {
                    collect_allowlisted_targets(
                        &gemini.join(entry),
                        0,
                        config_dir,
                        home_dir,
                        account_id,
                        &mut ro_paths,
                        &mut ro_seen,
                    );
                }
                let agy_cli = gemini.join("antigravity-cli");
                for entry in SHARED_AGY_CLI {
                    collect_allowlisted_targets(
                        &agy_cli.join(entry),
                        0,
                        config_dir,
                        home_dir,
                        account_id,
                        &mut ro_paths,
                        &mut ro_seen,
                    );
                }
            }
        }

        // 4. Extra user-configured writable paths
        for p in &policy.extra_rw_paths {
            if p.exists() {
                let canon = canonical_or_self(p);
                if !is_explicitly_excluded(&canon, config_dir, home_dir, account_id) {
                    push_unique(&mut rw_paths, &mut rw_seen, canon);
                }
            }
        }

        // 5. System read-only directories + /dev + /proc
        for sys in SYSTEM_RO_DIRS {
            let p = Path::new(sys);
            if p.exists() {
                push_unique(&mut ro_paths, &mut ro_seen, p.to_path_buf());
            }
        }
        for virtual_fs in ["/dev", "/proc"] {
            let p = Path::new(virtual_fs);
            if p.exists() {
                push_unique(&mut ro_paths, &mut ro_seen, p.to_path_buf());
            }
        }

        // 6. Program canonical parent dir (and parent dir of original symlink if distinct)
        if let Some((located, canon_prog)) = resolve_program_paths(program) {
            if let Some(parent) = canon_prog.parent() {
                if !is_explicitly_excluded(parent, config_dir, home_dir, account_id)
                    && !path_starts_with_any(parent, &rw_paths)
                    && !path_starts_with_any(parent, &ro_paths)
                {
                    push_unique(&mut ro_paths, &mut ro_seen, parent.to_path_buf());
                }
            }
            if located != canon_prog {
                if let Some(loc_parent) = located.parent() {
                    let canon_loc_parent = canonical_or_self(loc_parent);
                    if !is_explicitly_excluded(&canon_loc_parent, config_dir, home_dir, account_id)
                        && !path_starts_with_any(&canon_loc_parent, &rw_paths)
                        && !path_starts_with_any(&canon_loc_parent, &ro_paths)
                    {
                        push_unique(&mut ro_paths, &mut ro_seen, canon_loc_parent);
                    }
                }
            }
        }

        // 7. Extra user-configured read-only paths
        for p in &policy.extra_ro_paths {
            if p.exists() {
                let canon = canonical_or_self(p);
                if !is_explicitly_excluded(&canon, config_dir, home_dir, account_id) {
                    push_unique(&mut ro_paths, &mut ro_seen, canon);
                }
            }
        }

        // 8. Linux device nodes for PTY / stdio
        for dev in LINUX_DEV_RW_NODES {
            let p = Path::new(dev);
            if p.exists() {
                push_unique(&mut dev_rw_paths, &mut dev_seen, p.to_path_buf());
            }
        }

        let mut env_overrides = HashMap::new();
        let tmp_str = session_tmp_dir.to_string_lossy().into_owned();
        env_overrides.insert("TMPDIR".into(), tmp_str.clone());
        env_overrides.insert("TEMP".into(), tmp_str.clone());
        env_overrides.insert("TMP".into(), tmp_str);

        Ok(Self {
            effective_cwd,
            session_tmp_dir,
            ro_paths,
            rw_paths,
            dev_rw_paths,
            env_overrides,
        })
    }

    /// Build `bwrap` command-line arguments for this resolved scope.
    pub fn bwrap_args(
        &self,
        policy: &SandboxPolicy,
        program: &str,
        args: &[String],
    ) -> Vec<String> {
        let mut out = vec![
            "--die-with-parent".to_string(),
            "--unshare-pid".to_string(),
            "--proc".to_string(),
            "/proc".to_string(),
            "--dev".to_string(),
            "/dev".to_string(),
            "--tmpfs".to_string(),
            "/tmp".to_string(),
        ];

        if !policy.allow_network {
            out.push("--unshare-net".to_string());
        }

        for ro in &self.ro_paths {
            if ro == Path::new("/dev") || ro == Path::new("/proc") || ro == Path::new("/tmp") {
                continue;
            }
            let s = ro.to_string_lossy().into_owned();
            out.push("--ro-bind".to_string());
            out.push(s.clone());
            out.push(s);
        }

        for rw in &self.rw_paths {
            let s = rw.to_string_lossy().into_owned();
            out.push("--bind".to_string());
            out.push(s.clone());
            out.push(s);
        }

        out.push("--chdir".to_string());
        out.push(self.effective_cwd.to_string_lossy().into_owned());
        out.push("--".to_string());
        out.push(program.to_string());
        out.extend(args.iter().cloned());
        out
    }
}

// ── Backend Selection ─────────────────────────────────────────────────────────

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectedBackend {
    Off,
    Bubblewrap(PathBuf),
    Landlock(i32),
}

fn select_backend(
    policy: &SandboxPolicy,
    require_pty_helper: bool,
) -> Result<SelectedBackend, SandboxError> {
    if !policy.enabled || policy.backend == SandboxBackend::Off {
        return Ok(SelectedBackend::Off);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = require_pty_helper;
        if policy.strict {
            return Err(SandboxError::Unavailable(format!(
                "kernel sandboxing is only supported on Linux (current OS: {})",
                std::env::consts::OS
            )));
        }
        warn!(
            "Kernel sandboxing is unavailable on {}; continuing without kernel sandbox (strict=false)",
            std::env::consts::OS
        );
        return Ok(SelectedBackend::Off);
    }

    #[cfg(target_os = "linux")]
    {
        let caps = SandboxCapabilities::detect();
        let has_pty_helper = !require_pty_helper || resolve_agentcontrold_bin().is_some();
        select_backend_from_caps(policy, require_pty_helper, &caps, has_pty_helper)
    }
}

#[cfg(target_os = "linux")]
fn select_backend_from_caps(
    policy: &SandboxPolicy,
    _require_pty_helper: bool,
    caps: &SandboxCapabilities,
    has_pty_helper: bool,
) -> Result<SelectedBackend, SandboxError> {
    match policy.backend {
        SandboxBackend::Off => Ok(SelectedBackend::Off),
        SandboxBackend::Landlock => {
            if let Some(abi) = caps.landlock_abi {
                if has_pty_helper {
                    return Ok(SelectedBackend::Landlock(abi));
                }
                let msg = "Landlock requested for PTY session, but `agentcontrold` helper binary was not found";
                if policy.strict {
                    return Err(SandboxError::Unavailable(msg.into()));
                }
                warn!("{msg}; continuing without kernel sandbox (strict=false)");
                Ok(SelectedBackend::Off)
            } else if policy.strict {
                Err(SandboxError::Unavailable(
                    "Landlock LSM is not supported by this kernel".into(),
                ))
            } else {
                warn!("Landlock LSM unavailable; continuing without kernel sandbox (strict=false)");
                Ok(SelectedBackend::Off)
            }
        }
        SandboxBackend::Bubblewrap => {
            if let Some(ref bwrap) = caps.bwrap_path {
                Ok(SelectedBackend::Bubblewrap(bwrap.clone()))
            } else if policy.strict {
                Err(SandboxError::Unavailable(
                    "bubblewrap (`bwrap`) is not installed or cannot run".into(),
                ))
            } else {
                warn!("bubblewrap unavailable; continuing without kernel sandbox (strict=false)");
                Ok(SelectedBackend::Off)
            }
        }
        SandboxBackend::Auto => {
            // When network isolation is requested, Landlock < ABI 4 cannot block TCP
            // (`handled_net == 0`), so prefer Bubblewrap (`--unshare-net`) if available.
            if !policy.allow_network {
                if let Some(abi) = caps.landlock_abi.filter(|&abi| abi >= 4) {
                    if has_pty_helper {
                        return Ok(SelectedBackend::Landlock(abi));
                    }
                }
                if let Some(ref bwrap) = caps.bwrap_path {
                    return Ok(SelectedBackend::Bubblewrap(bwrap.clone()));
                }
            }

            if let Some(abi) = caps.landlock_abi {
                if has_pty_helper {
                    return Ok(SelectedBackend::Landlock(abi));
                }
                if let Some(ref bwrap) = caps.bwrap_path {
                    return Ok(SelectedBackend::Bubblewrap(bwrap.clone()));
                }
                let msg = "Landlock PTY helper (`agentcontrold`) and `bwrap` are both unavailable";
                if policy.strict {
                    return Err(SandboxError::Unavailable(msg.into()));
                }
                warn!("{msg}; continuing without kernel sandbox (strict=false)");
                return Ok(SelectedBackend::Off);
            }
            if let Some(ref bwrap) = caps.bwrap_path {
                return Ok(SelectedBackend::Bubblewrap(bwrap.clone()));
            }
            if policy.strict {
                Err(SandboxError::Unavailable(
                    "neither Linux Landlock nor bubblewrap (`bwrap`) is available".into(),
                ))
            } else {
                warn!("No kernel sandbox backend available; continuing without kernel sandbox (strict=false)");
                Ok(SelectedBackend::Off)
            }
        }
    }
}

// ── Landlock Syscall Implementation ───────────────────────────────────────────

#[cfg(target_os = "linux")]
mod landlock_linux {
    use super::*;

    const LANDLOCK_RULE_PATH_BENEATH: libc::c_uint = 1;

    const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
    const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
    const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: libc::c_int,
    }

    #[derive(Clone)]
    pub(super) struct PrebuiltLandlockSpec {
        pub(super) abi: i32,
        pub(super) allow_network: bool,
        pub(super) ro_paths: Vec<CString>,
        pub(super) rw_paths: Vec<CString>,
    }

    impl PrebuiltLandlockSpec {
        pub(super) fn from_resolved(
            abi: i32,
            allow_network: bool,
            paths: &ResolvedSandboxPaths,
        ) -> Result<Self, SandboxError> {
            let to_cstrings = |list: &[PathBuf]| -> Result<Vec<CString>, SandboxError> {
                list.iter()
                    .map(|p| {
                        let bytes = p.as_os_str().to_string_lossy().into_owned();
                        CString::new(bytes).map_err(|_| {
                            SandboxError::Config(format!(
                                "path contains interior NUL byte: {}",
                                p.display()
                            ))
                        })
                    })
                    .collect()
            };

            let ro_paths = to_cstrings(&paths.ro_paths)?;
            let mut rw_combined = paths.rw_paths.clone();
            rw_combined.extend(paths.dev_rw_paths.iter().cloned());
            let rw_paths = to_cstrings(&rw_combined)?;

            Ok(Self {
                abi,
                allow_network,
                ro_paths,
                rw_paths,
            })
        }
    }

    fn handled_fs_for_abi(abi: i32) -> u64 {
        let mut mask = LANDLOCK_ACCESS_FS_EXECUTE
            | LANDLOCK_ACCESS_FS_WRITE_FILE
            | LANDLOCK_ACCESS_FS_READ_FILE
            | LANDLOCK_ACCESS_FS_READ_DIR
            | LANDLOCK_ACCESS_FS_REMOVE_DIR
            | LANDLOCK_ACCESS_FS_REMOVE_FILE
            | LANDLOCK_ACCESS_FS_MAKE_CHAR
            | LANDLOCK_ACCESS_FS_MAKE_DIR
            | LANDLOCK_ACCESS_FS_MAKE_REG
            | LANDLOCK_ACCESS_FS_MAKE_SOCK
            | LANDLOCK_ACCESS_FS_MAKE_FIFO
            | LANDLOCK_ACCESS_FS_MAKE_BLOCK
            | LANDLOCK_ACCESS_FS_MAKE_SYM;
        if abi >= 2 {
            mask |= LANDLOCK_ACCESS_FS_REFER;
        }
        if abi >= 3 {
            mask |= LANDLOCK_ACCESS_FS_TRUNCATE;
        }
        mask
    }

    /// Apply a prebuilt Landlock ruleset in-process.
    ///
    /// Async-signal-safe (zero heap allocations, zero mutexes), suitable for
    /// `Command::pre_exec` as well as `--internal-landlock-exec`.
    pub(super) fn apply_prebuilt(spec: &PrebuiltLandlockSpec) -> std::io::Result<()> {
        let handled_fs = handled_fs_for_abi(spec.abi);
        let handled_net = if !spec.allow_network && spec.abi >= 4 {
            LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP
        } else {
            0
        };

        let attr = LandlockRulesetAttr {
            handled_access_fs: handled_fs,
            handled_access_net: handled_net,
        };
        let attr_size = if handled_net != 0 {
            std::mem::size_of::<LandlockRulesetAttr>()
        } else {
            std::mem::size_of::<u64>()
        };

        let ruleset_fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const LandlockRulesetAttr,
                attr_size,
                0u32,
            )
        };
        if ruleset_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ruleset_fd = ruleset_fd as libc::c_int;

        let dir_ro_access =
            LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
        let file_ro_access = LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE;
        let dir_rw_access = handled_fs;
        let file_rw_access = (LANDLOCK_ACCESS_FS_EXECUTE
            | LANDLOCK_ACCESS_FS_WRITE_FILE
            | LANDLOCK_ACCESS_FS_READ_FILE
            | LANDLOCK_ACCESS_FS_TRUNCATE)
            & handled_fs;

        let add_rules = |paths: &[CString], is_rw: bool| -> std::io::Result<()> {
            for cpath in paths {
                let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
                if fd < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::ENOENT) {
                        continue;
                    }
                    return Err(err);
                }

                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                let fstat_rc = unsafe { libc::fstat(fd, &mut st) };
                if fstat_rc != 0 {
                    let err = std::io::Error::last_os_error();
                    unsafe { libc::close(fd) };
                    return Err(err);
                }
                let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                let allowed_access = match (is_rw, is_dir) {
                    (false, true) => dir_ro_access,
                    (false, false) => file_ro_access,
                    (true, true) => dir_rw_access,
                    (true, false) => file_rw_access,
                };

                let rule = LandlockPathBeneathAttr {
                    allowed_access,
                    parent_fd: fd,
                };
                let add_rc = unsafe {
                    libc::syscall(
                        libc::SYS_landlock_add_rule,
                        ruleset_fd,
                        LANDLOCK_RULE_PATH_BENEATH,
                        &rule as *const LandlockPathBeneathAttr,
                        0u32,
                    )
                };
                let add_err = if add_rc != 0 {
                    Some(std::io::Error::last_os_error())
                } else {
                    None
                };
                unsafe { libc::close(fd) };
                if let Some(err) = add_err {
                    return Err(err);
                }
            }
            Ok(())
        };

        if let Err(e) = add_rules(&spec.ro_paths, false) {
            unsafe { libc::close(ruleset_fd) };
            return Err(e);
        }
        if let Err(e) = add_rules(&spec.rw_paths, true) {
            unsafe { libc::close(ruleset_fd) };
            return Err(e);
        }

        let prctl_rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if prctl_rc != 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(ruleset_fd) };
            return Err(err);
        }

        let restrict_rc =
            unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) };
        let restrict_err = if restrict_rc != 0 {
            Some(std::io::Error::last_os_error())
        } else {
            None
        };
        unsafe { libc::close(ruleset_fd) };
        if let Some(err) = restrict_err {
            return Err(err);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InternalLandlockSpec {
    abi: i32,
    allow_network: bool,
    ro_paths: Vec<PathBuf>,
    rw_paths: Vec<PathBuf>,
    dev_rw_paths: Vec<PathBuf>,
}

/// Resolve the `agentcontrold` helper binary used to wrap Landlock PTY children.
///
/// Order (`SPEC.md` 3.4):
/// `AGENTCONTROLD_BIN` -> `option_env!("CARGO_BIN_EXE_agentcontrold")` ->
/// sibling `agentcontrold` next to `current_exe()` (including `../agentcontrold`
/// when running inside Cargo's `deps/` test runner directory) -> `PATH`.
/// Never returns a `libtest` runner binary.
pub fn resolve_agentcontrold_bin() -> Option<PathBuf> {
    let is_valid_helper = |p: &Path| -> bool {
        if !crate::platform::paths::is_executable_file(p) {
            return false;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        name == "agentcontrold" || name == "agentcontrold.exe"
    };

    if let Some(env_bin) = std::env::var_os("AGENTCONTROLD_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_bin);
        if crate::platform::paths::is_executable_file(&p) {
            return Some(p);
        }
    }

    if let Some(cargo_bin) = option_env!("CARGO_BIN_EXE_agentcontrold") {
        let p = PathBuf::from(cargo_bin);
        if is_valid_helper(&p) {
            return Some(p);
        }
    }

    let bin_name = format!("agentcontrold{}", std::env::consts::EXE_SUFFIX);
    if let Ok(cur) = std::env::current_exe() {
        if let Some(parent) = cur.parent() {
            for dir in parent.ancestors().take(6) {
                let candidate = dir.join(&bin_name);
                if is_valid_helper(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    crate::platform::paths::find_executable_in_path("agentcontrold")
        .into_iter()
        .find(|p| is_valid_helper(p))
}

/// Synchronous entry-point interceptor for `agentcontrold --internal-landlock-exec`.
///
/// Must run at the very top of `fn main()` before Tokio, tracing, SQLite, or IPC.
/// Returns `Some(exit_code)` if the current invocation was an internal Landlock exec
/// (returning only on failure after `exec`), or `None` for normal daemon startup.
pub fn maybe_run_internal_landlock_exec() -> Option<i32> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).and_then(|s| s.to_str()) != Some("--internal-landlock-exec") {
        return None;
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("--internal-landlock-exec is only supported on Linux");
        return Some(126);
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;

        let Some(encoded_spec) = args.get(2).and_then(|s| s.to_str()) else {
            eprintln!("--internal-landlock-exec: missing spec argument");
            return Some(126);
        };
        if args.get(3).and_then(|s| s.to_str()) != Some("--") {
            eprintln!("--internal-landlock-exec: missing '--' separator");
            return Some(126);
        }
        let Some(program) = args.get(4) else {
            eprintln!("--internal-landlock-exec: missing target program");
            return Some(126);
        };
        let prog_args = &args[5..];

        let decoded = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded_spec) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("--internal-landlock-exec: invalid base64 spec: {e}");
                return Some(126);
            }
        };
        let spec: InternalLandlockSpec = match serde_json::from_slice(&decoded) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("--internal-landlock-exec: invalid JSON spec: {e}");
                return Some(126);
            }
        };

        let resolved = ResolvedSandboxPaths {
            effective_cwd: PathBuf::new(),
            session_tmp_dir: PathBuf::new(),
            ro_paths: spec.ro_paths,
            rw_paths: spec.rw_paths,
            dev_rw_paths: spec.dev_rw_paths,
            env_overrides: HashMap::new(),
        };
        let prebuilt = match landlock_linux::PrebuiltLandlockSpec::from_resolved(
            spec.abi,
            spec.allow_network,
            &resolved,
        ) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("--internal-landlock-exec: failed to build rules: {e}");
                return Some(126);
            }
        };

        if let Err(e) = landlock_linux::apply_prebuilt(&prebuilt) {
            eprintln!("--internal-landlock-exec: failed to apply Landlock rules: {e}");
            return Some(126);
        }

        let err = std::process::Command::new(program).args(prog_args).exec();
        eprintln!(
            "--internal-landlock-exec: failed to exec {}: {err}",
            program.to_string_lossy()
        );
        Some(127)
    }
}

// ── Command Builders ──────────────────────────────────────────────────────────

/// Prepared sandboxed `tokio::process::Command` plus environment overrides.
pub struct PreparedTokioCommand {
    pub command: TokioCommand,
    pub env_overrides: HashMap<String, String>,
    pub backend_used: Option<&'static str>,
}

/// Prepare a `tokio::process::Command` with optional kernel sandboxing (`bwrap` or Landlock `pre_exec`).
pub fn prepare_tokio_command(
    policy: &SandboxPolicy,
    ctx: &SessionContext,
    program: &str,
    args: &[String],
) -> Result<PreparedTokioCommand, SandboxError> {
    let selected = select_backend(policy, false)?;
    match selected {
        SelectedBackend::Off => {
            let mut cmd = TokioCommand::new(program);
            cmd.args(args);
            if let Some(ref ws) = ctx.workspace_path {
                cmd.current_dir(ws);
            }
            Ok(PreparedTokioCommand {
                command: cmd,
                env_overrides: HashMap::new(),
                backend_used: None,
            })
        }
        SelectedBackend::Bubblewrap(bwrap_bin) => {
            let mut paths = ResolvedSandboxPaths::resolve(
                &ctx.session_id,
                ctx.workspace_path.as_deref().map(Path::new),
                ctx.account_id.as_ref(),
                program,
                policy,
            )?;
            paths
                .env_overrides
                .insert("AGENTCONTROL_SANDBOX".into(), "bwrap".into());
            let bwrap_args = paths.bwrap_args(policy, program, args);
            let mut cmd = TokioCommand::new(bwrap_bin);
            cmd.args(&bwrap_args);
            cmd.current_dir(&paths.effective_cwd);
            Ok(PreparedTokioCommand {
                command: cmd,
                env_overrides: paths.env_overrides,
                backend_used: Some("bwrap"),
            })
        }
        SelectedBackend::Landlock(abi) => {
            #[cfg(target_os = "linux")]
            {
                let mut paths = ResolvedSandboxPaths::resolve(
                    &ctx.session_id,
                    ctx.workspace_path.as_deref().map(Path::new),
                    ctx.account_id.as_ref(),
                    program,
                    policy,
                )?;
                paths
                    .env_overrides
                    .insert("AGENTCONTROL_SANDBOX".into(), "landlock".into());

                let prebuilt = landlock_linux::PrebuiltLandlockSpec::from_resolved(
                    abi,
                    policy.allow_network,
                    &paths,
                )?;

                let mut cmd = TokioCommand::new(program);
                cmd.args(args);
                cmd.current_dir(&paths.effective_cwd);
                unsafe {
                    cmd.pre_exec(move || landlock_linux::apply_prebuilt(&prebuilt));
                }
                Ok(PreparedTokioCommand {
                    command: cmd,
                    env_overrides: paths.env_overrides,
                    backend_used: Some("landlock"),
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = abi;
                unreachable!()
            }
        }
    }
}

/// Prepared sandboxed `portable_pty::CommandBuilder` plus environment overrides.
pub struct PreparedPtyCommand {
    pub command: portable_pty::CommandBuilder,
    pub env_overrides: HashMap<String, String>,
    pub backend_used: Option<&'static str>,
}

/// Prepare a `portable_pty::CommandBuilder` with optional kernel sandboxing (`bwrap` or `--internal-landlock-exec`).
pub fn prepare_pty_command(
    policy: &SandboxPolicy,
    ctx: &SessionContext,
    program: &str,
    args: &[String],
) -> Result<PreparedPtyCommand, SandboxError> {
    let selected = select_backend(policy, true)?;
    match selected {
        SelectedBackend::Off => {
            #[cfg(windows)]
            let mut cmd = {
                let lower = program.to_ascii_lowercase();
                if lower.ends_with(".cmd") || lower.ends_with(".bat") {
                    let mut c = portable_pty::CommandBuilder::new("cmd.exe");
                    c.arg("/d");
                    c.arg("/c");
                    c.arg(program);
                    c.args(args);
                    c
                } else {
                    let mut c = portable_pty::CommandBuilder::new(program);
                    c.args(args);
                    c
                }
            };
            #[cfg(not(windows))]
            let mut cmd = {
                let mut c = portable_pty::CommandBuilder::new(program);
                c.args(args);
                c
            };
            if let Some(ref ws) = ctx.workspace_path {
                cmd.cwd(ws);
            }
            Ok(PreparedPtyCommand {
                command: cmd,
                env_overrides: HashMap::new(),
                backend_used: None,
            })
        }
        SelectedBackend::Bubblewrap(bwrap_bin) => {
            let mut paths = ResolvedSandboxPaths::resolve(
                &ctx.session_id,
                ctx.workspace_path.as_deref().map(Path::new),
                ctx.account_id.as_ref(),
                program,
                policy,
            )?;
            paths
                .env_overrides
                .insert("AGENTCONTROL_SANDBOX".into(), "bwrap".into());
            let bwrap_args = paths.bwrap_args(policy, program, args);
            let mut cmd = portable_pty::CommandBuilder::new(bwrap_bin);
            cmd.args(&bwrap_args);
            cmd.cwd(&paths.effective_cwd);
            Ok(PreparedPtyCommand {
                command: cmd,
                env_overrides: paths.env_overrides,
                backend_used: Some("bwrap"),
            })
        }
        SelectedBackend::Landlock(abi) => {
            let helper = resolve_agentcontrold_bin().ok_or_else(|| {
                SandboxError::Unavailable("agentcontrold helper binary not found".into())
            })?;
            let mut paths = ResolvedSandboxPaths::resolve(
                &ctx.session_id,
                ctx.workspace_path.as_deref().map(Path::new),
                ctx.account_id.as_ref(),
                program,
                policy,
            )?;
            paths
                .env_overrides
                .insert("AGENTCONTROL_SANDBOX".into(), "landlock".into());

            let spec = InternalLandlockSpec {
                abi,
                allow_network: policy.allow_network,
                ro_paths: paths.ro_paths.clone(),
                rw_paths: paths.rw_paths.clone(),
                dev_rw_paths: paths.dev_rw_paths.clone(),
            };
            let json = serde_json::to_vec(&spec)
                .map_err(|e| SandboxError::Execution(format!("serializing landlock spec: {e}")))?;
            let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);

            let mut cmd = portable_pty::CommandBuilder::new(helper);
            cmd.arg("--internal-landlock-exec");
            cmd.arg(encoded);
            cmd.arg("--");
            cmd.arg(program);
            cmd.args(args);
            cmd.cwd(&paths.effective_cwd);

            Ok(PreparedPtyCommand {
                command: cmd,
                env_overrides: paths.env_overrides,
                backend_used: Some("landlock"),
            })
        }
    }
}

/// Validate a sandbox policy early (e.g. during preflight) when `strict == true`.
pub fn validate_policy_for_launch(
    policy: &SandboxPolicy,
    require_pty_helper: bool,
) -> Result<(), SandboxError> {
    if policy.enabled && policy.strict && policy.backend != SandboxBackend::Off {
        let _ = select_backend(policy, require_pty_helper)?;
    }
    Ok(())
}

fn validate_sandbox_id<'a>(kind: &str, id: &'a Id) -> Result<&'a str, SandboxError> {
    let raw = id.0.as_str();
    if raw.is_empty()
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(SandboxError::Config(format!("invalid {kind}: {raw}")));
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_policy_defaults_are_safe() {
        let p = SandboxPolicy::default();
        assert!(!p.enabled);
        assert_eq!(p.backend, SandboxBackend::Auto);
        assert!(!p.strict);
        assert!(p.allow_network);
        assert!(p.extra_ro_paths.is_empty());
        assert!(p.extra_rw_paths.is_empty());
    }

    #[test]
    fn resolved_paths_workspace_none_uses_session_tmp_and_excludes_sensitive_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        let cache = tmp.path().join("cache");
        let home = tmp.path().join("home");
        fs::create_dir_all(cfg.join("credentials")).unwrap();
        fs::create_dir_all(cfg.join("profiles/other-acct")).unwrap();
        fs::create_dir_all(cfg.join("profiles/active-acct")).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(home.join(".aws")).unwrap();
        fs::create_dir_all(home.join(".gnupg")).unwrap();

        let policy = SandboxPolicy {
            enabled: true,
            ..Default::default()
        };
        let sid = Id::from("sess_test_1");
        let active = Id::from("active-acct");

        let resolved = ResolvedSandboxPaths::resolve_with_dirs(
            &sid,
            None,
            Some(&active),
            "sh",
            &policy,
            &cfg,
            &cache,
            &home,
        )
        .unwrap();

        assert_eq!(resolved.effective_cwd, resolved.session_tmp_dir);
        assert!(resolved.rw_paths.contains(&resolved.session_tmp_dir));
        assert!(resolved
            .rw_paths
            .contains(&fs::canonicalize(cfg.join("profiles/active-acct")).unwrap()));
        assert!(!resolved
            .rw_paths
            .iter()
            .any(|p| p.ends_with("other-acct") || p.ends_with("credentials")));
        assert!(!resolved
            .ro_paths
            .iter()
            .any(|p| p.ends_with(".ssh") || p.ends_with(".aws") || p.ends_with(".gnupg")));
        #[cfg(target_os = "linux")]
        {
            assert!(resolved.ro_paths.contains(&PathBuf::from("/dev")));
            assert!(resolved.ro_paths.contains(&PathBuf::from("/proc")));
        }
    }

    #[test]
    fn resolved_paths_worktree_git_pointer_adds_repo_git_rw() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let repo_git = repo.join(".git");
        let wt_gitdir = repo_git.join("worktrees/wt1");
        let ws = repo.join(".worktrees/wt1");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            ws.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        let resolved = ResolvedSandboxPaths::resolve_with_dirs(
            &Id::from("sess_wt"),
            Some(&ws),
            None,
            "sh",
            &SandboxPolicy::default(),
            &tmp.path().join("cfg"),
            &tmp.path().join("cache"),
            &tmp.path().join("home"),
        )
        .unwrap();

        assert_eq!(resolved.effective_cwd, fs::canonicalize(&ws).unwrap());
        assert!(resolved
            .rw_paths
            .contains(&fs::canonicalize(&repo_git).unwrap()));
    }

    #[test]
    fn is_explicitly_excluded_blocks_parent_dir_containment() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        let home = tmp.path().join("home");
        fs::create_dir_all(cfg.join("credentials")).unwrap();
        fs::create_dir_all(cfg.join("profiles/active-acct")).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(home.join(".aws")).unwrap();
        fs::create_dir_all(home.join(".gnupg")).unwrap();
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::create_dir_all(home.join("bin")).unwrap();

        let active = Id::from("active-acct");

        // Parent dir `$HOME` contains `$HOME/.ssh`, `$HOME/.aws`, `$HOME/.gnupg`, and `$HOME/.gemini/...`
        assert!(is_explicitly_excluded(&home, &cfg, &home, Some(&active)));
        assert!(is_explicitly_excluded(
            &home.join(".gemini"),
            &cfg,
            &home,
            Some(&active)
        ));
        assert!(is_explicitly_excluded(&cfg, &cfg, &home, Some(&active)));

        // Direct excluded paths remain blocked
        assert!(is_explicitly_excluded(
            &home.join(".ssh"),
            &cfg,
            &home,
            Some(&active)
        ));

        // Sibling safe dirs and active profile remain permitted
        assert!(!is_explicitly_excluded(
            &home.join("bin"),
            &cfg,
            &home,
            Some(&active)
        ));
        assert!(!is_explicitly_excluded(
            &cfg.join("profiles/active-acct"),
            &cfg,
            &home,
            Some(&active)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn select_backend_auto_prefers_bwrap_for_network_deny_when_landlock_abi_lt_4() {
        let bwrap = PathBuf::from("/usr/bin/bwrap");
        let caps_abi3 = SandboxCapabilities {
            landlock_abi: Some(3),
            bwrap_path: Some(bwrap.clone()),
            bwrap_works: true,
            platform: "linux".into(),
        };
        let caps_abi4 = SandboxCapabilities {
            landlock_abi: Some(4),
            bwrap_path: Some(bwrap.clone()),
            bwrap_works: true,
            platform: "linux".into(),
        };
        let caps_abi3_no_bwrap = SandboxCapabilities {
            landlock_abi: Some(3),
            bwrap_path: None,
            bwrap_works: false,
            platform: "linux".into(),
        };

        let deny_net = SandboxPolicy {
            enabled: true,
            backend: SandboxBackend::Auto,
            strict: true,
            allow_network: false,
            ..Default::default()
        };
        assert_eq!(
            select_backend_from_caps(&deny_net, false, &caps_abi3, true).unwrap(),
            SelectedBackend::Bubblewrap(bwrap.clone())
        );
        assert_eq!(
            select_backend_from_caps(&deny_net, false, &caps_abi4, true).unwrap(),
            SelectedBackend::Landlock(4)
        );
        assert_eq!(
            select_backend_from_caps(&deny_net, false, &caps_abi3_no_bwrap, true).unwrap(),
            SelectedBackend::Landlock(3)
        );

        let allow_net = SandboxPolicy {
            allow_network: true,
            ..deny_net
        };
        assert_eq!(
            select_backend_from_caps(&allow_net, false, &caps_abi3, true).unwrap(),
            SelectedBackend::Landlock(3)
        );
    }

    #[test]
    fn resolve_rejects_account_id_traversal_and_symlinked_profile() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg = home.join(".config").join("agentcontrol");
        let cache = home.join(".cache");
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        fs::create_dir_all(cfg.join("profiles")).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let err = ResolvedSandboxPaths::resolve_with_dirs(
            &Id::from("sess-bad-aid"),
            Some(&ws),
            Some(&Id::from("../outside")),
            "agy",
            &SandboxPolicy::default(),
            &cfg,
            &cache,
            &home,
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::Config(_)), "{err:?}");

        #[cfg(unix)]
        {
            let link_prof = cfg.join("profiles").join("symacct");
            std::os::unix::fs::symlink(&outside, &link_prof).unwrap();
            let sym_err = ResolvedSandboxPaths::resolve_with_dirs(
                &Id::from("sess-sym"),
                Some(&ws),
                Some(&Id::from("symacct")),
                "agy",
                &SandboxPolicy::default(),
                &cfg,
                &cache,
                &home,
            )
            .unwrap_err();
            assert!(matches!(sym_err, SandboxError::Config(_)), "{sym_err:?}");
        }
    }
}
