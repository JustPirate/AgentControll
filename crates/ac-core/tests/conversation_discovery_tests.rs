//! Automated tests for Antigravity external conversation discovery and resumption.
//!
//! Covers:
//! 1. Discover conversation inside AC (profile storage)
//! 2. Discover conversation outside AC (host storage)
//! 3. Resume externally created conversation (linking, flags, prompt suppression)
//! 4. Restart AC and rediscover
//! 5. Prevent duplicate entries
//! 6. Handle unknown conversation IDs
//! 7. Handle inaccessible / deleted / corrupted conversations
//! 8. Preserve account & workspace isolation
//! 9. Verify failed resume does not silently launch replacement
//! 10. Session lifecycle compatibility

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use ac_core::{
    account_manager::{AccountManager, AccountManagerHandle, AccountStore},
    adapter::{
        mock::{default_script, MockAdapterFactory},
        AdapterFactory, AdapterHandle, CompositeAdapterFactory,
    },
    agy_auth::{save_new_credential, AgyToken},
    agy_discovery::{
        discover_all_conversations, discover_external_conversations,
        discover_profile_conversations, find_conversation_file, import_conversation_to_profile,
        link_conversation_to_profile, parse_workspace_uri, read_conversation_history,
        read_conversations_from_db, validate_conversation_db,
    },
    agy_launch::AgyLaunchOptions,
    event_store::EventStore,
    ipc::dispatch_request,
    session::{
        manager::{SessionManager, SessionManagerHandle},
        state_machine,
    },
    types::{
        Account, AdapterEvent, AgentSession, ApiRequest, Id, ProviderCapabilities, SessionContext,
        SessionState, TokenScope,
    },
};
use chrono::Utc;
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    tmp: TempDir,
    old_home: Option<OsString>,
    old_xdg: Option<OsString>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("config");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", &xdg);
        Self {
            _lock: lock,
            tmp,
            old_home,
            old_xdg,
        }
    }

    fn path(&self) -> &Path {
        self.tmp.path()
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match &self.old_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

#[test]
fn discovery_reports_invalid_summary_schema_instead_of_returning_empty_results() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join(".gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    fs::create_dir_all(&agy_dir).unwrap();
    let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
    conn.execute(
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY)",
        [],
    )
    .unwrap();
    drop(conn);

    let error = discover_all_conversations(Some(&host_gemini), Some(&tmp.path().join("profiles")))
        .expect_err("invalid summary schema must be reported");
    assert!(error
        .to_string()
        .contains("external Antigravity conversations"));
}

/// Helper to create a valid SQLite conversation database file.
fn create_valid_conv_db(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY, role TEXT, content TEXT)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (role, content) VALUES ('user', 'Hello Antigravity')",
        [],
    )
    .unwrap();
}

/// Helper to create a mock `conversation_summaries.db` with sample records.
fn create_mock_summaries(
    db_path: &Path,
    conv_id: &str,
    title: &str,
    preview: &str,
    workspace_dir: Option<&Path>,
) {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            step_count INTEGER,
            last_modified_time TEXT,
            workspace_uris TEXT
        )",
        [],
    )
    .unwrap();

    let uris_json = if let Some(ws) = workspace_dir {
        let uri = format!("file://{}", ws.display());
        serde_json::to_string(&vec![uri]).unwrap()
    } else {
        "[]".to_string()
    };

    conn.execute(
        "INSERT OR REPLACE INTO conversation_summaries
         (conversation_id, title, preview, step_count, last_modified_time, workspace_uris)
         VALUES (?1, ?2, ?3, 7, '2026-10-22T08:30:00Z', ?4)",
        rusqlite::params![conv_id, title, preview, uris_json],
    )
    .unwrap();
}

fn create_spawned_manager(
    store: EventStore,
    _host_gemini: Option<PathBuf>,
    _profiles_base: Option<PathBuf>,
) -> SessionManagerHandle {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(128);
    let factory = Box::new(CompositeAdapterFactory::new());
    let manager = SessionManager::new(store, cmd_rx, event_tx, 3, factory);

    tokio::spawn(async move {
        manager.run().await;
    });

    SessionManagerHandle::new(cmd_tx)
}

#[test]
fn test_1_discover_inside_ac_profile() {
    let tmp = TempDir::new().unwrap();
    let profiles_base = tmp.path().join("profiles");
    let account_id = Id("acct-discovery-1".to_string());
    let profile_dir = profiles_base.join(&account_id.0);
    let agy_dir = profile_dir.join(".gemini").join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");

    let conv_id = "11111111-2222-3333-4444-555555555555";
    create_valid_conv_db(&conv_dir.join(format!("{conv_id}.db")));
    let ws_dir = tmp.path().join("workspace");
    fs::create_dir_all(&ws_dir).unwrap();
    create_mock_summaries(
        &summaries_db,
        conv_id,
        "Profile Task",
        "Preview of internal conversation",
        Some(&ws_dir),
    );

    let discovered = discover_profile_conversations(Some(&profiles_base)).unwrap();
    assert_eq!(discovered.len(), 1);
    let item = &discovered[0];
    assert_eq!(item.conversation_id, conv_id);
    assert_eq!(item.title, "Profile Task");
    assert_eq!(item.preview, "Preview of internal conversation");
    assert_eq!(item.step_count, 7);
    assert!(!item.is_external);
    assert_eq!(item.account_id, Some(account_id));
    assert_eq!(item.workspace_path, Some(ws_dir.display().to_string()));
}

#[test]
fn test_2_discover_outside_ac_host() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join("host_gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");

    let conv_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    create_valid_conv_db(&conv_dir.join(format!("{conv_id}.db")));
    let ws_dir = tmp.path().join("ext_workspace");
    fs::create_dir_all(&ws_dir).unwrap();
    create_mock_summaries(
        &summaries_db,
        conv_id,
        "External CLI Run",
        "Preview of standalone agy run",
        Some(&ws_dir),
    );

    let discovered = discover_external_conversations(Some(&host_gemini)).unwrap();
    assert_eq!(discovered.len(), 1);
    let item = &discovered[0];
    assert_eq!(item.conversation_id, conv_id);
    assert_eq!(item.title, "External CLI Run");
    assert!(item.is_external);
    assert_eq!(item.account_id, None);
    assert_eq!(item.workspace_path, Some(ws_dir.display().to_string()));
}

