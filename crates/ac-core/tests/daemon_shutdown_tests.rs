#[cfg(unix)]
#[tokio::test]
async fn test_daemon_graceful_shutdown_on_sigterm() {
    use std::io::Write;
    use std::time::Duration;

    let bin_path = env!("CARGO_BIN_EXE_agentcontrold");
    let tmp = tempfile::tempdir().unwrap();
    let socket_path = tmp.path().join("daemon.sock");
    let db_path = tmp.path().join("events.db");
    let config_path = tmp.path().join("config.toml");

    let config_content = format!(
        r#"
socket_path = "{}"
db_path = "{}"
ws_enabled = false
web_enabled = false
"#,
        socket_path.display(),
        db_path.display()
    );

    let mut config_file = std::fs::File::create(&config_path).unwrap();
    config_file.write_all(config_content.as_bytes()).unwrap();
    drop(config_file);

    let mut child = std::process::Command::new(bin_path)
        .env("AC_CONFIG", &config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("Failed to spawn agentcontrold");

    let pid = child.id() as libc::pid_t;

    // Wait until socket file is created and listening
    let mut ready = false;
    for _ in 0..50 {
        if socket_path.exists() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "Daemon failed to create socket file in time");

    // Send SIGTERM
    let kill_res = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(kill_res, 0, "Failed to send SIGTERM to daemon");

    // Wait for process to exit
    let mut exited = false;
    for _ in 0..50 {
        match child.try_wait().unwrap() {
            Some(status) => {
                assert!(
                    status.success(),
                    "Daemon did not exit successfully on SIGTERM: {:?}",
                    status
                );
                exited = true;
                break;
            }
            None => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert!(exited, "Daemon did not exit after SIGTERM");

    // Verify socket file was cleaned up
    assert!(
        !socket_path.exists(),
        "IPC socket file was not removed on SIGTERM shutdown"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_daemon_graceful_shutdown_on_sigint() {
    use std::io::Write;
    use std::time::Duration;

    let bin_path = env!("CARGO_BIN_EXE_agentcontrold");
    let tmp = tempfile::tempdir().unwrap();
    let socket_path = tmp.path().join("daemon.sock");
    let db_path = tmp.path().join("events.db");
    let config_path = tmp.path().join("config.toml");

    let config_content = format!(
        r#"
socket_path = "{}"
db_path = "{}"
ws_enabled = false
web_enabled = false
"#,
        socket_path.display(),
        db_path.display()
    );

    let mut config_file = std::fs::File::create(&config_path).unwrap();
    config_file.write_all(config_content.as_bytes()).unwrap();
    drop(config_file);

    let mut child = std::process::Command::new(bin_path)
        .env("AC_CONFIG", &config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("Failed to spawn agentcontrold");

    let pid = child.id() as libc::pid_t;

    // Wait until socket file is created and listening
    let mut ready = false;
    for _ in 0..50 {
        if socket_path.exists() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "Daemon failed to create socket file in time");

    // Send SIGINT
    let kill_res = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(kill_res, 0, "Failed to send SIGINT to daemon");

    // Wait for process to exit
    let mut exited = false;
    for _ in 0..50 {
        match child.try_wait().unwrap() {
            Some(status) => {
                assert!(
                    status.success(),
                    "Daemon did not exit successfully on SIGINT: {:?}",
                    status
                );
                exited = true;
                break;
            }
            None => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert!(exited, "Daemon did not exit after SIGINT");

    // Verify socket file was cleaned up
    assert!(
        !socket_path.exists(),
        "IPC socket file was not removed on SIGINT shutdown"
    );
}

#[test]
fn test_agentcontrold_help_and_version_exit_zero_without_starting_daemon() {
    let bin_path = env!("CARGO_BIN_EXE_agentcontrold");
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.toml");
    // Corrupt config must NOT even be loaded when --help or --version is passed.
    std::fs::write(&config_path, "not = [valid toml").unwrap();

    for flag in ["--help", "-h"] {
        let out = std::process::Command::new(bin_path)
            .arg(flag)
            .env("AC_CONFIG", &config_path)
            .output()
            .expect("Failed to run agentcontrold --help");
        assert!(
            out.status.success(),
            "agentcontrold {flag} failed: {:?}",
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage: agentcontrold"), "stdout: {stdout}");
        assert!(stdout.contains("--config"), "stdout: {stdout}");
        assert!(stdout.contains("--socket"), "stdout: {stdout}");
    }

    for flag in ["--version", "-V"] {
        let out = std::process::Command::new(bin_path)
            .arg(flag)
            .env("AC_CONFIG", &config_path)
            .output()
            .expect("Failed to run agentcontrold --version");
        assert!(
            out.status.success(),
            "agentcontrold {flag} failed: {:?}",
            out.status
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "stdout: {stdout}"
        );
    }

    let bad_flag = std::process::Command::new(bin_path)
        .arg("--definitely-unknown-flag")
        .env("AC_CONFIG", &config_path)
        .output()
        .expect("Failed to run agentcontrold with invalid flag");
    assert!(!bad_flag.status.success());

    let corrupt_cfg = std::process::Command::new(bin_path)
        .arg("--config")
        .arg(&config_path)
        .output()
        .expect("Failed to run agentcontrold with corrupt config");
    assert!(
        !corrupt_cfg.status.success(),
        "corrupt config.toml must cause agentcontrold to fail instead of falling back to defaults"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_agentcontrold_config_and_socket_cli_overrides() {
    use std::time::Duration;

    let bin_path = env!("CARGO_BIN_EXE_agentcontrold");
    let tmp = tempfile::tempdir().unwrap();
    let cfg_socket = tmp.path().join("from_cfg.sock");
    let cli_socket = tmp.path().join("from_cli.sock");
    let db_path = tmp.path().join("events.db");
    let config_path = tmp.path().join("custom.toml");

    std::fs::write(
        &config_path,
        format!(
            "socket_path = \"{}\"\ndb_path = \"{}\"\nws_enabled = false\nweb_enabled = false\n",
            cfg_socket.display(),
            db_path.display()
        ),
    )
    .unwrap();

    let mut child = std::process::Command::new(bin_path)
        .arg("--config")
        .arg(&config_path)
        .arg("--socket")
        .arg(&cli_socket)
        .env_remove("AC_CONFIG")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("Failed to spawn agentcontrold");

    let pid = child.id() as libc::pid_t;
    let mut ready = false;
    for _ in 0..50 {
        if cli_socket.exists() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "Daemon failed to bind --socket override path");
    assert!(
        !cfg_socket.exists(),
        "Config socket path should be overridden by --socket"
    );

    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let mut exited = false;
    for _ in 0..50 {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(exited);
    assert!(!cli_socket.exists());
}
