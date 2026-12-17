//! Integration tests for Milestone 2:
//! - Claude Code multi-account profile isolation (`ADR-014`)
//! - Kernel-enforced sandboxing (`bwrap` & Linux Landlock) for structured & PTY adapters
//! - `remove_account` cleanup, `doctor` checks, and `daemon.status` capabilities

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::{
        claude::{ClaudeAdapter, ClaudeConfig, ClaudeMode},
        AdapterFactory, CompositeAdapterFactory,
    },
    agy_launch::AgyLaunchOptions,
    claude_auth::{
        is_claude_provider, prepare_claude_profile, resolve_credential, save_claude_api_key,
        save_claude_oauth_profile, ResolvedClaudeCredential,
    },
    doctor::{Doctor, DoctorOpts},
    event_store::EventStore,
    ipc::IpcServer,
    platform::ipc::{split_stream, IpcStream},
    sandbox::{
        bwrap_available, landlock_abi_version, resolve_agentcontrold_bin, SandboxBackend,
        SandboxCapabilities, SandboxPolicy,
    },
    session::manager::SessionManager,
    types::{Account, AdapterEvent, ApiRequest, ApiResponse, Id, SessionContext},
};

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct ScopedEnv {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl ScopedEnv {
    fn new() -> Self {
        Self { saved: Vec::new() }
    }

    fn set(&mut self, k: &str, v: impl AsRef<std::ffi::OsStr>) {
        if !self.saved.iter().any(|(key, _)| key == k) {
            self.saved.push((k.to_string(), std::env::var_os(k)));
        }
        unsafe { std::env::set_var(k, v) };
    }

    fn remove(&mut self, k: &str) {
        if !self.saved.iter().any(|(key, _)| key == k) {
            self.saved.push((k.to_string(), std::env::var_os(k)));
        }
        unsafe { std::env::remove_var(k) };
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..).rev() {
            match v {
                Some(val) => unsafe { std::env::set_var(&k, val) },
                None => unsafe { std::env::remove_var(&k) },
            }
        }
    }
}

struct IsolatedEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
    _env: ScopedEnv,
    tmp: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    cache: PathBuf,
}

impl IsolatedEnv {
    fn new() -> Self {
        let guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config = tmp.path().join("xdg_config");
        let data = tmp.path().join("xdg_data");
        let cache = tmp.path().join("xdg_cache");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let mut env = ScopedEnv::new();
        env.set("HOME", &home);
        env.set("XDG_CONFIG_HOME", &config);
        env.set("XDG_DATA_HOME", &data);
        env.set("XDG_CACHE_HOME", &cache);
        env.set("AGENTCONTROLD_BIN", env!("CARGO_BIN_EXE_agentcontrold"));

        Self {
            _guard: guard,
            _env: env,
            tmp,
            home,
            config,
            data,
            cache,
        }
    }

    fn ac_config(&self) -> PathBuf {
        self.config.join("agentcontrol")
    }
}

async fn collect_output(rx: &mut mpsc::Receiver<AdapterEvent>) -> (String, Option<i32>) {
    let mut out = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return (out, None);
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(AdapterEvent::OutputChunk { text, .. })) => {
                out.push_str(&text);
                out.push('\n');
            }
            Ok(Some(AdapterEvent::Completed { .. })) => return (out, Some(0)),
            Ok(Some(AdapterEvent::Crashed { exit_code, reason })) => {
                if let Some(r) = reason {
                    out.push_str(&format!("[crashed: {r}]\n"));
                }
                return (out, exit_code);
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return (out, None),
        }
    }
}

fn clean_output_for_match(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1B {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }
        let ch = raw[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch != '\r' && ch != '\n' {
            out.push(if ch == '\\' { '/' } else { ch });
        }
    }
    out
}

#[cfg(windows)]
fn contains_windows_path(clean: &str, forward: &str) -> bool {
    let clean_lower = clean.to_ascii_lowercase();
    let fwd_lower = forward.to_ascii_lowercase();
    if clean_lower.contains(&fwd_lower) {
        return true;
    }
    let b = fwd_lower.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let msys = format!("/{}{}", b[0] as char, &fwd_lower[2..]);
        if clean_lower.contains(&msys) {
            return true;
        }
    }
    false
}