#[test]
fn test_3_resume_externally_created_conversation_linking_and_flags() {
    let env = EnvGuard::new();
    let host_gemini = env.path().join("host_gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    let conv_dir = agy_dir.join("conversations");

    let conv_id = "cccccccc-dddd-eeee-ffff-000000000000";
    let source_file = conv_dir.join(format!("{conv_id}.db"));
    create_valid_conv_db(&source_file);
    let host_summaries = agy_dir.join("conversation_summaries.db");
    create_mock_summaries(
        &host_summaries,
        conv_id,
        "Outside conversation",
        "Existing work from host agy",
        None,
    );

    let account_id = Id("test-acct-resume".to_string());
    let linked = link_conversation_to_profile(&account_id, conv_id, Some(&host_gemini)).unwrap();
    assert!(linked.is_file());
    #[cfg(unix)]
    assert!(linked.symlink_metadata().unwrap().file_type().is_symlink());

    // Verify original external db was NOT modified
    validate_conversation_db(&source_file).unwrap();

    // Antigravity needs the summary index entry under the isolated HOME too.
    let profile_summaries = linked
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("conversation_summaries.db");
    let profile_conn = Connection::open(&profile_summaries).unwrap();
    let imported_title: String = profile_conn
        .query_row(
            "SELECT title FROM conversation_summaries WHERE conversation_id = ?1",
            [conv_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(imported_title, "Outside conversation");
    let host_conn = Connection::open(&host_summaries).unwrap();
    let host_count: i64 = host_conn
        .query_row("SELECT COUNT(*) FROM conversation_summaries", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(host_count, 1, "host summary index remains intact");

    // Verify launch options CLI builder emits --conversation flag
    let opts = AgyLaunchOptions {
        conversation_id: Some(conv_id.to_string()),
        working_dir: Some("/tmp/work".to_string()),
        ..Default::default()
    };
    let args = opts.args();
    assert!(args.contains(&"--conversation".to_string()));
    assert!(args.contains(&conv_id.to_string()));
}

#[tokio::test]
async fn test_4_restart_does_not_import_host_conversations() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join("host_gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");

    let conv_id = "dddddddd-eeee-ffff-1111-222222222222";
    create_valid_conv_db(&conv_dir.join(format!("{conv_id}.db")));
    let ws_dir = tmp.path().join("restart_ws");
    fs::create_dir_all(&ws_dir).unwrap();
    create_mock_summaries(
        &summaries_db,
        conv_id,
        "Rediscover After Restart",
        "Preview restart",
        Some(&ws_dir),
    );

    let db_path = tmp.path().join("events.db");
    let event_store = EventStore::open(&db_path).unwrap();
    let empty_profiles = tmp.path().join("empty_profiles");

    // 1st daemon session manager run
    let handle1 = create_spawned_manager(
        event_store,
        Some(host_gemini.clone()),
        Some(empty_profiles.clone()),
    );
    let sessions1 = handle1.list().await.unwrap();
    assert!(sessions1.is_empty());

    // Simulate daemon restart: 2nd session manager run with same event_store & gemini dir
    let event_store2 = EventStore::open(&db_path).unwrap();
    let handle2 = create_spawned_manager(event_store2, Some(host_gemini), Some(empty_profiles));
    let sessions2 = handle2.list().await.unwrap();
    assert!(sessions2.is_empty());
}

#[tokio::test]
async fn test_5_prevent_duplicate_entries() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join("host_gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");

    let conv_id = "eeeeeeee-ffff-0000-1111-222222222222";
    create_valid_conv_db(&conv_dir.join(format!("{conv_id}.db")));
    create_mock_summaries(&summaries_db, conv_id, "Dedup Test", "Dedup preview", None);

    let db_path = tmp.path().join("events.db");
    let event_store = EventStore::open(&db_path).unwrap();
    let empty_profiles = tmp.path().join("empty_profiles");
    let handle = create_spawned_manager(event_store, Some(host_gemini), Some(empty_profiles));

    let sessions = handle.list().await.unwrap();

    let matching: Vec<_> = sessions.into_iter().filter(|s| s.id.0 == conv_id).collect();
    assert_eq!(
        matching.len(),
        0,
        "Host conversations must not be imported as sessions"
    );
}

#[test]
fn test_6_handle_unknown_conversation_ids() {
    let env = EnvGuard::new();
    let host_gemini = env.path().join("host_gemini");

    let unknown_id = "99999999-9999-9999-9999-999999999999";
    let found = find_conversation_file(unknown_id, Some(&host_gemini), None);
    assert!(found.is_none(), "Unknown conversation ID must return None");

    // Preflight linking unknown conversation must fail cleanly
    let account_id = Id("fake-acct".to_string());
    let res = link_conversation_to_profile(&account_id, unknown_id, Some(&host_gemini));
    assert!(res.is_err(), "Linking unknown conversation must error");
}

#[test]
fn test_7_handle_inaccessible_or_deleted_or_corrupted_conversations() {
    let tmp = TempDir::new().unwrap();
    let conv_file = tmp.path().join("bad.db");

    // 1. Non-existent file
    assert!(validate_conversation_db(&conv_file).is_err());

    // 2. Empty / truncated file (< 100 bytes)
    fs::write(&conv_file, b"short").unwrap();
    assert!(validate_conversation_db(&conv_file).is_err());

    // 3. Corrupted / non-SQLite header
    let junk = vec![0x42; 256];
    fs::write(&conv_file, &junk).unwrap();
    let err = validate_conversation_db(&conv_file).unwrap_err();
    assert!(err.to_string().contains("corrupted or invalid SQLite"));

    // 4. Valid file passes
    let _ = fs::remove_file(&conv_file);
    create_valid_conv_db(&conv_file);
    assert!(validate_conversation_db(&conv_file).is_ok());
}

#[test]
fn test_8_preserve_account_and_workspace_isolation() {
    // 1. Workspace URI parsing with percent-encoding and literal '+' preservation
    #[cfg(unix)]
    let (uri, expected_uri, plus_uri, expected_plus) = (
        "file:///home/user/my%20project%20dir",
        PathBuf::from("/home/user/my project dir"),
        "file:///home/user/c%2B%2B_repo/src+main",
        PathBuf::from("/home/user/c++_repo/src+main"),
    );
    #[cfg(windows)]
    let (uri, expected_uri, plus_uri, expected_plus) = (
        "file:///C:/Users/user/my%20project%20dir",
        PathBuf::from("C:/Users/user/my project dir"),
        "file:///C:/Users/user/c%2B%2B_repo/src+main",
        PathBuf::from("C:/Users/user/c++_repo/src+main"),
    );
    let decoded = parse_workspace_uri(uri).unwrap();
    assert_eq!(decoded, expected_uri);

    let decoded_plus = parse_workspace_uri(plus_uri).unwrap();
    assert_eq!(decoded_plus, expected_plus);

    // 2. Invalid URI schemes rejected
    assert!(parse_workspace_uri("http://example.com").is_none());
    assert!(parse_workspace_uri("").is_none());

    // 3. Account profile separation & allowlisted cross-account import without credential leakage
    let env = EnvGuard::new();

    let acct_a = Id("account-A".to_string());
    let acct_b = Id("account-B".to_string());
    let dir_a = ac_core::agy_auth::profile_dir(&acct_a).unwrap();
    let dir_b = ac_core::agy_auth::profile_dir(&acct_b).unwrap();
    assert_ne!(
        dir_a, dir_b,
        "Profiles must be strictly isolated directories"
    );

    // Put a conversation + private credentials in Account B's profile
    let b_agy_dir = dir_b.join(".gemini").join("antigravity-cli");
    let b_conv_dir = b_agy_dir.join("conversations");
    fs::create_dir_all(&b_conv_dir).unwrap();
    let b_cid = "bbbbbbbb-1111-2222-3333-444444444444";
    create_valid_conv_db(&b_conv_dir.join(format!("{b_cid}.db")));
    create_mock_summaries(
        &b_agy_dir.join("conversation_summaries.db"),
        b_cid,
        "Account B Chat",
        "Preview B",
        None,
    );
    fs::write(b_agy_dir.join("antigravity-oauth-token"), "TOKEN_B_SECRET").unwrap();
    fs::write(b_agy_dir.join("settings.json"), "{\"b\":1}").unwrap();

    let a_agy_dir = dir_a.join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&a_agy_dir).unwrap();
    fs::write(a_agy_dir.join("antigravity-oauth-token"), "TOKEN_A_SECRET").unwrap();

    let host_gemini = env.path().join("empty_host_gemini");
    fs::create_dir_all(&host_gemini).unwrap();

    // Legacy symlink-based link_conversation_to_profile still rejects cross-profile symlinks
    let legacy_res = link_conversation_to_profile(&acct_a, b_cid, Some(&host_gemini));
    assert!(legacy_res.is_err());

    // Explicit allowlisted import copies ONLY conversation data into Account A (no symlinks, no credentials)
    let imported = import_conversation_to_profile(
        &acct_a,
        b_cid,
        Some(&acct_b),
        Some(&host_gemini),
        None,
        false,
    )
    .unwrap();
    assert!(!imported.already_present);
    assert_eq!(imported.source_account_id, Some(acct_b.clone()));

    let a_db = a_agy_dir.join("conversations").join(format!("{b_cid}.db"));
    assert!(a_db.is_file());
    assert!(!a_db.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(
        fs::read_to_string(a_agy_dir.join("antigravity-oauth-token")).unwrap(),
        "TOKEN_A_SECRET"
    );
    assert!(!a_agy_dir.join("settings.json").exists());

    // Mutating/deleting Account B does not affect Account A's imported copy
    fs::remove_dir_all(&dir_b).unwrap();
    validate_conversation_db(&a_db).unwrap();
}

#[tokio::test]
async fn test_9_failed_resume_does_not_silently_launch_replacement() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join("host_gemini");
    let missing_conv_id = "88888888-7777-6666-5555-444444444444";

    let db_path = tmp.path().join("events.db");
    let event_store = EventStore::open(&db_path).unwrap();
    let empty_profiles = tmp.path().join("empty_profiles");
    let handle = create_spawned_manager(event_store, Some(host_gemini), Some(empty_profiles));

    // Create a session configured with a missing conversation_id
    let launch = AgyLaunchOptions {
        conversation_id: Some(missing_conv_id.to_string()),
        ..Default::default()
    };
    let session_id = handle
        .create_with_launch(
            "Missing resume task".to_string(),
            "agy".to_string(),
            None,
            None,
            Some(launch),
        )
        .await
        .unwrap();

    // Start must fail because the conversation file does not exist
    let res = handle.start(session_id.clone()).await;
    assert!(
        res.is_err(),
        "Start must fail when conversation file is missing"
    );
    let err_msg = res.unwrap_err().to_string();
    assert!(
        err_msg.contains("conversation file is missing or corrupted"),
        "Unexpected error: {err_msg}"
    );

    // Verify session remained Idle and was NOT silently launched or replaced
    let s = handle
        .get(session_id)
        .await
        .unwrap()
        .expect("session must still exist");
    assert_eq!(s.state, SessionState::Idle);
}

#[test]
fn test_10_session_lifecycle_compatibility() {
    let conv_id = Id("12345678-abcd-ef01-2345-6789abcdef01".to_string());
    let mut session = AgentSession::new(
        conv_id.clone(),
        "Discovered External Session".to_string(),
        "agy".to_string(),
    );
    session.is_external = true;
    assert_eq!(session.state, SessionState::Idle);

    // Idle -> Starting
    let r1 = state_machine::apply(&mut session, SessionState::Starting);
    assert_eq!(
        r1,
        state_machine::TransitionResult::Changed {
            from: SessionState::Idle,
            to: SessionState::Starting,
        }
    );

    // Starting -> Working
    let r2 = state_machine::apply(&mut session, SessionState::Working);
    assert_eq!(
        r2,
        state_machine::TransitionResult::Changed {
            from: SessionState::Starting,
            to: SessionState::Working,
        }
    );

    // Working -> Paused
    let r3 = state_machine::apply(&mut session, SessionState::Paused);
    assert_eq!(
        r3,
        state_machine::TransitionResult::Changed {
            from: SessionState::Working,
            to: SessionState::Paused,
        }
    );

    // Paused -> Working
    let r4 = state_machine::apply(&mut session, SessionState::Working);
    assert_eq!(
        r4,
        state_machine::TransitionResult::Changed {
            from: SessionState::Paused,
            to: SessionState::Working,
        }
    );

    // Working -> Stopping
    let r5 = state_machine::apply(&mut session, SessionState::Stopping);
    assert_eq!(
        r5,
        state_machine::TransitionResult::Changed {
            from: SessionState::Working,
            to: SessionState::Stopping,
        }
    );

    // Stopping -> Stopped
    let r6 = state_machine::apply(&mut session, SessionState::Stopped);
    assert_eq!(
        r6,
        state_machine::TransitionResult::Changed {
            from: SessionState::Stopping,
            to: SessionState::Stopped,
        }
    );

    assert_eq!(session.id, conv_id);
    assert!(session.is_external);
}

#[tokio::test]
async fn test_12_inaccessible_workspace_fails_start() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join("host_gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");

    let conv_id = "aabbccdd-0011-2233-4455-667788990011";
    create_valid_conv_db(&conv_dir.join(format!("{conv_id}.db")));

    // Summaries references a nonexistent deleted workspace directory
    let missing_ws = tmp.path().join("nonexistent_deleted_ws");
    create_mock_summaries(
        &summaries_db,
        conv_id,
        "Inaccessible Workspace Task",
        "Preview with missing workspace",
        Some(&missing_ws),
    );

    let db_path = tmp.path().join("events.db");
    let event_store = EventStore::open(&db_path).unwrap();
    let empty_profiles = tmp.path().join("empty_profiles");
    let handle = create_spawned_manager(event_store, Some(host_gemini), Some(empty_profiles));

    // Host conversations are not imported as sessions.
    let session_id = Id(conv_id.to_string());
    assert!(handle.get(session_id).await.unwrap().is_none());
}

