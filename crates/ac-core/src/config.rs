//! Daemon configuration loaded from a TOML file.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Path to the SQLite database file.
    pub db_path: PathBuf,
    /// Path for the Unix domain socket.
    pub socket_path: PathBuf,
    /// Maximum restart attempts before a session reaches Failed state.
    pub max_restarts: u32,
    /// Base back-off delay in milliseconds for restart attempts.
    pub restart_backoff_base_ms: u64,
    /// Log level: error, warn, info, debug, trace.
    pub log_level: String,
    /// Whether the loopback WebSocket server is enabled (Phase 7 / ADR-009).
    pub ws_enabled: bool,
    /// Loopback bind address for the WebSocket server (e.g. "127.0.0.1:4242").
    pub ws_bind_addr: String,
    /// Optional path to a file containing authentication tokens (one per line: `<token>:<scope>`).
    pub ws_auth_token_path: Option<PathBuf>,
    /// Whether the localhost Web Companion HTTP/WS server is enabled (`v2.0.0` F3).
    /// Enabled in production defaults on `127.0.0.1:4243` (daemon logs a warning and
    /// continues if the port is occupied); tests and secondary daemons should set
    /// `web_enabled = false` or `web_bind_addr = "127.0.0.1:0"`.
    pub web_enabled: bool,
    /// Loopback bind address for the Web Companion server (e.g. "127.0.0.1:4243").
    pub web_bind_addr: String,
    /// Kernel-enforced sandboxing policy for spawned agent processes.
    pub sandbox: crate::sandbox::SandboxPolicy,
    /// Desktop notification and outbound webhook alert configuration.
    pub notifications: crate::notifications::NotificationConfig,
}

impl Default for Config {
    fn default() -> Self {
        let base = crate::platform::paths::data_dir();
        Self {
            db_path: base.join("events.db"),
            socket_path: crate::platform::paths::default_ipc_endpoint(),
            max_restarts: 3,
            restart_backoff_base_ms: 1000,
            log_level: "info".to_owned(),
            ws_enabled: true,
            ws_bind_addr: "127.0.0.1:4242".to_owned(),
            ws_auth_token_path: None,
            web_enabled: true,
            web_bind_addr: "127.0.0.1:4243".to_owned(),
            sandbox: crate::sandbox::SandboxPolicy::default(),
            notifications: crate::notifications::NotificationConfig::default(),
        }
    }
}

impl Config {
    /// Load configuration from a TOML file, falling back to defaults for
    /// any missing fields.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config file: {}", path.display()))?;
        let cfg: Config = toml::from_str(&text)
            .with_context(|| format!("parsing config file: {}", path.display()))?;
        Ok(cfg)
    }

    /// Load configuration from `path` if it exists; return `Config::default()`
    /// if the file does not exist. Returns an error if the file exists and
    /// cannot be read or contains invalid TOML.
    pub fn load_if_exists(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let cfg: Config = toml::from_str(&text)
                    .with_context(|| format!("parsing config file: {}", path.display()))?;
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => {
                Err(anyhow::Error::new(e)
                    .context(format!("reading config file: {}", path.display())))
            }
        }
    }

    /// Load from path if it exists, otherwise return defaults.
    pub fn load_or_default(path: &Path) -> Self {
        if path.exists() {
            Self::load(path).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    /// Persist configuration as TOML atomically to `path` with private file permissions.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => {
                std::fs::create_dir_all(p)
                    .with_context(|| format!("creating config dir: {}", p.display()))?;
                let _ = crate::platform::paths::set_private_dir(p);
                p
            }
            _ => Path::new("."),
        };
        let body = toml::to_string_pretty(self).context("serializing config to TOML")?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let nonce = ulid::Ulid::new();
        let tmp_path = parent.join(format!(".{file_name}.tmp.{nonce}"));

        let write_res = (|| -> Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&tmp_path)
                .with_context(|| format!("creating temp config file: {}", tmp_path.display()))?;
            f.write_all(body.as_bytes())
                .with_context(|| format!("writing temp config file: {}", tmp_path.display()))?;
            f.sync_all()
                .with_context(|| format!("syncing temp config file: {}", tmp_path.display()))?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }

        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e).with_context(|| format!("renaming config file to {}", path.display()));
        }
        let _ = crate::platform::paths::set_private_file(path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn load_if_exists_returns_default_when_missing() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does_not_exist.toml");
        let cfg = Config::load_if_exists(&missing).expect("missing config should use defaults");
        assert_eq!(cfg.max_restarts, Config::default().max_restarts);
        assert_eq!(cfg.ws_bind_addr, Config::default().ws_bind_addr);
    }

    #[test]
    fn load_if_exists_parses_valid_toml() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
max_restarts = 7
log_level = "debug"
ws_enabled = false
"#,
        )
        .unwrap();

        let cfg = Config::load_if_exists(&path).expect("valid config should parse");
        assert_eq!(cfg.max_restarts, 7);
        assert_eq!(cfg.log_level, "debug");
        assert!(!cfg.ws_enabled);
        // Unspecified fields retain defaults
        assert_eq!(cfg.web_bind_addr, Config::default().web_bind_addr);
    }

    #[test]
    fn load_if_exists_errors_on_corrupt_toml() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "not = [valid toml").unwrap();

        let err = Config::load_if_exists(&path).expect_err("corrupt TOML must return an error");
        let msg = format!("{err:#}");
        assert!(msg.contains("parsing config file"), "got: {msg}");
    }

    #[test]
    fn load_if_exists_errors_when_path_is_unreadable_directory() {
        let dir = tempdir().unwrap();
        let err = Config::load_if_exists(dir.path())
            .expect_err("directory path must fail instead of returning defaults");
        let msg = format!("{err:#}");
        assert!(msg.contains("reading config file"), "got: {msg}");
    }

    #[test]
    fn save_writes_atomically_without_leaving_temp_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = Config {
            max_restarts: 9,
            ..Default::default()
        };
        cfg.save(&path).unwrap();

        let reloaded = Config::load_if_exists(&path).unwrap();
        assert_eq!(reloaded.max_restarts, 9);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