fn contains_path(haystack: &str, expected: &Path) -> bool {
    let clean = clean_output_for_match(haystack);
    let forward = expected.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        clean.contains(&forward) || contains_windows_path(&clean, &forward)
    }
    #[cfg(not(windows))]
    {
        clean.contains(&forward)
    }
}

#[tokio::test]
async fn claude_profile_isolation_and_ambient_stripping() {
    let mut iso = IsolatedEnv::new();
    // Create host Claude & non-Claude files in real HOME
    fs::create_dir_all(iso.home.join(".claude")).unwrap();
    fs::write(iso.home.join(".claude/credentials.json"), "HOST_SECRET").unwrap();
    fs::write(iso.home.join(".claude.json"), "{\"host\":true}").unwrap();
    fs::write(iso.home.join(".claude.json.backup"), "backup").unwrap();
    fs::create_dir_all(iso.home.join(".anthropic")).unwrap();
    fs::write(iso.home.join(".gitconfig"), "[user]\nname=Tester\n").unwrap();

    // Inject conflicting ambient Claude env vars
    iso._env.set("ANTHROPIC_API_KEY", "sk-ambient-bleed");
    iso._env.set("ANTHROPIC_AUTH_TOKEN", "oauth-ambient-bleed");
    iso._env
        .set("CLAUDE_CODE_OAUTH_TOKEN", "code-ambient-bleed");
    iso._env.set("CLAUDE_CONFIG_DIR", "/tmp/host-claude-dir");

    let cref1 = save_claude_api_key("Work Claude", "sk-ant-acct1-real").unwrap();
    let cref2 = save_claude_oauth_profile("Personal Claude").unwrap();
    let aid1 = Id::from("acct_claude_1");
    let aid2 = Id::from("acct_claude_2");

    let ws = iso.tmp.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();

    // Verify prepare_claude_profile directly
    let prep1 = prepare_claude_profile(&aid1, Some(&cref1)).unwrap();
    assert!(prep1.claude_config_dir.is_dir());
    assert!(!fs::symlink_metadata(&prep1.claude_config_dir)
        .unwrap()
        .file_type()
        .is_symlink());
    for excluded in [".claude.json", ".claude.json.backup", ".anthropic"] {
        assert!(!prep1.profile_dir.join(excluded).exists());
    }
    assert!(prep1.profile_dir.join(".gitconfig").exists());
    assert_eq!(
        prep1.envs.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-ant-acct1-real")
    );

    // Structured mode spawn for account 1 (API key)
    let script = r#"
printf '{"type":"output","text":"HOME=%s"}\n' "$HOME"
printf '{"type":"output","text":"CLAUDE_CFG=%s"}\n' "$CLAUDE_CONFIG_DIR"
printf '{"type":"output","text":"ACCT=%s"}\n' "$AGENTCONTROL_ACCOUNT_ID"
printf '{"type":"output","text":"DBUS=%s"}\n' "$DBUS_SESSION_BUS_ADDRESS"
printf '{"type":"output","text":"KEY=%s"}\n' "${ANTHROPIC_API_KEY:-UNSET}"
printf '{"type":"output","text":"AUTH_TOK=%s"}\n' "${ANTHROPIC_AUTH_TOKEN:-UNSET}"
printf '{"type":"output","text":"CODE_TOK=%s"}\n' "${CLAUDE_CODE_OAUTH_TOKEN:-UNSET}"
"#;
    let cfg = ClaudeConfig::custom("sh", vec!["-c".into(), script.into()]);
    let ctx1 = SessionContext::new(Id::new(), "test".into(), "claude-code".into())
        .with_workspace(ws.to_string_lossy().as_ref())
        .with_account(aid1.clone(), &cref1);
    let (tx1, mut rx1) = mpsc::channel(64);
    let _h1 = ClaudeAdapter::spawn(&ctx1, cfg.clone(), tx1).unwrap();
    let (out1, code1) = collect_output(&mut rx1).await;
    assert_eq!(code1, Some(0), "output: {out1}");
    assert!(
        contains_path(&out1, &prep1.profile_dir),
        "expected profile_dir {} in output: {out1}",
        prep1.profile_dir.display()
    );
    assert!(
        contains_path(&out1, &prep1.claude_config_dir),
        "expected claude_config_dir {} in output: {out1}",
        prep1.claude_config_dir.display()
    );
    assert!(out1.contains("ACCT=acct_claude_1"));
    #[cfg(unix)]
    assert!(out1.contains("DBUS=disabled:"));
    #[cfg(windows)]
    assert_eq!(
        prep1.envs.get("USERPROFILE").map(String::as_str),
        Some(prep1.profile_dir.to_string_lossy().as_ref())
    );
    assert!(out1.contains("KEY=sk-ant-acct1-real"));
    assert!(out1.contains("AUTH_TOK=UNSET"));
    assert!(out1.contains("CODE_TOK=UNSET"));

    // PTY mode spawn for account 2 (oauth_profile: ambient key MUST be stripped!)
    let pty_script = r#"
echo "HOME2=[$HOME]"
echo "CLAUDE_CFG2=[$CLAUDE_CONFIG_DIR]"
echo "KEY2=[${ANTHROPIC_API_KEY:-UNSET}]"
echo "AUTH_TOK2=[${ANTHROPIC_AUTH_TOKEN:-UNSET}]"
"#;
    let pty_cfg =
        ClaudeConfig::custom("sh", vec!["-c".into(), pty_script.into()]).with_mode(ClaudeMode::Pty);
    let mut ctx2 = SessionContext::new(Id::new(), "test".into(), "claude-code".into())
        .with_workspace(ws.to_string_lossy().as_ref())
        .with_account(aid2.clone(), &cref2);
    ctx2.agent_config = Some(serde_json::json!({ "initial_rows": 24, "initial_cols": 240 }));
    let (tx2, mut rx2) = mpsc::channel(64);
    let _h2 = ClaudeAdapter::spawn(&ctx2, pty_cfg, tx2).unwrap();
    let (out2, code2) = collect_output(&mut rx2).await;
    assert_eq!(code2, Some(0), "output: {out2}");
    let prof2 = iso.ac_config().join("profiles").join(&aid2.0);
    let clean_out2 = clean_output_for_match(&out2);
    assert!(
        contains_path(&clean_out2, &prof2),
        "expected prof2 {} in pty output: {clean_out2}",
        prof2.display()
    );
    assert!(
        contains_path(&clean_out2, &prof2.join(".claude")),
        "expected prof2/.claude in pty output: {clean_out2}"
    );
    assert!(
        clean_out2.contains("KEY2=[UNSET]"),
        "ambient key leaked: {clean_out2}"
    );
    assert!(
        clean_out2.contains("AUTH_TOK2=[UNSET]"),
        "ambient auth leaked: {clean_out2}"
    );
}

