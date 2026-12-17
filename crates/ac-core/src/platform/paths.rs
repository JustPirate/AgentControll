//! Cross-platform path, permission, link/copy, executable lookup, and CSPRNG helpers.

use std::{
    fs,
    path::{Path, PathBuf},
};

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).and_then(|v| {
        let s = v.to_string_lossy();
        if s.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(v))
        }
    })
}

/// Resolve the user's home directory across Unix and Windows.
///
/// Precedence: `HOME` -> (Windows) `USERPROFILE` -> `HOMEDRIVE` + `HOMEPATH` -> `std::env::temp_dir()`.
pub fn home_dir() -> PathBuf {
    if let Some(h) = env_path("HOME") {
        return h;
    }
    #[cfg(windows)]
    {
        if let Some(up) = env_path("USERPROFILE") {
            return up;
        }
        if let (Some(drive), Some(path)) =
            (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
        {
            let combined = format!("{}{}", drive.to_string_lossy(), path.to_string_lossy());
            if !combined.trim().is_empty() {
                return PathBuf::from(combined);
            }
        }
    }
    std::env::temp_dir()
}

/// Resolve the AgentControll configuration directory.
///
/// `XDG_CONFIG_HOME/agentcontrol` -> (Windows) `APPDATA\agentcontrol` -> `<home>/.config/agentcontrol`.
pub fn config_dir() -> PathBuf {
    if let Some(xdg) = env_path("XDG_CONFIG_HOME") {
        return xdg.join("agentcontrol");
    }
    #[cfg(windows)]
    if let Some(appdata) = env_path("APPDATA") {
        return appdata.join("agentcontrol");
    }
    home_dir().join(".config").join("agentcontrol")
}

/// Resolve the AgentControll data directory.
///
/// `XDG_DATA_HOME/agentcontrol` -> (Windows) `LOCALAPPDATA\agentcontrol` -> `<home>/.local/share/agentcontrol`.
pub fn data_dir() -> PathBuf {
    if let Some(xdg) = env_path("XDG_DATA_HOME") {
        return xdg.join("agentcontrol");
    }
    #[cfg(windows)]
    if let Some(local) = env_path("LOCALAPPDATA") {
        return local.join("agentcontrol");
    }
    home_dir().join(".local").join("share").join("agentcontrol")
}

/// Resolve the AgentControll cache directory.
///
/// `XDG_CACHE_HOME/agentcontrol` -> (Windows) `LOCALAPPDATA\agentcontrol\cache` -> `<home>/.cache/agentcontrol`.
pub fn cache_dir() -> PathBuf {
    if let Some(xdg) = env_path("XDG_CACHE_HOME") {
        return xdg.join("agentcontrol");
    }
    #[cfg(windows)]
    if let Some(local) = env_path("LOCALAPPDATA") {
        return local.join("agentcontrol").join("cache");
    }
    home_dir().join(".cache").join("agentcontrol")
}

/// Resolve the runtime directory (`XDG_RUNTIME_DIR` or `std::env::temp_dir()`).
pub fn runtime_dir() -> PathBuf {
    env_path("XDG_RUNTIME_DIR").unwrap_or_else(std::env::temp_dir)
}

/// Default IPC endpoint path: Unix socket on Unix, Named Pipe on Windows.
pub fn default_ipc_endpoint() -> PathBuf {
    #[cfg(unix)]
    {
        runtime_dir().join("agentcontrol.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"\\.\pipe\agentcontroll")
    }
    #[cfg(not(any(unix, windows)))]
    {
        runtime_dir().join("agentcontrol.sock")
    }
}

/// Split a `PATH`-formatted string using the host OS separator (`:` on Unix, `;` on Windows).
pub fn split_path_env(path_var: &str) -> Vec<PathBuf> {
    std::env::split_paths(path_var)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

/// Build candidate executable filenames for a command name, applying `PATHEXT` when provided.
pub fn candidate_executable_names(name: &str, pathext: Option<&str>) -> Vec<String> {
    let mut candidates = Vec::new();
    if name.trim().is_empty() {
        return candidates;
    }
    let has_ext = Path::new(name).extension().is_some();
    if let Some(exts) = pathext {
        if has_ext {
            candidates.push(name.to_string());
        } else {
            for ext in exts.split(';').map(str::trim).filter(|e| !e.is_empty()) {
                let normalized = if ext.starts_with('.') {
                    ext.to_string()
                } else {
                    format!(".{ext}")
                };
                let full = format!("{name}{normalized}");
                if !candidates
                    .iter()
                    .any(|c: &String| c.eq_ignore_ascii_case(&full))
                {
                    candidates.push(full);
                }
            }
            if !candidates.iter().any(|c| c == name) {
                candidates.push(name.to_string());
            }
        }
    } else {
        candidates.push(name.to_string());
    }
    candidates
}

/// Check if `path` exists as a file and (on Unix) has at least one executable bit set.
pub fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Search `PATH` for all matching executable paths for `name`.
pub fn find_executable_in_path(name: &str) -> Vec<PathBuf> {
    let Some(path_var) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let pathext_storage: Option<String> = {
        #[cfg(windows)]
        {
            Some(
                std::env::var("PATHEXT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| ".EXE;.CMD;.BAT;.COM".to_string()),
            )
        }
        #[cfg(not(windows))]
        {
            None
        }
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    find_executable_in_dirs(name, &dirs, pathext_storage.as_deref())
}

/// Search an explicit slice of directories for executable matches of `name`.
pub fn find_executable_in_dirs(
    name: &str,
    dirs: &[PathBuf],
    pathext: Option<&str>,
) -> Vec<PathBuf> {
    let candidates = candidate_executable_names(name, pathext);
    let mut matches = Vec::new();
    for dir in dirs {
        for cand in &candidates {
            let full = dir.join(cand);
            if is_executable_file(&full) && !matches.contains(&full) {
                matches.push(full);
            }
        }
    }
    matches
}

/// Restrict directory permissions to owner-only (`0o700` on Unix; no-op on non-Unix).
pub fn set_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Restrict file permissions to owner-only (`0o600` on Unix; no-op on non-Unix).
pub fn set_private_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Create a brand-new file with owner-only (`0o600`) permissions on Unix.
pub fn open_private_create_new(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Symlink `src` -> `dst`, falling back to `fs::copy` on Windows when symlink privileges are absent.
pub fn link_or_copy_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(src, dst) {
            Ok(()) => Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(1314) =>
            {
                fs::copy(src, dst).map(|_| ())
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::copy(src, dst).map(|_| ())
    }
}

/// Symlink directory `src` -> `dst`, falling back to recursive copy on Windows when symlink privileges are absent.
pub fn link_or_copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(src, dst) {
            Ok(()) => Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(1314) =>
            {
                copy_dir_recursive(src, dst)
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        copy_dir_recursive(src, dst)
    }
}

#[cfg(any(not(unix), test))]
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Fill `buf` with cryptographically secure random bytes from the OS CSPRNG.
pub fn random_bytes(buf: &mut [u8]) -> std::io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::io::Read;
        fs::File::open("/dev/urandom")?.read_exact(buf)
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        extern "system" {
            fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
        }
        for chunk in buf.chunks_mut(u32::MAX as usize) {
            let ok = unsafe { SystemFunction036(chunk.as_mut_ptr(), chunk.len() as u32) };
            if ok == 0 {
                return Err(std::io::Error::other(
                    "Windows SystemFunction036 CSPRNG returned failure",
                ));
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = buf;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "OS CSPRNG not implemented for this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_path_env_ignores_empty_segments() {
        #[cfg(unix)]
        let joined = "/usr/bin::/bin:/usr/local/bin:";
        #[cfg(windows)]
        let joined = r"C:\Windows\System32;;C:\Program Files\Git\cmd;C:\Windows;";

        let parts = split_path_env(joined);
        assert_eq!(parts.len(), 3);
    }

    #[test]
    fn candidate_executable_names_handles_pathext_and_bare_names() {
        assert_eq!(candidate_executable_names("agy", None), vec!["agy"]);
        assert_eq!(
            candidate_executable_names("agy", Some(".EXE;.CMD;BAT")),
            vec!["agy.EXE", "agy.CMD", "agy.BAT", "agy"]
        );
        assert_eq!(
            candidate_executable_names("agy.exe", Some(".EXE;.CMD")),
            vec!["agy.exe"]
        );
        assert!(candidate_executable_names("   ", Some(".EXE")).is_empty());
    }

    #[test]
    fn find_executable_in_dirs_resolves_executables_and_pathext() {
        let dir = tempfile::tempdir().unwrap();
        let bin_a = dir.path().join("bin_a");
        let bin_b = dir.path().join("bin_b");
        fs::create_dir_all(&bin_a).unwrap();
        fs::create_dir_all(&bin_b).unwrap();

        let exe_path = bin_a.join("mytool.CMD");
        fs::write(&exe_path, "@echo off\n").unwrap();
        let plain_path = bin_b.join("mytool");
        fs::write(&plain_path, "#!/bin/sh\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&plain_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let found = find_executable_in_dirs(
            "mytool",
            &[bin_a.clone(), bin_b.clone()],
            Some(".EXE;.CMD;.BAT"),
        );
        assert_eq!(found, vec![exe_path, plain_path]);

        // Without PATHEXT, only exact `mytool` matches.
        let unix_found = find_executable_in_dirs("mytool", &[bin_a, bin_b.clone()], None);
        assert_eq!(unix_found, vec![bin_b.join("mytool")]);
    }

    #[test]
    fn copy_dir_recursive_copies_files_and_subdirs() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::create_dir_all(src.path().join("sub")).unwrap();
        fs::write(src.path().join("a.txt"), "hello").unwrap();
        fs::write(src.path().join("sub/b.txt"), "world").unwrap();

        let target = dst.path().join("out");
        copy_dir_recursive(src.path(), &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("a.txt")).unwrap(), "hello");
        assert_eq!(
            fs::read_to_string(target.join("sub/b.txt")).unwrap(),
            "world"
        );
    }

    #[test]
    fn random_bytes_fills_buffer() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        random_bytes(&mut a).unwrap();
        random_bytes(&mut b).unwrap();
        assert_ne!(a, [0u8; 32]);
        assert_ne!(a, b);
    }
}
