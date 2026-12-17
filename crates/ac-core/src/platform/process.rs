//! Cross-platform process signal, shell resolution, and daemon detachment helpers.

/// Result of attempting to send a process control signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSignalOutcome {
    /// Signal or termination was delivered.
    Applied,
    /// Operation is not supported on this OS.
    Unsupported(&'static str),
    /// Target process was not found / already exited.
    NotFound,
}

#[cfg(unix)]
fn send_unix_signal(pid: u32, sig: libc::c_int) -> std::io::Result<ProcessSignalOutcome> {
    let Ok(pid_t) = libc::pid_t::try_from(pid) else {
        return Ok(ProcessSignalOutcome::NotFound);
    };
    if pid_t <= 0 {
        return Ok(ProcessSignalOutcome::NotFound);
    }
    let rc = unsafe { libc::kill(pid_t, sig) };
    if rc == 0 {
        Ok(ProcessSignalOutcome::Applied)
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(ProcessSignalOutcome::NotFound)
        } else {
            Err(err)
        }
    }
}

/// Pause a process (`SIGSTOP` on Unix; unsupported on non-Unix).
pub fn pause_process(pid: u32) -> std::io::Result<ProcessSignalOutcome> {
    #[cfg(unix)]
    {
        send_unix_signal(pid, libc::SIGSTOP)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Ok(ProcessSignalOutcome::Unsupported(
            "process pause (SIGSTOP) is not supported on this platform",
        ))
    }
}

/// Resume a paused process (`SIGCONT` on Unix; unsupported on non-Unix).
pub fn resume_process(pid: u32) -> std::io::Result<ProcessSignalOutcome> {
    #[cfg(unix)]
    {
        send_unix_signal(pid, libc::SIGCONT)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Ok(ProcessSignalOutcome::Unsupported(
            "process resume (SIGCONT) is not supported on this platform",
        ))
    }
}

/// Request graceful termination (`SIGTERM` on Unix; `taskkill /PID <pid> /T` on Windows).
pub fn terminate_process(pid: u32) -> std::io::Result<ProcessSignalOutcome> {
    #[cfg(unix)]
    {
        send_unix_signal(pid, libc::SIGTERM)
    }
    #[cfg(windows)]
    {
        taskkill_process(pid, false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        Ok(ProcessSignalOutcome::Unsupported(
            "process termination is not supported on this platform",
        ))
    }
}

/// Forcefully kill a process (`SIGKILL` on Unix; `taskkill /F /PID <pid> /T` on Windows).
pub fn force_kill_process(pid: u32) -> std::io::Result<ProcessSignalOutcome> {
    #[cfg(unix)]
    {
        send_unix_signal(pid, libc::SIGKILL)
    }
    #[cfg(windows)]
    {
        taskkill_process(pid, true)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        Ok(ProcessSignalOutcome::Unsupported(
            "process kill is not supported on this platform",
        ))
    }
}

#[cfg(windows)]
fn taskkill_process(pid: u32, force: bool) -> std::io::Result<ProcessSignalOutcome> {
    if pid == 0 {
        return Ok(ProcessSignalOutcome::NotFound);
    }
    let mut cmd = std::process::Command::new("taskkill");
    if force {
        cmd.arg("/F");
    }
    cmd.args(["/PID", &pid.to_string(), "/T"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = cmd.status()?;
    if status.success() {
        Ok(ProcessSignalOutcome::Applied)
    } else {
        Ok(ProcessSignalOutcome::NotFound)
    }
}

/// Return the default interactive shell for the host OS.
pub fn default_shell() -> String {
    #[cfg(unix)]
    {
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_string())
    }
    #[cfg(windows)]
    {
        std::env::var("COMSPEC")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "cmd.exe".to_string())
    }
    #[cfg(not(any(unix, windows)))]
    {
        "/bin/sh".to_string()
    }
}

/// Build arguments to execute a single shell command with `shell`.
pub fn shell_command_args(shell: &str, command: &str) -> Vec<String> {
    let file_name = shell
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(shell)
        .to_ascii_lowercase();
    if file_name == "cmd" || file_name == "cmd.exe" {
        vec!["/C".to_string(), command.to_string()]
    } else if file_name == "powershell"
        || file_name == "powershell.exe"
        || file_name == "pwsh"
        || file_name == "pwsh.exe"
    {
        vec!["-Command".to_string(), command.to_string()]
    } else {
        vec!["-c".to_string(), command.to_string()]
    }
}

/// Configure a `Command` to spawn as a detached background daemon.
pub fn configure_detached_daemon(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_command_args_handles_unix_and_windows_shells() {
        assert_eq!(
            shell_command_args("/bin/bash", "echo hi"),
            vec!["-c", "echo hi"]
        );
        assert_eq!(
            shell_command_args(r"C:\Windows\System32\cmd.exe", "echo hi"),
            vec!["/C", "echo hi"]
        );
        assert_eq!(
            shell_command_args("powershell.exe", "Write-Host hi"),
            vec!["-Command", "Write-Host hi"]
        );
    }

    #[test]
    fn signal_outcome_on_zero_and_spawned_child() {
        #[cfg(unix)]
        {
            assert_eq!(pause_process(0).unwrap(), ProcessSignalOutcome::NotFound);
            assert_eq!(resume_process(0).unwrap(), ProcessSignalOutcome::NotFound);
        }
        #[cfg(not(unix))]
        {
            assert!(matches!(
                pause_process(0).unwrap(),
                ProcessSignalOutcome::Unsupported(_)
            ));
            assert!(matches!(
                resume_process(0).unwrap(),
                ProcessSignalOutcome::Unsupported(_)
            ));
        }
        assert_eq!(
            terminate_process(0).unwrap(),
            ProcessSignalOutcome::NotFound
        );
        assert_eq!(
            force_kill_process(0).unwrap(),
            ProcessSignalOutcome::NotFound
        );

        #[cfg(unix)]
        {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 30"])
                .spawn()
                .unwrap();
            let pid = child.id();
            assert_eq!(pause_process(pid).unwrap(), ProcessSignalOutcome::Applied);
            assert_eq!(resume_process(pid).unwrap(), ProcessSignalOutcome::Applied);
            assert_eq!(
                terminate_process(pid).unwrap(),
                ProcessSignalOutcome::Applied
            );
            let _ = child.wait();
            assert_eq!(
                force_kill_process(pid).unwrap(),
                ProcessSignalOutcome::NotFound
            );
        }
    }
}
