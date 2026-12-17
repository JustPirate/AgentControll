use super::{CheckResult, Doctor};
use std::env;

pub fn check_system(_doctor: &Doctor, checks: &mut Vec<CheckResult>) {
    let os = env::consts::OS;
    let arch = env::consts::ARCH;

    // OS & Arch compatibility
    let (status_title, os_detail, supported) = match os {
        "linux" => {
            let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .map(|k| k.trim().to_string())
                .unwrap_or_else(|_| "unknown kernel".to_string());
            ("Linux", format!("kernel {kernel}"), true)
        }
        "macos" => ("macOS", "Darwin".to_string(), true),
        "windows" => (
            "Windows",
            "Native Windows (Named Pipes + ConPTY)".to_string(),
            true,
        ),
        other => (other, "untested platform".to_string(), false),
    };

    if supported {
        checks.push(CheckResult::pass(
            "system.platform",
            "Platform compatibility",
            format!("{status_title} {arch} ({os_detail})"),
        ));
    } else {
        checks.push(CheckResult::warn(
            "system.platform",
            "Platform compatibility",
            format!("{status_title} {arch} ({os_detail})"),
            "AgentControll is primarily tested on Linux, macOS, and Windows.",
        ));
    }

    // Shell
    let shell = if cfg!(windows) {
        env::var("COMSPEC")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| env::var("SHELL").ok().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| "cmd.exe".to_string())
    } else {
        env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string())
    };
    checks.push(CheckResult::pass("system.shell", "User shell", shell));

    // HOME / USERPROFILE
    let home_val = if cfg!(windows) {
        env::var("USERPROFILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| env::var("HOME").ok().filter(|s| !s.trim().is_empty()))
    } else {
        env::var("HOME").ok().filter(|s| !s.trim().is_empty())
    };
    match home_val {
        Some(h) => {
            checks.push(CheckResult::pass("system.home", "Home directory (HOME)", h));
        }
        None => {
            checks.push(CheckResult::fail(
                "system.home",
                "Home directory (HOME)",
                "HOME/USERPROFILE environment variable is unset or empty",
                "Set the HOME (Unix) or USERPROFILE (Windows) environment variable.",
            ));
        }
    }

    // PATH
    match env::var("PATH") {
        Ok(p) if !p.trim().is_empty() => {
            let count = crate::platform::paths::split_path_env(&p).len();
            checks.push(
                CheckResult::pass(
                    "system.path",
                    "System PATH",
                    format!("{count} search directories configured"),
                )
                .with_details(p),
            );
        }
        _ => {
            checks.push(CheckResult::fail(
                "system.path",
                "System PATH",
                "PATH environment variable is empty",
                "Ensure your shell exports standard system directories in PATH.",
            ));
        }
    }

    // XDG / AppData directories
    let mut env_dirs = Vec::new();
    let vars: &[&str] = if cfg!(windows) {
        &[
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
        ]
    } else {
        &[
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
        ]
    };
    for var in vars {
        if let Ok(val) = env::var(var) {
            if !val.trim().is_empty() {
                env_dirs.push(format!("{var}={val}"));
            }
        }
    }
    let summary = if env_dirs.is_empty() {
        "Default platform directory fallback paths in use (no explicit overrides)".to_string()
    } else {
        format!("{} directory environment variables set", env_dirs.len())
    };
    checks.push(
        CheckResult::pass("system.xdg", "Platform directories", summary)
            .with_details(env_dirs.join(", ")),
    );
}