#[tokio::test]
async fn claude_ref_none_legacy_and_env_refs() {
    let mut iso = IsolatedEnv::new();
    iso._env.remove("ANTHROPIC_API_KEY");
    iso._env.set("CUSTOM_CLAUDE_ENV_KEY", "sk-from-env-var");

    // Backward compatible refs never inject literal "ref:..."
    assert_eq!(
        resolve_credential(Some("ref:none"), "legacy").unwrap(),
        ResolvedClaudeCredential::HostManaged
    );
    assert_eq!(
        resolve_credential(Some("ref:ipc1"), "legacy").unwrap(),
        ResolvedClaudeCredential::HostManaged
    );
    assert_eq!(
        resolve_credential(Some("env:CUSTOM_CLAUDE_ENV_KEY"), "env-acct").unwrap(),
        ResolvedClaudeCredential::ApiKey("sk-from-env-var".into())
    );
    assert!(resolve_credential(Some("env:MISSING_VAR_XYZ"), "env-acct").is_err());
    assert!(resolve_credential(Some("ref:claude:nonexistent"), "missing").is_err());

    let factory = CompositeAdapterFactory::new();
    let ctx_none = SessionContext::new(Id::new(), "t".into(), "claude-code".into())
        .with_credential_ref("ref:none");
    assert!(factory.preflight(&ctx_none).is_ok());

    let ctx_bad = SessionContext::new(Id::new(), "t".into(), "claude-code".into())
        .with_credential_ref("ref:claude:doesnotexist");
    assert!(factory.preflight(&ctx_bad).is_err());

    // Spawn without account_id and with ref:none -> ANTHROPIC_API_KEY must NOT be "ref:none"
    let ws = iso.tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let cfg = ClaudeConfig::custom(
        "sh",
        vec![
            "-c".into(),
            r#"printf '{"type":"output","text":"KEY=%s"}\n' "${ANTHROPIC_API_KEY:-UNSET}""#.into(),
        ],
    );
    let ctx = SessionContext::new(Id::new(), "t".into(), "claude".into())
        .with_workspace(ws.to_string_lossy().as_ref())
        .with_credential_ref("ref:none");
    let (tx, mut rx) = mpsc::channel(32);
    let _h = ClaudeAdapter::spawn(&ctx, cfg, tx).unwrap();
    let (out, code) = collect_output(&mut rx).await;
    assert_eq!(code, Some(0));
    assert!(out.contains("KEY=UNSET"), "unexpected key injection: {out}");
}