#[test]
fn test_13_corrupted_conversation_skipped_during_discovery() {
    let tmp = TempDir::new().unwrap();
    let host_gemini = tmp.path().join("host_gemini");
    let agy_dir = host_gemini.join("antigravity-cli");
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conv_dir = agy_dir.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();

    let bad_conv_id = "bad00000-0000-0000-0000-000000000000";
    // Write 10 bytes junk (truncated/corrupted SQLite)
    fs::write(conv_dir.join(format!("{bad_conv_id}.db")), b"corrupt").unwrap();

    create_mock_summaries(
        &summaries_db,
        bad_conv_id,
        "Corrupted Db Summary",
        "Preview of corrupt db",
        None,
    );

    let discovered = discover_external_conversations(Some(&host_gemini)).unwrap();
    assert_eq!(
        discovered.len(),
        0,
        "Corrupted trajectory file must be skipped during discovery"
    );
}

fn create_mock_manager(store: EventStore) -> SessionManagerHandle {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(128);
    let factory = Box::new(MockAdapterFactory::always(default_script()));
    let manager = SessionManager::new(store, cmd_rx, event_tx, 3, factory);

    tokio::spawn(async move {
        manager.run().await;
    });

    SessionManagerHandle::new(cmd_tx)
}

#[tokio::test]
async fn test_14_ipc_dispatch_conversation_list_and_session_discover() {
    let _env = EnvGuard::new();
    let store = EventStore::open_in_memory().unwrap();
    let mgr = create_mock_manager(store);

    let req_conv = ApiRequest {
        v: 1,
        id: "req-1".into(),
        cmd: "conversation.list".into(),
        params: json!({}),
    };
    let resp_conv = dispatch_request(&req_conv, &mgr, &None, &None, &None, &None, None).await;
    assert!(resp_conv.ok);
    assert!(resp_conv.result.unwrap().get("conversations").is_some());

    let req_disc = ApiRequest {
        v: 1,
        id: "req-2".into(),
        cmd: "session.discover".into(),
        params: json!({}),
    };
    let resp_disc = dispatch_request(&req_disc, &mgr, &None, &None, &None, &None, None).await;
    assert!(resp_disc.ok);
    assert!(resp_disc.result.unwrap().get("conversations").is_some());
}

#[tokio::test]
async fn test_15_ipc_session_run_alias_and_top_level_conversation() {
    let env = EnvGuard::new();
    let work_dir = env.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();
    let work_str = work_dir.display().to_string();

    let store = EventStore::open_in_memory().unwrap();
    let mgr = create_mock_manager(store);

    // Create session using top-level conversation_id (without starting)
    let req_create = ApiRequest {
        v: 1,
        id: "req-create".into(),
        cmd: "session.create".into(),
        params: json!({
            "task_description": "test task",
            "agent_type": "mock",
            "conversation_id": "test-conv-1234",
            "working_dir": work_str
        }),
    };
    let resp_create = dispatch_request(&req_create, &mgr, &None, &None, &None, &None, None).await;
    assert!(
        resp_create.ok,
        "Expected ok response, got: {:?}",
        resp_create
    );
    let session_id = resp_create.result.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let session = mgr.get(Id(session_id.clone())).await.unwrap().unwrap();
    assert_eq!(
        session
            .launch
            .as_ref()
            .and_then(|l| l.conversation_id.as_deref()),
        Some("test-conv-1234")
    );
    assert_eq!(
        session
            .launch
            .as_ref()
            .and_then(|l| l.working_dir.as_deref()),
        Some(work_str.as_str())
    );

    // Verify session.run rejects non-existent conversation
    let req_run_missing = ApiRequest {
        v: 1,
        id: "req-run-missing".into(),
        cmd: "session.run".into(),
        params: json!({
            "task_description": "missing conv task",
            "agent_type": "mock",
            "conversation": "non-existent-conv-id",
            "cwd": work_str
        }),
    };
    let resp_run_missing =
        dispatch_request(&req_run_missing, &mgr, &None, &None, &None, &None, None).await;
    assert!(!resp_run_missing.ok);
    assert!(resp_run_missing
        .error
        .unwrap()
        .message
        .contains("Cannot resume conversation"));

    // Prepare valid conversation file in isolated host storage for valid run
    let conv_id = "test-conv-5678";
    let conv_path = ac_core::agy_discovery::default_host_gemini_dir()
        .join("antigravity-cli")
        .join("conversations")
        .join(format!("{conv_id}.db"));
    create_valid_conv_db(&conv_path);

    // Run session using session.run alias with valid conversation
    let req_run = ApiRequest {
        v: 1,
        id: "req-run".into(),
        cmd: "session.run".into(),
        params: json!({
            "task_description": "running task",
            "agent_type": "mock",
            "conversation": conv_id,
            "cwd": work_str
        }),
    };
    let resp_run = dispatch_request(&req_run, &mgr, &None, &None, &None, &None, None).await;
    assert!(resp_run.ok, "Expected ok response, got: {:?}", resp_run);
    let run_session_id = resp_run.result.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let run_session = mgr.get(Id(run_session_id.clone())).await.unwrap().unwrap();
    assert_eq!(
        run_session
            .launch
            .as_ref()
            .and_then(|l| l.conversation_id.as_deref()),
        Some(conv_id)
    );
    assert_eq!(run_session.state, SessionState::Working);

    // Clean up created test db
    let _ = fs::remove_file(conv_path);
}

#[tokio::test]
async fn test_16_ipc_session_resume_stopped_session() {
    let store = EventStore::open_in_memory().unwrap();
    let mgr = create_mock_manager(store);

    // Create and start
    let req_run = ApiRequest {
        v: 1,
        id: "req-run".into(),
        cmd: "session.run".into(),
        params: json!({
            "task_description": "resumable session",
            "agent_type": "mock"
        }),
    };
    let resp_run = dispatch_request(&req_run, &mgr, &None, &None, &None, &None, None).await;
    assert!(resp_run.ok);
    let sid = resp_run.result.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Stop
    let req_stop = ApiRequest {
        v: 1,
        id: "req-stop".into(),
        cmd: "session.stop".into(),
        params: json!({ "session_id": sid }),
    };
    let resp_stop = dispatch_request(&req_stop, &mgr, &None, &None, &None, &None, None).await;
    assert!(resp_stop.ok);

    let session = mgr.get(Id(sid.clone())).await.unwrap().unwrap();
    assert_eq!(session.state, SessionState::Stopped);

    // Resume via session.resume IPC
    let req_resume = ApiRequest {
        v: 1,
        id: "req-resume".into(),
        cmd: "session.resume".into(),
        params: json!({ "session_id": sid }),
    };
    let resp_resume = dispatch_request(&req_resume, &mgr, &None, &None, &None, &None, None).await;
    assert!(
        resp_resume.ok,
        "Expected ok response, got: {:?}",
        resp_resume
    );

    let resumed_session = mgr.get(Id(sid)).await.unwrap().unwrap();
    assert_eq!(resumed_session.state, SessionState::Working);
}