#[tokio::test]
async fn claude_auto_select_and_remove_account_cleanup() {
    let iso = IsolatedEnv::new();
    let cref = save_claude_api_key("Auto Claude", "sk-ant-auto").unwrap();
    let cred_file = ac_core::claude_auth::credential_path(&cref).unwrap();
    assert!(cred_file.is_file());

    let acct_store = AccountStore::open(&iso.data.join("accounts.db")).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let acct = Account::new(
        "Auto Claude".into(),
        "anthropic".into(), // test provider alias!
        vec!["claude".into(), "claude-code".into()],
        cref.clone(),
        2,
        vec![],
    );
    let aid = acct_mgr.register(acct).unwrap();
    assert!(is_claude_provider("anthropic"));
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let ws = iso.tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let cfg = ClaudeConfig::custom(
        "sh",
        vec![
            "-c".into(),
            r#"printf '{"type":"output","text":"ACCT=%s"}\n' "$AGENTCONTROL_ACCOUNT_ID""#.into(),
        ],
    );
    let factory = CompositeAdapterFactory::new().with_claude_config(cfg);

    let event_store = EventStore::open_in_memory().unwrap();
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (event_tx, _) = broadcast::channel(64);
    let mgr = SessionManager::new(event_store, cmd_rx, event_tx.clone(), 1, Box::new(factory))
        .with_account_manager_handle(acct_handle.clone());

    let sock_path = iso.tmp.path().join("test.sock");
    let mgr_handle = ac_core::session::manager::SessionManagerHandle::new(cmd_tx);
    let server = IpcServer::bind(&sock_path, mgr_handle.clone(), event_tx)
        .unwrap()
        .with_account_manager(acct_handle.clone());
    let srv_task = tokio::spawn(async move { server.run().await });
    tokio::spawn(async move { mgr.run().await });

    // Create session WITHOUT explicit account_id; auto-select / spawn_adapter selects it
    let sid = mgr_handle
        .create_with_launch(
            "auto select claude".into(),
            "claude-code".into(),
            None,
            None,
            Some(AgyLaunchOptions {
                working_dir: Some(ws.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    mgr_handle.start(sid.clone()).await.unwrap();
    let profile_dir = iso.ac_config().join("profiles").join(&aid.0);
    // Wait briefly until session finishes
    for _ in 0..40 {
        let sess = mgr_handle.get(sid.clone()).await.unwrap().unwrap();
        if sess.state.is_terminal() {
            assert_eq!(sess.account_id.as_ref(), Some(&aid));
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(profile_dir.is_dir());

    // Now remove the "anthropic" account via IPC and verify atomic cleanup of profile + cred file
    let stream = IpcStream::connect(&sock_path).await.unwrap();
    let (rh, mut wh) = split_stream(stream);
    let req = ApiRequest {
        v: 1,
        id: "rm-1".into(),
        cmd: "account.remove".into(),
        params: serde_json::json!({ "account_id": aid.0 }),
    };
    wh.write_all((serde_json::to_string(&req).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(rh).lines();
    let line = lines.next_line().await.unwrap().unwrap();
    let resp: ApiResponse = serde_json::from_str(&line).unwrap();
    assert!(resp.ok, "remove_account failed: {:?}", resp.error);
    assert!(!profile_dir.exists(), "profile dir should be deleted");
    assert!(!cred_file.exists(), "credential file should be deleted");

    srv_task.abort();
}

#[tokio::test]
async fn doctor_checks_claude_accounts_and_sandbox_capabilities() {
    let iso = IsolatedEnv::new();
    let cref = save_claude_api_key("Doctor Claude", "sk-ant-doc-secret").unwrap();

    let store = AccountStore::open(&iso.data.join("accounts.db")).unwrap();
    let mut mgr = AccountManager::new(store).unwrap();
    let acct = Account::new(
        "Doctor Claude".into(),
        "claude".into(),
        vec!["claude".into()],
        cref.clone(),
        2,
        vec![],
    );
    let aid = mgr.register(acct).unwrap();
    prepare_claude_profile(&aid, Some(&cref)).unwrap();

    let opts = DoctorOpts {
        deep: true,
        json: false,
        config_dir: Some(iso.ac_config()),
        data_dir: Some(iso.data.clone()),
        cache_dir: Some(iso.cache.clone()),
        home_dir: Some(iso.home.clone()),
        socket_path: Some(iso.tmp.path().join("nonexistent.sock")),
        agy_bin: None,
    };
    let (report, rendered) = Doctor::new(opts).execute().await;
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.id == format!("profile.{}", aid.0) && c.status.is_pass()),
        "checks: {:?}",
        report.checks
    );
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.id == format!("credential.{}", aid.0) && c.status.is_pass()),
        "checks: {:?}",
        report.checks
    );
    assert!(report.checks.iter().any(|c| c.id == "sandbox.capabilities"));
    assert!(!rendered.contains("sk-ant-doc-secret"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_bwrap_and_landlock_enforcement() {
    use ac_core::adapter::pty::{GenericPtyAdapter, PtyConfig};
    let iso = IsolatedEnv::new();
    let ws = iso.tmp.path().join("ws");
    let outside = iso.tmp.path().join("outside");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let creds_dir = iso.ac_config().join("credentials");
    fs::create_dir_all(&creds_dir).unwrap();
    let cred_secret = creds_dir.join("claude_secret.json");
    fs::write(&cred_secret, "TOP_SECRET_CRED").unwrap();

    fs::create_dir_all(iso.home.join(".ssh")).unwrap();
    let ssh_secret = iso.home.join(".ssh/id_rsa");
    fs::write(&ssh_secret, "SSH_PRIVATE_KEY").unwrap();

    let mut backends = Vec::new();
    if bwrap_available().is_some() {
        backends.push((SandboxBackend::Bubblewrap, "bwrap"));
    }
    if landlock_abi_version().is_some() {
        backends.push((SandboxBackend::Landlock, "landlock"));
    }
    assert!(
        !backends.is_empty(),
        "expected at least one kernel sandbox backend on Linux test host"
    );

    for (backend, expected_env) in backends {
        let policy = SandboxPolicy {
            enabled: true,
            backend,
            strict: true,
            allow_network: true,
            extra_ro_paths: vec![],
            extra_rw_paths: vec![],
        };

        // 1. Structured mode (tokio::process::Command)
        let script = format!(
            r#"
set -e
printf '{{"type":"output","text":"SB=%s"}}\n' "$AGENTCONTROL_SANDBOX"
echo "ok" > "{ws}/allowed_{expected_env}.txt"
echo "tmp" > "$TMPDIR/tmp_ok_{expected_env}.txt"
if (echo "bad" > "{outside}/escape_{expected_env}.txt") 2>/dev/null; then
  echo "ESCAPE_WRITE_SUCCEEDED"
  exit 1
fi
if cat "{cred_secret}" >/dev/null 2>&1; then
  echo "CRED_READ_SUCCEEDED"
  exit 1
fi
if cat "{ssh_secret}" >/dev/null 2>&1; then
  echo "SSH_READ_SUCCEEDED"
  exit 1
fi
printf '{{"type":"output","text":"ENFORCED_%s"}}\n' "{expected_env}"
"#,
            ws = ws.display(),
            outside = outside.display(),
            cred_secret = cred_secret.display(),
            ssh_secret = ssh_secret.display(),
        );
        let cfg = ClaudeConfig::custom("sh", vec!["-c".into(), script])
            .with_sandbox_policy(policy.clone());
        let ctx = SessionContext::new(Id::new(), "sb test".into(), "claude-code".into())
            .with_workspace(ws.to_string_lossy().as_ref());
        let (tx, mut rx) = mpsc::channel(64);
        let _h = ClaudeAdapter::spawn(&ctx, cfg, tx).unwrap();
        let (out, code) = collect_output(&mut rx).await;
        assert_eq!(code, Some(0), "backend {expected_env} failed: {out}");
        assert!(out.contains(&format!("SB={expected_env}")), "out: {out}");
        assert!(
            out.contains(&format!("ENFORCED_{expected_env}")),
            "out: {out}"
        );
        assert!(ws.join(format!("allowed_{expected_env}.txt")).is_file());
        assert!(!outside.join(format!("escape_{expected_env}.txt")).exists());

        // 2. PTY mode (portable_pty::CommandBuilder)
        if backend != SandboxBackend::Landlock || resolve_agentcontrold_bin().is_some() {
            let pty_script = format!(
                r#"
echo "PTY_SB=$AGENTCONTROL_SANDBOX"
echo "ok" > "{ws}/pty_ok_{expected_env}.txt"
if (echo "bad" > "{outside}/pty_escape_{expected_env}.txt") 2>/dev/null; then
  echo "PTY_ESCAPE_SUCCEEDED"
  exit 1
fi
if cat "{cred_secret}" >/dev/null 2>&1; then
  echo "PTY_CRED_SUCCEEDED"
  exit 1
fi
echo "PTY_ENFORCED_{expected_env}"
"#,
                ws = ws.display(),
                outside = outside.display(),
                cred_secret = cred_secret.display(),
            );
            let pty_cfg = PtyConfig::new("sh")
                .with_args(["-c", &pty_script])
                .with_sandbox_policy(policy.clone());
            let pty_ctx = SessionContext::new(Id::new(), "pty sb".into(), "generic-pty".into())
                .with_workspace(ws.to_string_lossy().as_ref());
            let (ptx, mut prx) = mpsc::channel(64);
            let _ph = GenericPtyAdapter::spawn(&pty_ctx, pty_cfg, ptx).unwrap();
            let (pout, pcode) = collect_output(&mut prx).await;
            assert_eq!(pcode, Some(0), "pty backend {expected_env} failed: {pout}");
            assert!(
                pout.contains(&format!("PTY_SB={expected_env}")),
                "pout: {pout}"
            );
            assert!(
                pout.contains(&format!("PTY_ENFORCED_{expected_env}")),
                "pout: {pout}"
            );
            assert!(!outside
                .join(format!("pty_escape_{expected_env}.txt"))
                .exists());
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_worktree_git_and_workspace_none() {
    let iso = IsolatedEnv::new();
    let repo = iso.tmp.path().join("repo");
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

    let policy = SandboxPolicy {
        enabled: true,
        backend: SandboxBackend::Auto,
        strict: true,
        ..Default::default()
    };

    // 1. Worktree .git write access
    let wt_script = format!(
        r#"
set -e
echo "ref" > "{}/test_lock"
printf '{{"type":"output","text":"WT_GIT_OK"}}\n'
"#,
        repo_git.display()
    );
    let wt_cfg = ClaudeConfig::custom("sh", vec!["-c".into(), wt_script])
        .with_sandbox_policy(policy.clone());
    let wt_ctx = SessionContext::new(Id::new(), "wt".into(), "claude-code".into())
        .with_workspace(ws.to_string_lossy().as_ref());
    let (tx, mut rx) = mpsc::channel(32);
    let _h = ClaudeAdapter::spawn(&wt_ctx, wt_cfg, tx).unwrap();
    let (out, code) = collect_output(&mut rx).await;
    assert_eq!(code, Some(0), "worktree sandbox failed: {out}");
    assert!(out.contains("WT_GIT_OK"));
    assert!(repo_git.join("test_lock").is_file());

    // 2. workspace_path == None -> cwd is session_tmp_dir, real HOME is NOT writable
    let sid = Id::from("sess_no_ws");
    let none_script = format!(
        r#"
set -e
printf '{{"type":"output","text":"PWD=%s"}}\n' "$(pwd)"
echo "tmp" > "local_ok.txt"
if (echo "bad" > "{}/escape_home.txt") 2>/dev/null; then
  echo "HOME_WRITE_ESCAPED"
  exit 1
fi
printf '{{"type":"output","text":"NONE_WS_OK"}}\n'
"#,
        iso.home.display()
    );
    let none_cfg =
        ClaudeConfig::custom("sh", vec!["-c".into(), none_script]).with_sandbox_policy(policy);
    let none_ctx = SessionContext::new(sid.clone(), "no ws".into(), "claude-code".into());
    let (ntx, mut nrx) = mpsc::channel(32);
    let _nh = ClaudeAdapter::spawn(&none_ctx, none_cfg, ntx).unwrap();
    let (nout, ncode) = collect_output(&mut nrx).await;
    assert_eq!(ncode, Some(0), "no-ws sandbox failed: {nout}");
    assert!(nout.contains("NONE_WS_OK"));
    let expected_tmp = iso.cache.join("agentcontrol/sandbox-tmp").join(&sid.0);
    assert!(nout.contains(&format!(
        "PWD={}",
        fs::canonicalize(&expected_tmp).unwrap().display()
    )));
    assert!(!iso.home.join("escape_home.txt").exists());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn sandbox_strict_rejected_on_non_linux_and_capabilities_detected() {
    let caps = SandboxCapabilities::detect();
    assert_eq!(caps.platform, std::env::consts::OS);
    assert!(caps.bwrap_path.is_none());
    assert!(caps.landlock_abi.is_none());
    let strict_policy = SandboxPolicy {
        enabled: true,
        backend: SandboxBackend::Auto,
        strict: true,
        ..Default::default()
    };
    assert!(ac_core::sandbox::validate_policy_for_launch(&strict_policy, true).is_err());
}

#[test]
fn agy_sandbox_flag_decoupled_and_capabilities_detected() {
    let opts = AgyLaunchOptions {
        sandbox: true,
        sandbox_policy: Some(SandboxPolicy {
            enabled: true,
            backend: SandboxBackend::Landlock,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(opts.args(), vec!["--sandbox"]);
    let json = serde_json::to_value(&opts).unwrap();
    let parsed = AgyLaunchOptions::from_agent_config(Some(&json));
    assert_eq!(parsed, opts);

    let caps = SandboxCapabilities::detect();
    assert_eq!(caps.platform, std::env::consts::OS);
    #[cfg(target_os = "linux")]
    assert!(caps.any_available());
    let _ = Path::new("/tmp");
}

#[tokio::test]
async fn sandbox_symlinked_program_and_helper_discovery_and_daemon_status() {
    let mut iso = IsolatedEnv::new();
    // Ensure Cargo builds the sibling `agentcontrold` binary while clearing
    // AGENTCONTROLD_BIN to verify resolve_agentcontrold_bin discovers it in
    // target/debug and never returns the test runner binary.
    let _ = env!("CARGO_BIN_EXE_agentcontrold");
    iso._env.remove("AGENTCONTROLD_BIN");
    let helper = resolve_agentcontrold_bin().expect("agentcontrold should be discoverable");
    assert_eq!(
        helper.file_name().and_then(|n| n.to_str()),
        Some(if cfg!(windows) {
            "agentcontrold.exe"
        } else {
            "agentcontrold"
        })
    );

    // Create a symlinked program binary outside workspace (e.g. ~/.local/bin/tool -> ~/.nvm/bin/tool_real)
    let real_dir = iso.tmp.path().join("nvm/v22/bin");
    let link_dir = iso.tmp.path().join("local_bin");
    let ws = iso.tmp.path().join("ws");
    fs::create_dir_all(&real_dir).unwrap();
    fs::create_dir_all(&link_dir).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let real_bin = real_dir.join("fake_claude_real");
    fs::write(
        &real_bin,
        "#!/bin/sh\nprintf '{\"type\":\"output\",\"text\":\"SYMLINK_PROG_OK\"}\\n'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&real_bin, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&real_bin, link_dir.join("fake_claude")).unwrap();
    }

    let link_prog = link_dir.join("fake_claude");
    for backend in [SandboxBackend::Bubblewrap, SandboxBackend::Landlock] {
        if backend == SandboxBackend::Bubblewrap && bwrap_available().is_none() {
            continue;
        }
        if backend == SandboxBackend::Landlock && landlock_abi_version().is_none() {
            continue;
        }
        let policy = SandboxPolicy {
            enabled: true,
            backend,
            strict: true,
            ..Default::default()
        };
        let cfg = ClaudeConfig::custom(link_prog.to_string_lossy().into_owned(), vec![])
            .with_sandbox_policy(policy);
        let ctx = SessionContext::new(Id::new(), "sym".into(), "claude-code".into())
            .with_workspace(ws.to_string_lossy().as_ref());
        let (tx, mut rx) = mpsc::channel(16);
        let _h = ClaudeAdapter::spawn(&ctx, cfg, tx).unwrap();
        let (out, code) = collect_output(&mut rx).await;
        assert_eq!(
            code,
            Some(0),
            "symlinked prog failed for {backend:?}: {out}"
        );
        assert!(out.contains("SYMLINK_PROG_OK"), "out: {out}");
    }

    // Verify daemon.status includes sandbox_capabilities
    let event_store = EventStore::open_in_memory().unwrap();
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (event_tx, _) = broadcast::channel(16);
    let factory = CompositeAdapterFactory::new();
    let mgr = SessionManager::new(event_store, cmd_rx, event_tx.clone(), 1, Box::new(factory));
    let mgr_handle = ac_core::session::manager::SessionManagerHandle::new(cmd_tx);
    let sock_path = iso.tmp.path().join("status.sock");
    let server = IpcServer::bind(&sock_path, mgr_handle, event_tx).unwrap();
    let srv_task = tokio::spawn(async move { server.run().await });
    tokio::spawn(async move { mgr.run().await });

    let stream = IpcStream::connect(&sock_path).await.unwrap();
    let (rh, mut wh) = split_stream(stream);
    let req = ApiRequest {
        v: 1,
        id: "st-1".into(),
        cmd: "daemon.status".into(),
        params: serde_json::json!({}),
    };
    wh.write_all((serde_json::to_string(&req).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(rh).lines();
    let resp: ApiResponse =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(resp.ok);
    let res = resp.result.unwrap();
    assert!(res.get("sandbox_capabilities").is_some());
    assert_eq!(
        res["sandbox_capabilities"]["platform"].as_str(),
        Some(std::env::consts::OS)
    );

    srv_task.abort();
}

#[test]
fn claude_removal_staging_rollback_and_commit() {
    let _iso = IsolatedEnv::new();
    let aid = Id::from("acct_stage_test");
    let cref = save_claude_api_key("Stage Test", "sk-ant-stage").unwrap();
    let cred_path = ac_core::claude_auth::credential_path(&cref).unwrap();
    let prof = prepare_claude_profile(&aid, Some(&cref)).unwrap();
    assert!(prof.profile_dir.is_dir());
    assert!(cred_path.is_file());

    // Rollback restores both profile dir and credential file
    let mut staging = ac_core::claude_auth::stage_account_removal(&aid, &cref).unwrap();
    assert!(!prof.profile_dir.exists());
    assert!(!cred_path.exists());
    staging.rollback();
    assert!(prof.profile_dir.is_dir());
    assert!(cred_path.is_file());

    // Commit permanently deletes both
    let staging2 = ac_core::claude_auth::stage_account_removal(&aid, &cref).unwrap();
    let errs = staging2.commit();
    assert!(errs.is_empty(), "cleanup errors: {errs:?}");
    assert!(!prof.profile_dir.exists());
    assert!(!cred_path.exists());
}

#[test]
fn claude_profile_excludes_all_dot_claude_and_anthropic_entries() {
    let iso = IsolatedEnv::new();
    // Claude Code writes timestamped backup files, temp files, and lock files under $HOME.
    fs::write(
        iso.home.join(".claude.json.backup.1734000000"),
        "{\"oauthAccount\":{\"emailAddress\":\"host@example.com\"}}",
    )
    .unwrap();
    fs::write(iso.home.join(".claude.json.tmp"), "{\"host\":true}").unwrap();
    fs::create_dir_all(iso.home.join(".claude-server")).unwrap();
    fs::write(iso.home.join(".anthropic_history"), "host_history").unwrap();
    fs::write(iso.home.join(".gitconfig"), "[user]\nname=Safe\n").unwrap();

    let cref = save_claude_oauth_profile("Wildcard Exclusion").unwrap();
    let aid = Id::from("acct_wildcard_excl");
    let prep = prepare_claude_profile(&aid, Some(&cref)).unwrap();

    assert!(prep.profile_dir.join(".gitconfig").exists());
    for host_claude_entry in [
        ".claude.json.backup.1734000000",
        ".claude.json.tmp",
        ".claude-server",
        ".anthropic_history",
    ] {
        assert!(
            fs::symlink_metadata(prep.profile_dir.join(host_claude_entry)).is_err(),
            "host Claude/Anthropic entry '{host_claude_entry}' leaked into isolated profile {}",
            prep.profile_dir.display()
        );
    }
}