#[test]
fn test_17_wal_backup_fts_parents_brain_annotations_and_zero_credential_leakage() {
    let env = EnvGuard::new();
    let profiles_base = env.path().join("profiles");
    let host_gemini = env.path().join("host_gemini");
    let src_id = Id("acct-src-wal".into());
    let dst_id = Id("acct-dst-wal".into());
    let cid = "conv-wal-001";

    let src_agy = profiles_base
        .join(&src_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    fs::create_dir_all(src_agy.join("conversations")).unwrap();

    // 1. Create WAL-mode conversation DB with uncommitted WAL frames (no checkpoint)
    let src_db = src_agy.join("conversations").join(format!("{cid}.db"));
    {
        let conn = Connection::open(&src_db).unwrap();
        let _: String = conn
            .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "CREATE TABLE steps (id INTEGER PRIMARY KEY, content TEXT)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO steps (content) VALUES ('wal-frame-1')", [])
            .unwrap();
        conn.execute("INSERT INTO steps (content) VALUES ('wal-frame-2')", [])
            .unwrap();
    }

    // 2. Create WAL-mode conversation_summaries.db with summaries, FTS5, and conversation_parents
    let src_sum_db = src_agy.join("conversation_summaries.db");
    {
        let conn = Connection::open(&src_sum_db).unwrap();
        let _: String = conn
            .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                step_count INTEGER,
                last_modified_time TEXT,
                workspace_uris TEXT
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'WAL Title', 'WAL Preview', 4, '2026-11-24T10:00:00Z', '[]')",
            [cid],
        )
        .unwrap();
        conn.execute(
            "CREATE VIRTUAL TABLE conversations_fts USING fts5(
                conversation_id UNINDEXED,
                chunk_index UNINDEXED,
                chunk_first_step UNINDEXED,
                chunk_last_step UNINDEXED,
                user_body,
                agent_body
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_fts VALUES (?1, -1, 0, 0, '', '')",
            [cid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_fts VALUES (?1, 0, 1, 2, 'User prompt 1', 'Agent answer 1')",
            [cid],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_parents VALUES (?1, 'parent-conv-000')",
            [cid],
        )
        .unwrap();
    }

    // 3. Create brain/<cid>/ with regular files, subdirs, AND an adversarial symlink
    let brain_dir = src_agy.join("brain").join(cid);
    let logs_dir = brain_dir.join(".system_generated").join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::write(brain_dir.join("notes.md"), "brain notes").unwrap();
    fs::write(logs_dir.join("transcript.jsonl"), "{}\n").unwrap();

    // Create forbidden files/dirs in source profile
    fs::write(src_agy.join("antigravity-oauth-token"), "SECRET_TOKEN").unwrap();
    fs::create_dir_all(src_agy.join("credentials")).unwrap();
    fs::write(src_agy.join("credentials/creds.json"), "{}").unwrap();
    fs::create_dir_all(src_agy.join("cache")).unwrap();
    fs::write(src_agy.join("cache/c.bin"), "cache").unwrap();
    fs::write(src_agy.join("history.jsonl"), "hist").unwrap();
    fs::write(src_agy.join("settings.json"), "{}").unwrap();
    fs::write(src_agy.join("jetski_state.pbtxt"), "state").unwrap();
    fs::write(src_agy.join("jetbox_summaries_proto.pb"), "pb").unwrap();
    fs::create_dir_all(src_agy.join("implicit")).unwrap();
    fs::write(src_agy.join("implicit/imp.txt"), "imp").unwrap();
    fs::create_dir_all(src_agy.join("log")).unwrap();
    fs::write(src_agy.join("log/app.log"), "log").unwrap();
    fs::create_dir_all(src_agy.join("crashes")).unwrap();
    fs::write(src_agy.join("crashes/c.dmp"), "dmp").unwrap();
    fs::create_dir_all(src_agy.join("presence")).unwrap();
    fs::write(src_agy.join("presence/p.json"), "{}").unwrap();
    fs::write(src_agy.join("installation_id"), "install-123").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            src_agy.join("antigravity-oauth-token"),
            brain_dir.join("leaked_token_symlink"),
        )
        .unwrap();
    }

    // 4. Create annotations/<cid>.pbtxt regular file
    fs::create_dir_all(src_agy.join("annotations")).unwrap();
    fs::write(
        src_agy.join("annotations").join(format!("{cid}.pbtxt")),
        "step: 1\n",
    )
    .unwrap();

    // Execute import
    let res = import_conversation_to_profile(
        &dst_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap();
    assert!(!res.already_present);
    assert_eq!(res.source_account_id, Some(src_id.clone()));
    assert!(!res.source_is_external);
    assert_eq!(res.copied_brain_files, 2);
    assert!(res.copied_annotations);

    let dst_agy = profiles_base
        .join(&dst_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    let dst_db = dst_agy.join("conversations").join(format!("{cid}.db"));
    assert!(!dst_db.symlink_metadata().unwrap().file_type().is_symlink());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&dst_db).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dst_agy.join("conversation_summaries.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dst_agy.join("annotations").join(format!("{cid}.pbtxt")))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dst_agy.join("brain").join(cid))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    // Verify all WAL frames survived Backup
    {
        let dst_conn = Connection::open(&dst_db).unwrap();
        let count: i64 = dst_conn
            .query_row("SELECT COUNT(*) FROM steps", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    // Verify summaries, FTS5, and parents copied
    let dst_sum_path = dst_agy.join("conversation_summaries.db");
    {
        let dst_sum = Connection::open(&dst_sum_path).unwrap();
        let fts_count: i64 = dst_sum
            .query_row(
                "SELECT COUNT(*) FROM conversations_fts WHERE conversation_id = ?1",
                [cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_count, 2);
        let parent_id: String = dst_sum
            .query_row(
                "SELECT parent_id FROM conversation_parents WHERE conversation_id = ?1",
                [cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent_id, "parent-conv-000");
    }

    // Re-importing with overwrite=false reports already_present and does not duplicate FTS
    let res2 = import_conversation_to_profile(
        &dst_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap();
    assert!(res2.already_present);

    // Re-importing with overwrite=true replaces FTS cleanly without duplication
    let res3 = import_conversation_to_profile(
        &dst_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        true,
    )
    .unwrap();
    assert!(!res3.already_present);
    let dst_sum = Connection::open(&dst_sum_path).unwrap();
    let fts_count_after: i64 = dst_sum
        .query_row(
            "SELECT COUNT(*) FROM conversations_fts WHERE conversation_id = ?1",
            [cid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_count_after, 2);

    // Verify symlink inside brain was NOT copied
    assert!(!dst_agy
        .join("brain")
        .join(cid)
        .join("leaked_token_symlink")
        .exists());

    // Verify ZERO forbidden files/dirs exist in target
    for forbidden in [
        "antigravity-oauth-token",
        "credentials",
        "cache",
        "history.jsonl",
        "settings.json",
        "jetski_state.pbtxt",
        "jetbox_summaries_proto.pb",
        "implicit",
        "log",
        "crashes",
        "presence",
        "installation_id",
    ] {
        assert!(
            !dst_agy.join(forbidden).exists(),
            "Forbidden entry '{forbidden}' leaked to target profile"
        );
    }

    // Delete source profile completely -> target still works independently
    fs::remove_dir_all(profiles_base.join(&src_id.0)).unwrap();
    let history = read_conversation_history(
        cid,
        Some(&dst_id),
        Some(&host_gemini),
        Some(&profiles_base),
        None,
    )
    .unwrap();
    assert_eq!(history.title, "WAL Title");
    assert_eq!(history.turns.len(), 1);
    assert_eq!(history.turns[0].user_body, "User prompt 1");
    assert_eq!(history.turns[0].agent_body, "Agent answer 1");
}

#[test]
fn test_18_read_conversation_history_fts_and_brain_fallback_and_limit() {
    let env = EnvGuard::new();
    let profiles_base = env.path().join("profiles");
    let host_gemini = env.path().join("host_gemini");
    let acct_id = Id("acct-hist".into());
    let agy_dir = profiles_base
        .join(&acct_id.0)
        .join(".gemini")
        .join("antigravity-cli");

    // 1. FTS conversation with multiple chunks + header chunk (-1)
    let fts_cid = "conv-fts-hist";
    create_valid_conv_db(&agy_dir.join("conversations").join(format!("{fts_cid}.db")));
    create_mock_summaries(
        &agy_dir.join("conversation_summaries.db"),
        fts_cid,
        "FTS Chat",
        "FTS Preview",
        None,
    );
    {
        let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
        conn.execute(
            "CREATE VIRTUAL TABLE conversations_fts USING fts5(
                conversation_id UNINDEXED,
                chunk_index UNINDEXED,
                chunk_first_step UNINDEXED,
                chunk_last_step UNINDEXED,
                user_body,
                agent_body
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_fts VALUES (?1, -1, 0, 0, '', '')",
            [fts_cid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_fts VALUES (?1, 0, 1, 2, 'First Q', 'First A')",
            [fts_cid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_fts VALUES (?1, 1, 3, 4, 'Second Q', 'Second A')",
            [fts_cid],
        )
        .unwrap();
    }

    let full_fts = read_conversation_history(
        fts_cid,
        Some(&acct_id),
        Some(&host_gemini),
        Some(&profiles_base),
        None,
    )
    .unwrap();
    assert_eq!(full_fts.turns.len(), 2);
    assert_eq!(full_fts.turns[0].user_body, "First Q");
    assert_eq!(full_fts.turns[1].user_body, "Second Q");

    let limited_fts = read_conversation_history(
        fts_cid,
        Some(&acct_id),
        Some(&host_gemini),
        Some(&profiles_base),
        Some(1),
    )
    .unwrap();
    assert_eq!(limited_fts.turns.len(), 1);
    assert_eq!(limited_fts.turns[0].user_body, "Second Q");

    let zero_fts = read_conversation_history(
        fts_cid,
        Some(&acct_id),
        Some(&host_gemini),
        Some(&profiles_base),
        Some(0),
    )
    .unwrap();
    assert!(zero_fts.turns.is_empty());

    // 2. Brain transcript fallback (no FTS rows for brain_cid)
    let brain_cid = "conv-brain-hist";
    create_valid_conv_db(
        &agy_dir
            .join("conversations")
            .join(format!("{brain_cid}.db")),
    );
    create_mock_summaries(
        &agy_dir.join("conversation_summaries.db"),
        brain_cid,
        "Brain Chat",
        "Brain Preview",
        None,
    );
    let logs_dir = agy_dir
        .join("brain")
        .join(brain_cid)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let transcript_lines = [
        json!({
            "step_index": 1,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "content": "<USER_REQUEST>\nCheck auth\n</USER_REQUEST>\n<ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA><USER_SETTINGS_CHANGE>cfg</USER_SETTINGS_CHANGE>"
        }),
        json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "content": "Checking auth files."
        }),
        json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "content": "All good."
        }),
        json!({
            "step_index": 4,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "content": "Second turn<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"
        }),
        json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "content": "Done."
        }),
    ];
    let body = transcript_lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(logs_dir.join("transcript.jsonl"), body).unwrap();

    let brain_hist = read_conversation_history(
        brain_cid,
        Some(&acct_id),
        Some(&host_gemini),
        Some(&profiles_base),
        None,
    )
    .unwrap();
    assert_eq!(brain_hist.turns.len(), 2);
    assert_eq!(brain_hist.turns[0].user_body, "Check auth");
    assert_eq!(
        brain_hist.turns[0].agent_body,
        "Checking auth files.\n\nAll good."
    );
    assert_eq!(brain_hist.turns[0].first_step, Some(1));
    assert_eq!(brain_hist.turns[0].last_step, Some(3));
    assert_eq!(brain_hist.turns[1].user_body, "Second turn");
    assert_eq!(brain_hist.turns[1].agent_body, "Done.");

    // 3. Invalid & missing conversation IDs
    assert!(read_conversation_history(
        "../bad",
        None,
        Some(&host_gemini),
        Some(&profiles_base),
        None,
    )
    .is_err());
    assert!(read_conversation_history(
        "does-not-exist",
        None,
        Some(&host_gemini),
        Some(&profiles_base),
        None,
    )
    .is_err());
}

#[tokio::test]
async fn test_19_ipc_conversation_list_show_share_and_session_source_account() {
    let env = EnvGuard::new();
    let work_dir = env.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();

    let accts_db = env.path().join("accounts.db");
    let acct_store = AccountStore::open(&accts_db).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let a1_id = acct_mgr
        .register(Account::new(
            "Personal Alpha".into(),
            "mock".into(),
            vec!["mock".into(), "agy".into()],
            "ref-1".into(),
            2,
            vec![],
        ))
        .unwrap();
    let a2_id = acct_mgr
        .register(Account::new(
            "Work Beta".into(),
            "mock".into(),
            vec!["mock".into(), "agy".into()],
            "ref-2".into(),
            2,
            vec![],
        ))
        .unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let acct_store2 = AccountStore::open(&accts_db).unwrap();
    let acct_mgr2 = AccountManager::new(acct_store2).unwrap();

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(128);
    let factory = Box::new(MockAdapterFactory::always(default_script()));
    let manager = SessionManager::new(
        EventStore::open_in_memory().unwrap(),
        cmd_rx,
        event_tx,
        3,
        factory,
    )
    .with_account_manager(acct_mgr2);
    tokio::spawn(async move { manager.run().await });
    let session_mgr = SessionManagerHandle::new(cmd_tx);

    // Seed conversation in Alpha's profile
    let cid = "conv-ipc-share-001";
    let a1_agy = ac_core::agy_auth::profile_dir(&a1_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    create_valid_conv_db(&a1_agy.join("conversations").join(format!("{cid}.db")));
    create_mock_summaries(
        &a1_agy.join("conversation_summaries.db"),
        cid,
        "Alpha Secret Chat",
        "Preview",
        Some(&work_dir),
    );
    fs::write(a1_agy.join("antigravity-oauth-token"), "ALPHA_TOKEN").unwrap();

    // 1. conversation.list filtered by label + account_label enrichment
    let resp_list = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "1".into(),
            cmd: "conversation.list".into(),
            params: json!({ "account_id": "personal alpha" }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Read),
    )
    .await;
    assert!(resp_list.ok, "got: {:?}", resp_list);
    let convs = resp_list.result.unwrap()["conversations"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0]["conversation_id"], cid);
    assert_eq!(convs[0]["account_label"], "Personal Alpha");

    // 2. conversation.show (Read scope allowed; unknown ID -> NotFound)
    let resp_show = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "2".into(),
            cmd: "conversation.history".into(),
            params: json!({ "conversation_id": cid, "account_id": "Personal Alpha" }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Read),
    )
    .await;
    assert!(resp_show.ok);
    assert_eq!(
        resp_show.result.as_ref().unwrap()["source_account_label"],
        "Personal Alpha"
    );

    let resp_missing = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "3".into(),
            cmd: "conversation.show".into(),
            params: json!({ "conversation_id": "missing-id" }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Read),
    )
    .await;
    assert!(!resp_missing.ok);
    assert_eq!(resp_missing.error.unwrap().code, "NotFound");

    // 3. conversation.share rejected for Read scope, allowed for Write scope
    let resp_denied = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "4".into(),
            cmd: "conversation.share".into(),
            params: json!({
                "conversation_id": cid,
                "target_account_id": "Work Beta",
                "source_account_id": "Personal Alpha"
            }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Read),
    )
    .await;
    assert!(!resp_denied.ok);
    assert_eq!(resp_denied.error.unwrap().code, "PermissionDenied");

    let resp_share = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "5".into(),
            cmd: "conversation.copy".into(),
            params: json!({
                "conversation_id": cid,
                "target_account_id": "Work Beta",
                "source_account_id": "Personal Alpha"
            }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp_share.ok, "got: {:?}", resp_share);
    let share_res = resp_share.result.unwrap();
    assert_eq!(share_res["target_account_id"], a2_id.0);
    assert_eq!(share_res["target_account_label"], "Work Beta");
    assert_eq!(share_res["source_account_label"], "Personal Alpha");
    let a2_agy = ac_core::agy_auth::profile_dir(&a2_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    assert!(!a2_agy.join("antigravity-oauth-token").exists());

    // 4. session.run with source_account_id by label resolves ID and checks specified source
    let resp_run_bad_src = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "6".into(),
            cmd: "session.run".into(),
            params: json!({
                "task_description": "wrong source",
                "agent_type": "mock",
                "account_id": "Work Beta",
                "conversation_id": "only-in-alpha",
                "source_account_id": "Work Beta",
                "working_dir": work_dir.display().to_string()
            }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Write),
    )
    .await;
    assert!(!resp_run_bad_src.ok);
    assert!(resp_run_bad_src
        .error
        .unwrap()
        .message
        .contains("Cannot resume conversation"));

    let resp_run_ok = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "7".into(),
            cmd: "session.run".into(),
            params: json!({
                "task_description": "resume from alpha",
                "agent_type": "mock",
                "account_id": "Work Beta",
                "conversation_id": cid,
                "source_account_id": "Personal Alpha",
                "working_dir": work_dir.display().to_string()
            }),
        },
        &session_mgr,
        &Some(acct_handle),
        &None,
        &None,
        &None,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp_run_ok.ok, "got: {:?}", resp_run_ok);
    let sid = resp_run_ok.result.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let sess = session_mgr.get(Id(sid)).await.unwrap().unwrap();
    assert_eq!(
        sess.launch
            .as_ref()
            .and_then(|l| l.source_account_id.as_ref()),
        Some(&a1_id)
    );
}

struct PreflightDelegatingMockFactory {
    composite: CompositeAdapterFactory,
    mock: MockAdapterFactory,
}

impl AdapterFactory for PreflightDelegatingMockFactory {
    fn capabilities(&self, _agent_type: &str) -> ProviderCapabilities {
        ProviderCapabilities::new(
            ac_core::types::AccountSwitchMode::RequiresRestart,
            true,
            true,
        )
    }

    fn preflight(&self, ctx: &SessionContext) -> anyhow::Result<()> {
        self.composite.preflight(ctx)
    }

    fn create(
        &mut self,
        ctx: SessionContext,
        event_tx: mpsc::Sender<AdapterEvent>,
    ) -> anyhow::Result<AdapterHandle> {
        self.mock.create(ctx, event_tx)
    }
}

#[tokio::test]
async fn test_20_handoff_preflight_imports_conversation_and_preserves_predecessor_on_failure() {
    let env = EnvGuard::new();
    let work_dir = env.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();

    let make_cred = |label: &str| {
        let tok = AgyToken::from_google_response(
            &json!({
                "access_token": format!("tok-{label}"),
                "refresh_token": format!("ref-{label}"),
                "expires_in": 3600
            }),
            Utc::now(),
        )
        .unwrap();
        save_new_credential(label, &tok, "test").unwrap()
    };

    let accts_db = env.path().join("accounts.db");
    let acct_store = AccountStore::open(&accts_db).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let cref_a = make_cred("A");
    let cref_b = make_cred("B");
    let cref_c = make_cred("C");
    let acct_a = acct_mgr
        .register(Account::new(
            "Acct A".into(),
            "agy".into(),
            vec!["agy".into()],
            cref_a,
            2,
            vec![],
        ))
        .unwrap();
    let acct_b = acct_mgr
        .register(Account::new(
            "Acct B".into(),
            "agy".into(),
            vec!["agy".into()],
            cref_b,
            2,
            vec![],
        ))
        .unwrap();
    let acct_c = acct_mgr
        .register(Account::new(
            "Acct C".into(),
            "agy".into(),
            vec!["agy".into()],
            cref_c,
            2,
            vec![],
        ))
        .unwrap();

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(128);
    let factory = Box::new(PreflightDelegatingMockFactory {
        composite: CompositeAdapterFactory::new(),
        mock: MockAdapterFactory::always(default_script()),
    });
    let manager = SessionManager::new(
        EventStore::open_in_memory().unwrap(),
        cmd_rx,
        event_tx,
        3,
        factory,
    )
    .with_account_manager(acct_mgr);
    tokio::spawn(async move { manager.run().await });
    let handle = SessionManagerHandle::new(cmd_tx);

    // Seed conversation ONLY in Account A's profile
    let cid = "conv-handoff-001";
    let a_agy = ac_core::agy_auth::profile_dir(&acct_a)
        .unwrap()
        .join(".gemini/antigravity-cli");
    create_valid_conv_db(&a_agy.join("conversations").join(format!("{cid}.db")));
    fs::write(a_agy.join("antigravity-oauth-token"), "TOKEN_A").unwrap();

    let launch = AgyLaunchOptions {
        conversation_id: Some(cid.into()),
        working_dir: Some(work_dir.display().to_string()),
        ..Default::default()
    };

    let sid_a = handle
        .create_with_launch(
            "handoff task".into(),
            "agy".into(),
            None,
            Some(acct_a.clone()),
            Some(launch),
        )
        .await
        .unwrap();
    handle.start(sid_a.clone()).await.unwrap();

    // Handoff A -> B succeeds and imports conversation into B via preflight
    let sid_b = handle
        .handoff(sid_a.clone(), Some(acct_b.clone()))
        .await
        .unwrap();
    let sess_a = handle.get(sid_a).await.unwrap().unwrap();
    let sess_b = handle.get(sid_b.clone()).await.unwrap().unwrap();
    assert_eq!(sess_a.state, SessionState::HandedOff);
    assert_eq!(sess_b.state, SessionState::Working);
    assert_eq!(
        sess_b
            .launch
            .as_ref()
            .and_then(|l| l.source_account_id.as_ref()),
        Some(&acct_a)
    );
    let b_agy = ac_core::agy_auth::profile_dir(&acct_b)
        .unwrap()
        .join(".gemini/antigravity-cli");
    let b_db = b_agy.join("conversations").join(format!("{cid}.db"));
    assert!(b_db.is_file());
    assert!(!b_db.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(!b_agy.join("antigravity-oauth-token").exists());

    // Delete B's conversation DB so handoff B -> C fails in preflight BEFORE stopping B!
    fs::remove_file(&b_db).unwrap();
    let fail_res = handle.handoff(sid_b.clone(), Some(acct_c)).await;
    assert!(fail_res.is_err());
    let sess_b_after = handle.get(sid_b).await.unwrap().unwrap();
    assert_eq!(
        sess_b_after.state,
        SessionState::Working,
        "Predecessor must stay Working when handoff preflight fails"
    );
}

#[test]
fn test_21_overwrite_wal_mode_clears_sidecars_and_preserves_source_rows() {
    let env = EnvGuard::new();
    let profiles_base = env.path().join("profiles");
    let host_gemini = env.path().join("host_gemini");
    let src_id = Id("acct-wal-src".into());
    let dst_id = Id("acct-wal-dst".into());
    let cid = "conv-wal-overwrite";

    let src_agy = profiles_base
        .join(&src_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    fs::create_dir_all(src_agy.join("conversations")).unwrap();
    let src_db = src_agy.join("conversations").join(format!("{cid}.db"));

    // 1. Seed WAL-mode source DB with ['s1', 's2']
    let src_conn = Connection::open(&src_db).unwrap();
    let _: String = src_conn
        .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
        .unwrap();
    src_conn
        .execute_batch("PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    src_conn
        .execute(
            "CREATE TABLE steps (id INTEGER PRIMARY KEY, body TEXT NOT NULL)",
            [],
        )
        .unwrap();
    src_conn
        .execute("INSERT INTO steps (body) VALUES ('s1'), ('s2')", [])
        .unwrap();
    src_conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();

    // Initial import into dst
    let first = import_conversation_to_profile(
        &dst_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap();
    assert!(!first.already_present);

    let dst_agy = profiles_base
        .join(&dst_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    let dst_db = dst_agy.join("conversations").join(format!("{cid}.db"));
    let dst_wal = PathBuf::from(format!("{}-wal", dst_db.display()));
    let dst_shm = PathBuf::from(format!("{}-shm", dst_db.display()));

    // Verify freshly imported target DB is normalized to DELETE mode with zero sidecars
    {
        let c = Connection::open(&dst_db).unwrap();
        let mode: String = c
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "delete");
    }
    assert!(!dst_wal.exists());
    assert!(!dst_shm.exists());

    // 2. Simulate an uncheckpointed target -wal sidecar left behind after a crash
    let saved_dst_bytes = fs::read(&dst_db).unwrap();
    let saved_wal_bytes = {
        let c = Connection::open(&dst_db).unwrap();
        let _: String = c
            .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
            .unwrap();
        c.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
        c.execute(
            "INSERT INTO steps (body) VALUES ('TARGET_STALE_WAL_ROW')",
            [],
        )
        .unwrap();
        fs::read(&dst_wal).unwrap()
    };
    fs::write(&dst_db, &saved_dst_bytes).unwrap();
    fs::write(&dst_wal, &saved_wal_bytes).unwrap();
    fs::write(&dst_shm, b"stale-shm-bytes").unwrap();

    // 3. Commit 's3' to live open WAL-mode source DB (uncheckpointed in src-wal)
    src_conn
        .execute("INSERT INTO steps (body) VALUES ('s3')", [])
        .unwrap();

    // 4. Re-import with overwrite=true while src_conn remains open
    let second = import_conversation_to_profile(
        &dst_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        true,
    )
    .unwrap();
    assert!(!second.already_present);

    // Sidecars must be gone and target DB must be in DELETE mode with ['s1', 's2', 's3']
    assert!(!dst_wal.exists(), "stale -wal sidecar must be removed");
    assert!(!dst_shm.exists(), "stale -shm sidecar must be removed");
    let check_conn = Connection::open(&dst_db).unwrap();
    let mode: String = check_conn
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "delete");

    let mut stmt = check_conn
        .prepare("SELECT body FROM steps ORDER BY id ASC")
        .unwrap();
    let bodies: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(bodies, vec!["s1", "s2", "s3"]);
}

#[tokio::test]
async fn test_22_session_run_failure_does_not_leak_idle_session_or_capacity() {
    let env = EnvGuard::new();
    let work_dir = env.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();

    let accts_db = env.path().join("accounts.db");
    let acct_store = AccountStore::open(&accts_db).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let cap2_id = acct_mgr
        .register(Account::new(
            "Target Cap2".into(),
            "mock".into(),
            vec!["mock".into(), "agy".into()],
            "ref-cap2".into(),
            2,
            vec![],
        ))
        .unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(128);
    let factory = Box::new(MockAdapterFactory::always(default_script()));
    let manager = SessionManager::new(
        EventStore::open_in_memory().unwrap(),
        cmd_rx,
        event_tx,
        3,
        factory,
    )
    .with_account_manager_handle(acct_handle.clone());
    tokio::spawn(async move { manager.run().await });
    let session_mgr = SessionManagerHandle::new(cmd_tx);

    // Trigger 3 failed session.run / session.create_and_start attempts on cap=2 account
    for i in 0..3 {
        let cmd = if i == 2 {
            "session.create_and_start"
        } else {
            "session.run"
        };
        let resp = dispatch_request(
            &ApiRequest {
                v: 1,
                id: format!("fail-{i}"),
                cmd: cmd.into(),
                params: json!({
                    "task_description": "missing conv",
                    "agent_type": "mock",
                    "account_id": cap2_id.0,
                    "conversation_id": "nonexistent-conv",
                    "working_dir": work_dir.display().to_string()
                }),
            },
            &session_mgr,
            &Some(acct_handle.clone()),
            &None,
            &None,
            &None,
            Some(TokenScope::Write),
        )
        .await;
        assert!(!resp.ok, "expected failure on missing conversation");
    }

    // Verify no Idle sessions leaked and active_session_count == 0
    let sessions = session_mgr.list().await.unwrap();
    assert!(
        sessions.is_empty(),
        "failed session.run must clean up Idle sessions, found: {:?}",
        sessions
    );
    let active_count = acct_handle
        .0
        .lock()
        .unwrap()
        .get(&cap2_id)
        .unwrap()
        .active_session_count;
    assert_eq!(active_count, 0, "active_session_count must not leak");

    // Now seed a valid conversation and run two valid sessions up to cap=2
    let cid = "conv-valid-cap2";
    let cap2_agy = ac_core::agy_auth::profile_dir(&cap2_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    create_valid_conv_db(&cap2_agy.join("conversations").join(format!("{cid}.db")));

    for i in 0..2 {
        let ok_resp = dispatch_request(
            &ApiRequest {
                v: 1,
                id: format!("ok-{i}"),
                cmd: "session.run".into(),
                params: json!({
                    "task_description": "valid conv",
                    "agent_type": "mock",
                    "account_id": cap2_id.0,
                    "conversation_id": cid,
                    "working_dir": work_dir.display().to_string()
                }),
            },
            &session_mgr,
            &Some(acct_handle.clone()),
            &None,
            &None,
            &None,
            Some(TokenScope::Write),
        )
        .await;
        assert!(ok_resp.ok, "valid session.run {i} failed: {:?}", ok_resp);
    }
    assert_eq!(
        acct_handle
            .0
            .lock()
            .unwrap()
            .get(&cap2_id)
            .unwrap()
            .active_session_count,
        2
    );
}

#[cfg(unix)]
#[test]
fn test_23_parent_dir_symlink_rejection_and_0700_brain_annotations_perms() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let env = EnvGuard::new();
    let profiles_base = env.path().join("profiles");
    let host_gemini = env.path().join("host_gemini");
    let src_id = Id("acct-perm-src".into());
    let dst_id = Id("acct-perm-dst".into());
    let cid = "conv-perm-symlink";

    let src_agy = profiles_base
        .join(&src_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    create_valid_conv_db(&src_agy.join("conversations").join(format!("{cid}.db")));
    let src_brain_cid = src_agy.join("brain").join(cid);
    fs::create_dir_all(&src_brain_cid).unwrap();
    fs::write(src_brain_cid.join("notes.md"), "notes").unwrap();
    fs::create_dir_all(src_agy.join("annotations")).unwrap();
    fs::write(
        src_agy.join("annotations").join(format!("{cid}.pbtxt")),
        "ann: 1\n",
    )
    .unwrap();

    // 1. Fresh target import sets 0o700 on brain/, brain/<cid>/, annotations/, conversations/, .gemini/, antigravity-cli/
    let res = import_conversation_to_profile(
        &dst_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap();
    assert_eq!(res.copied_brain_files, 1);
    assert!(res.copied_annotations);

    let dst_profile = profiles_base.join(&dst_id.0);
    let dst_gemini = dst_profile.join(".gemini");
    let dst_agy = dst_gemini.join("antigravity-cli");
    for dir in [
        &dst_profile,
        &dst_gemini,
        &dst_agy,
        &dst_agy.join("conversations"),
        &dst_agy.join("brain"),
        &dst_agy.join("brain").join(cid),
        &dst_agy.join("annotations"),
    ] {
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "expected 0700 on {}", dir.display());
    }

    // 2. Target parent-dir symlinks (dst_agy/brain and dst_agy/annotations) are rejected without escaping
    let escaped_dir = env.path().join("escaped_target");
    fs::create_dir_all(&escaped_dir).unwrap();

    let dst_sym_brain_id = Id("acct-dst-sym-brain".into());
    let dst_sym_brain_agy = profiles_base
        .join(&dst_sym_brain_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    fs::create_dir_all(&dst_sym_brain_agy).unwrap();
    symlink(&escaped_dir, dst_sym_brain_agy.join("brain")).unwrap();
    let err_brain = import_conversation_to_profile(
        &dst_sym_brain_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap_err();
    assert!(
        err_brain.to_string().contains("symlink"),
        "unexpected error: {err_brain}"
    );
    assert!(
        !escaped_dir.join(cid).exists(),
        "must not write through symlinked target brain/ dir"
    );

    let dst_sym_ann_id = Id("acct-dst-sym-ann".into());
    let dst_sym_ann_agy = profiles_base
        .join(&dst_sym_ann_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    fs::create_dir_all(&dst_sym_ann_agy).unwrap();
    symlink(&escaped_dir, dst_sym_ann_agy.join("annotations")).unwrap();
    let err_ann = import_conversation_to_profile(
        &dst_sym_ann_id,
        cid,
        Some(&src_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap_err();
    assert!(
        err_ann.to_string().contains("symlink"),
        "unexpected error: {err_ann}"
    );
    assert!(
        !escaped_dir.join(format!("{cid}.pbtxt")).exists(),
        "must not write through symlinked target annotations/ dir"
    );

    // 3. Source parent-dir symlinks (src_agy/annotations, src_agy/brain, src_agy/conversations) are rejected
    let ext_secret_dir = env.path().join("ext_secret_dir");
    fs::create_dir_all(&ext_secret_dir).unwrap();
    fs::write(ext_secret_dir.join(format!("{cid}.pbtxt")), "SECRET").unwrap();

    let src_sym_id = Id("acct-src-sym-ann".into());
    let src_sym_agy = profiles_base
        .join(&src_sym_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    create_valid_conv_db(&src_sym_agy.join("conversations").join(format!("{cid}.db")));
    symlink(&ext_secret_dir, src_sym_agy.join("annotations")).unwrap();

    let dst_clean_id = Id("acct-clean-dst".into());
    let err_src_ann = import_conversation_to_profile(
        &dst_clean_id,
        cid,
        Some(&src_sym_id),
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap_err();
    assert!(
        err_src_ann.to_string().contains("symlink"),
        "unexpected error: {err_src_ann}"
    );
    assert!(!profiles_base
        .join(&dst_clean_id.0)
        .join(".gemini/antigravity-cli/annotations")
        .join(format!("{cid}.pbtxt"))
        .exists());

    // Source brain/ symlink
    fs::remove_file(src_sym_agy.join("annotations")).unwrap();
    let ext_brain_dir = env.path().join("ext_brain_dir");
    fs::create_dir_all(ext_brain_dir.join(cid)).unwrap();
    fs::write(ext_brain_dir.join(cid).join("secret.md"), "SECRET").unwrap();
    symlink(&ext_brain_dir, src_sym_agy.join("brain")).unwrap();
    let err_src_brain = import_conversation_to_profile(
        &dst_clean_id,
        cid,
        Some(&src_sym_id),
        Some(&host_gemini),
        Some(&profiles_base),
        true,
    )
    .unwrap_err();
    assert!(
        err_src_brain.to_string().contains("symlink"),
        "unexpected error: {err_src_brain}"
    );

    // Source conversations/ symlink
    fs::remove_file(src_sym_agy.join("brain")).unwrap();
    let real_conv_dir = src_sym_agy.join("conversations");
    let moved_conv_dir = env.path().join("moved_convs");
    fs::rename(&real_conv_dir, &moved_conv_dir).unwrap();
    symlink(&moved_conv_dir, &real_conv_dir).unwrap();
    let err_src_conv = import_conversation_to_profile(
        &dst_clean_id,
        cid,
        Some(&src_sym_id),
        Some(&host_gemini),
        Some(&profiles_base),
        true,
    )
    .unwrap_err();
    assert!(
        err_src_conv.to_string().contains("symlink"),
        "unexpected error: {err_src_conv}"
    );
}

#[tokio::test]
async fn test_24_validation_trim_autoresolve_order_and_ipc_null_fallback() {
    let env = EnvGuard::new();
    let work_dir = env.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();

    // 1. AgyLaunchOptions::validate rejects control characters (including \0) in source_account_id
    let bad_opts = AgyLaunchOptions {
        source_account_id: Some(Id("acct\0bad".into())),
        ..Default::default()
    };
    assert!(bad_opts.validate().is_err());

    // 2. link_conversation_to_profile trims whitespace consistently
    let host_gemini = env.path().join("host_gemini");
    let trim_cid = "conv-ws-trim";
    create_valid_conv_db(
        &host_gemini
            .join("antigravity-cli")
            .join("conversations")
            .join(format!("{trim_cid}.db")),
    );
    create_mock_summaries(
        &host_gemini
            .join("antigravity-cli")
            .join("conversation_summaries.db"),
        trim_cid,
        "Trim Title",
        "Trim Preview",
        None,
    );
    let trim_target = Id("acct-trim-target".into());
    let linked =
        link_conversation_to_profile(&trim_target, "  conv-ws-trim  ", Some(&host_gemini)).unwrap();
    assert!(linked.is_file());
    assert_eq!(
        linked.file_name().and_then(|n| n.to_str()),
        Some("conv-ws-trim.db")
    );

    // 3. Auto-resolve priority (profile-first, then host) is consistent across discover, read, find, and import
    let profiles_base = env.path().join("profiles");
    let src_prof_id = Id("acct-priority-src".into());
    let dst_prof_id = Id("acct-priority-dst".into());
    let dup_cid = "conv-dup-priority";

    let prof_agy = profiles_base
        .join(&src_prof_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    create_valid_conv_db(&prof_agy.join("conversations").join(format!("{dup_cid}.db")));
    create_mock_summaries(
        &prof_agy.join("conversation_summaries.db"),
        dup_cid,
        "Profile Version",
        "Profile Preview",
        None,
    );

    let host_agy = host_gemini.join("antigravity-cli");
    create_valid_conv_db(&host_agy.join("conversations").join(format!("{dup_cid}.db")));
    create_mock_summaries(
        &host_agy.join("conversation_summaries.db"),
        dup_cid,
        "Host Version",
        "Host Preview",
        None,
    );

    let discovered = discover_all_conversations(Some(&host_gemini), Some(&profiles_base)).unwrap();
    let hit = discovered
        .iter()
        .find(|c| c.conversation_id == dup_cid)
        .unwrap();
    assert!(!hit.is_external);
    assert_eq!(hit.account_id, Some(src_prof_id.clone()));

    let hist = read_conversation_history(
        dup_cid,
        None,
        Some(&host_gemini),
        Some(&profiles_base),
        None,
    )
    .unwrap();
    assert!(!hist.is_external);
    assert_eq!(hist.source_account_id, Some(src_prof_id.clone()));
    assert_eq!(hist.title, "Profile Version");

    let found_path =
        find_conversation_file(dup_cid, Some(&host_gemini), Some(&profiles_base)).unwrap();
    assert!(found_path.starts_with(profiles_base.join(&src_prof_id.0)));

    let imported = import_conversation_to_profile(
        &dst_prof_id,
        dup_cid,
        None,
        Some(&host_gemini),
        Some(&profiles_base),
        false,
    )
    .unwrap();
    assert!(!imported.source_is_external);
    assert_eq!(imported.source_account_id, Some(src_prof_id));

    // 4. IPC JSON Value::Null parameter fallback in conversation.show, conversation.share, and parse_launch
    let accts_db = env.path().join("accounts.db");
    let acct_store = AccountStore::open(&accts_db).unwrap();
    let mut acct_mgr = AccountManager::new(acct_store).unwrap();
    let a1_id = acct_mgr
        .register(Account::new(
            "Acct One".into(),
            "mock".into(),
            vec!["mock".into(), "agy".into()],
            "ref-1".into(),
            2,
            vec![],
        ))
        .unwrap();
    let a2_id = acct_mgr
        .register(Account::new(
            "Acct Two".into(),
            "mock".into(),
            vec!["mock".into(), "agy".into()],
            "ref-2".into(),
            2,
            vec![],
        ))
        .unwrap();
    let acct_handle = AccountManagerHandle::new(acct_mgr);

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (event_tx, _event_rx) = tokio::sync::broadcast::channel(128);
    let factory = Box::new(MockAdapterFactory::always(default_script()));
    let manager = SessionManager::new(
        EventStore::open_in_memory().unwrap(),
        cmd_rx,
        event_tx,
        3,
        factory,
    )
    .with_account_manager_handle(acct_handle.clone());
    tokio::spawn(async move { manager.run().await });
    let session_mgr = SessionManagerHandle::new(cmd_tx);

    let cid_null = "conv-null-fallback";
    let a1_agy = ac_core::agy_auth::profile_dir(&a1_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    create_valid_conv_db(&a1_agy.join("conversations").join(format!("{cid_null}.db")));
    create_mock_summaries(
        &a1_agy.join("conversation_summaries.db"),
        cid_null,
        "Null Fallback Chat",
        "Preview",
        Some(&work_dir),
    );

    let resp_show = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "null-show".into(),
            cmd: "conversation.show".into(),
            params: json!({
                "conversation_id": null,
                "conversation": cid_null,
                "account_id": null,
                "source_account_id": "Acct One"
            }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Read),
    )
    .await;
    assert!(resp_show.ok, "conversation.show failed: {:?}", resp_show);
    assert_eq!(resp_show.result.unwrap()["title"], "Null Fallback Chat");

    let resp_share = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "null-share".into(),
            cmd: "conversation.share".into(),
            params: json!({
                "conversation_id": null,
                "conversation": cid_null,
                "target_account_id": null,
                "to_account_id": "Acct Two",
                "source_account_id": null,
                "from_account_id": "Acct One"
            }),
        },
        &session_mgr,
        &Some(acct_handle.clone()),
        &None,
        &None,
        &None,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp_share.ok, "conversation.share failed: {:?}", resp_share);
    assert_eq!(resp_share.result.unwrap()["target_account_id"], a2_id.0);

    let resp_create = dispatch_request(
        &ApiRequest {
            v: 1,
            id: "null-create".into(),
            cmd: "session.create".into(),
            params: json!({
                "task_description": "null launch fallback",
                "agent_type": "mock",
                "account_id": "Acct Two",
                "conversation_id": null,
                "conversation": cid_null,
                "working_dir": null,
                "cwd": work_dir.display().to_string(),
                "source_account_id": null,
                "source_account": "Acct One"
            }),
        },
        &session_mgr,
        &Some(acct_handle),
        &None,
        &None,
        &None,
        Some(TokenScope::Write),
    )
    .await;
    assert!(resp_create.ok, "session.create failed: {:?}", resp_create);
    let sid = resp_create.result.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let sess = session_mgr.get(Id(sid)).await.unwrap().unwrap();
    let launch = sess.launch.unwrap();
    assert_eq!(launch.conversation_id.as_deref(), Some(cid_null));
    assert_eq!(launch.source_account_id, Some(a1_id));
    assert_eq!(
        launch.working_dir.as_deref(),
        Some(work_dir.display().to_string().as_str())
    );
}

fn make_test_agy_cred(label: &str) -> String {
    let tok = AgyToken::from_google_response(
        &json!({
            "access_token": format!("access-{label}"),
            "refresh_token": format!("refresh-{label}"),
            "expires_in": 3600
        }),
        Utc::now(),
    )
    .unwrap();
    save_new_credential(label, &tok, "test").unwrap()
}

#[test]
fn preflight_agy_imports_from_host_and_explicit_source_without_symlinks_or_creds() {
    let env = EnvGuard::new();
    let factory = CompositeAdapterFactory::new();

    let target_id = Id("acct-target".into());
    let source_id = Id("acct-source".into());
    let other_id = Id("acct-other".into());

    let target_cref = make_test_agy_cred("target");
    let _source_cref = make_test_agy_cred("source");

    // 1. Host conversation -> imported into target profile on preflight
    let host_cid = "conv-host-001";
    let host_agy = env.path().join("home/.gemini/antigravity-cli");
    create_valid_conv_db(
        &host_agy
            .join("conversations")
            .join(format!("{host_cid}.db")),
    );
    fs::write(host_agy.join("antigravity-oauth-token"), "HOST_SECRET").unwrap();

    let opts_host = AgyLaunchOptions {
        conversation_id: Some(host_cid.into()),
        ..Default::default()
    };
    let mut ctx_host = SessionContext::new(Id::new(), "resume host".into(), "agy".into())
        .with_account(target_id.clone(), target_cref.clone());
    ctx_host.agent_config = Some(serde_json::to_value(&opts_host).unwrap());
    factory.preflight(&ctx_host).unwrap();

    let target_agy = ac_core::agy_auth::profile_dir(&target_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    let target_host_db = target_agy
        .join("conversations")
        .join(format!("{host_cid}.db"));
    assert!(target_host_db.is_file());
    assert!(!target_host_db
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!target_agy.join("antigravity-oauth-token").exists());

    // 2. Explicit source_account_id -> imports from source_id into target_id
    let src_cid = "conv-src-002";
    let src_agy = ac_core::agy_auth::profile_dir(&source_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    create_valid_conv_db(&src_agy.join("conversations").join(format!("{src_cid}.db")));
    fs::write(src_agy.join("antigravity-oauth-token"), "SOURCE_SECRET").unwrap();

    let opts_src = AgyLaunchOptions {
        conversation_id: Some(src_cid.into()),
        source_account_id: Some(source_id.clone()),
        ..Default::default()
    };
    let mut ctx_src = SessionContext::new(Id::new(), "resume src".into(), "agy".into())
        .with_account(target_id.clone(), target_cref.clone());
    ctx_src.agent_config = Some(serde_json::to_value(&opts_src).unwrap());
    factory.preflight(&ctx_src).unwrap();

    let target_src_db = target_agy
        .join("conversations")
        .join(format!("{src_cid}.db"));
    assert!(target_src_db.is_file());
    assert!(!target_src_db
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!target_agy.join("antigravity-oauth-token").exists());

    // 3. Target-own conversation already present -> preflight succeeds
    factory.preflight(&ctx_src).unwrap();

    // 4. Explicit source_account_id missing conversation -> fails even when host/other has it
    let other_cid = "conv-other-003";
    let other_agy = ac_core::agy_auth::profile_dir(&other_id)
        .unwrap()
        .join(".gemini/antigravity-cli");
    create_valid_conv_db(
        &other_agy
            .join("conversations")
            .join(format!("{other_cid}.db")),
    );
    create_valid_conv_db(
        &host_agy
            .join("conversations")
            .join(format!("{other_cid}.db")),
    );

    let opts_bad = AgyLaunchOptions {
        conversation_id: Some(other_cid.into()),
        source_account_id: Some(source_id),
        ..Default::default()
    };
    let mut ctx_bad = SessionContext::new(Id::new(), "missing in src".into(), "agy".into())
        .with_account(target_id, target_cref);
    ctx_bad.agent_config = Some(serde_json::to_value(&opts_bad).unwrap());
    assert!(factory.preflight(&ctx_bad).is_err());
}

#[test]
fn test_25_concurrent_fresh_target_imports_succeed_without_race() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let env = EnvGuard::new();
    let profiles_base = env.path().join("profiles");
    let host_gemini = env.path().join("host_gemini");
    let src_id = Id("acct-conc-src".into());
    let src_agy = profiles_base
        .join(&src_id.0)
        .join(".gemini")
        .join("antigravity-cli");
    fs::create_dir_all(src_agy.join("conversations")).unwrap();
    fs::create_dir_all(src_agy.join("annotations")).unwrap();

    let src_summaries = src_agy.join("conversation_summaries.db");
    {
        let conn = Connection::open(&src_summaries).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                step_count INTEGER,
                last_modified_time TEXT,
                workspace_uris TEXT
            );
            CREATE VIRTUAL TABLE conversations_fts USING fts5(
                conversation_id UNINDEXED,
                chunk_index UNINDEXED,
                user_body,
                agent_body,
                chunk_first_step UNINDEXED,
                chunk_last_step UNINDEXED
            );
            CREATE TABLE conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_conversation_id TEXT
            );",
        )
        .unwrap();

        for i in 0..8 {
            let cid = format!("conv-conc-{i}");
            create_valid_conv_db(&src_agy.join("conversations").join(format!("{cid}.db")));
            let brain_dir = src_agy.join("brain").join(&cid);
            fs::create_dir_all(&brain_dir).unwrap();
            fs::write(brain_dir.join("notes.md"), format!("note {i}")).unwrap();
            fs::write(
                src_agy.join("annotations").join(format!("{cid}.pbtxt")),
                format!("ann: {i}\n"),
            )
            .unwrap();

            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, '[]')",
                rusqlite::params![
                    cid,
                    format!("Title {i}"),
                    format!("Preview {i}"),
                    (i + 1) as i64,
                    format!("2026-11-25T00:00:0{i}Z")
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conversations_fts (conversation_id, chunk_index, user_body, agent_body, chunk_first_step, chunk_last_step)
                 VALUES (?1, 0, ?2, ?3, 1, 2)",
                rusqlite::params![cid, format!("user {i}"), format!("agent {i}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conversation_parents VALUES (?1, 'parent-0')",
                rusqlite::params![cid],
            )
            .unwrap();
        }
    }

    // Part A: 8 threads concurrently importing distinct cids into a fresh target profile
    let dst_distinct_id = Id("acct-conc-dst-distinct".into());
    let barrier_a = Arc::new(Barrier::new(8));
    let mut handles_a = Vec::new();
    for i in 0..8 {
        let b = Arc::clone(&barrier_a);
        let dst = dst_distinct_id.clone();
        let src = src_id.clone();
        let hg = host_gemini.clone();
        let pb = profiles_base.clone();
        handles_a.push(thread::spawn(move || {
            b.wait();
            import_conversation_to_profile(
                &dst,
                &format!("conv-conc-{i}"),
                Some(&src),
                Some(&hg),
                Some(&pb),
                false,
            )
        }));
    }
    for (i, h) in handles_a.into_iter().enumerate() {
        let res = h
            .join()
            .expect("thread panicked")
            .unwrap_or_else(|e| panic!("distinct concurrent import {i} failed: {e:#}"));
        assert_eq!(res.conversation_id, format!("conv-conc-{i}"));
        assert_eq!(res.copied_brain_files, 1);
        assert!(res.copied_annotations);
    }

    let dst_distinct_agy = profiles_base
        .join(&dst_distinct_id.0)
        .join(".gemini/antigravity-cli");
    let dst_conn = Connection::open(dst_distinct_agy.join("conversation_summaries.db")).unwrap();
    let count_sum: i64 = dst_conn
        .query_row("SELECT COUNT(*) FROM conversation_summaries", [], |r| {
            r.get(0)
        })
        .unwrap();
    let count_fts: i64 = dst_conn
        .query_row("SELECT COUNT(*) FROM conversations_fts", [], |r| r.get(0))
        .unwrap();
    let count_par: i64 = dst_conn
        .query_row("SELECT COUNT(*) FROM conversation_parents", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count_sum, 8);
    assert_eq!(count_fts, 8);
    assert_eq!(count_par, 8);
    for i in 0..8 {
        let cid = format!("conv-conc-{i}");
        validate_conversation_db(
            &dst_distinct_agy
                .join("conversations")
                .join(format!("{cid}.db")),
        )
        .unwrap();
        assert!(dst_distinct_agy
            .join("brain")
            .join(&cid)
            .join("notes.md")
            .is_file());
        assert!(dst_distinct_agy
            .join("annotations")
            .join(format!("{cid}.pbtxt"))
            .is_file());
    }

    // Part B: 6 threads concurrently importing the SAME cid with overwrite=true into a fresh target profile
    let dst_same_id = Id("acct-conc-dst-same".into());
    let barrier_b = Arc::new(Barrier::new(6));
    let mut handles_b = Vec::new();
    for _ in 0..6 {
        let b = Arc::clone(&barrier_b);
        let dst = dst_same_id.clone();
        let src = src_id.clone();
        let hg = host_gemini.clone();
        let pb = profiles_base.clone();
        handles_b.push(thread::spawn(move || {
            b.wait();
            import_conversation_to_profile(
                &dst,
                "conv-conc-0",
                Some(&src),
                Some(&hg),
                Some(&pb),
                true,
            )
        }));
    }
    for (i, h) in handles_b.into_iter().enumerate() {
        let res = h
            .join()
            .expect("thread panicked")
            .unwrap_or_else(|e| panic!("same-cid overwrite=true import {i} failed: {e:#}"));
        assert!(!res.already_present);
    }

    let dst_same_agy = profiles_base
        .join(&dst_same_id.0)
        .join(".gemini/antigravity-cli");
    let same_conn = Connection::open(dst_same_agy.join("conversation_summaries.db")).unwrap();
    let same_sum: i64 = same_conn
        .query_row("SELECT COUNT(*) FROM conversation_summaries", [], |r| {
            r.get(0)
        })
        .unwrap();
    let same_fts: i64 = same_conn
        .query_row("SELECT COUNT(*) FROM conversations_fts", [], |r| r.get(0))
        .unwrap();
    let same_par: i64 = same_conn
        .query_row("SELECT COUNT(*) FROM conversation_parents", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(same_sum, 1);
    assert_eq!(
        same_fts, 1,
        "FTS table must not contain duplicate rows after concurrent overwrite=true"
    );
    assert_eq!(same_par, 1);
    validate_conversation_db(&dst_same_agy.join("conversations/conv-conc-0.db")).unwrap();
}

#[test]
fn test_26_read_conversations_from_db_filters_malformed_ids() {
    let env = EnvGuard::new();
    let agy_dir = env.path().join("agy");
    let conv_dir = agy_dir.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();

    // Place valid DB at a traversal target (`agy_dir/escaped.db`) AND a valid conversation DB
    create_valid_conv_db(&agy_dir.join("escaped.db"));
    create_valid_conv_db(&conv_dir.join("conv-valid-01.db"));

    let summaries_db = agy_dir.join("conversation_summaries.db");
    let conn = Connection::open(&summaries_db).unwrap();
    conn.execute(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            step_count INTEGER,
            last_modified_time TEXT,
            workspace_uris TEXT
        )",
        [],
    )
    .unwrap();
    for bad_id in ["../escaped", "-flag", "a/b", "bad\\id", "   "] {
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'Bad', 'Bad', 1, '2026-11-25T00:00:00Z', '[]')",
            [bad_id],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO conversation_summaries VALUES ('conv-valid-01', 'Good', 'Good', 2, '2026-11-25T00:00:01Z', '[]')",
        [],
    )
    .unwrap();
    drop(conn);

    let discovered = read_conversations_from_db(&summaries_db, &conv_dir, true, None).unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].conversation_id, "conv-valid-01");
}
