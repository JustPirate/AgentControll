//! Agent Control core library.
//!
//! Exposes the event store, state machine, session manager,
//! adapter contract, control API server, account manager,
//! and project registry.

pub mod account_manager;
pub mod adapter;
pub mod agy_auth;
pub mod agy_discovery;
pub mod agy_launch;
pub mod claude_auth;
pub mod config;
pub mod credentials;
pub mod doctor;
pub mod event_store;
pub mod interaction_hub;
pub mod ipc;
pub mod notifications;
pub mod platform;
pub mod policy_engine;
pub mod presets;
pub mod project_registry;
pub mod sandbox;
pub mod session;
pub mod settings;
pub mod theme;
pub mod types;
pub mod web;
pub mod ws;

/// Lock a `std::sync::Mutex`, recovering the inner value with a warning if poisoned.
pub(crate) fn lock_or_recover<'a, T>(
    mutex: &'a std::sync::Mutex<T>,
    label: &str,
) -> std::sync::MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::warn!("{label} mutex was poisoned; recovering inner state");
        poisoned.into_inner()
    })
}

/// Acquire a read guard on a `std::sync::RwLock`, recovering if poisoned.
pub(crate) fn read_or_recover<'a, T>(
    rwlock: &'a std::sync::RwLock<T>,
    label: &str,
) -> std::sync::RwLockReadGuard<'a, T> {
    rwlock.read().unwrap_or_else(|poisoned| {
        tracing::warn!("{label} rwlock (read) was poisoned; recovering inner state");
        poisoned.into_inner()
    })
}

/// Acquire a write guard on a `std::sync::RwLock`, recovering if poisoned.
pub(crate) fn write_or_recover<'a, T>(
    rwlock: &'a std::sync::RwLock<T>,
    label: &str,
) -> std::sync::RwLockWriteGuard<'a, T> {
    rwlock.write().unwrap_or_else(|poisoned| {
        tracing::warn!("{label} rwlock (write) was poisoned; recovering inner state");
        poisoned.into_inner()
    })
}

/// Returns `true` for transient socket accept errors that should be retried after a short delay.
pub fn is_transient_accept_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    ) {
        return true;
    }
    false
}

/// Open a SQLite file connection (creating parent dirs if needed) with a 5-second `busy_timeout`.
pub(crate) fn open_sqlite_connection(
    path: &std::path::Path,
) -> anyhow::Result<rusqlite::Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("creating db directory {}: {e}", parent.display()))?;
    }
    let conn = rusqlite::Connection::open(path)
        .map_err(|e| anyhow::anyhow!("opening sqlite db {}: {e}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| anyhow::anyhow!("setting sqlite busy_timeout: {e}"))?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_accept_error_classification() {
        assert!(is_transient_accept_error(&std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset"
        )));
        assert!(is_transient_accept_error(&std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "intr"
        )));
        #[cfg(unix)]
        assert!(is_transient_accept_error(
            &std::io::Error::from_raw_os_error(libc::EMFILE)
        ));
        assert!(!is_transient_accept_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "perm"
        )));
    }

    #[test]
    fn sqlite_open_busy_timeout_waits_out_brief_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrent.db");

        // Initialize schema once
        let store1 = crate::event_store::EventStore::open(&db_path).unwrap();
        drop(store1);

        // Hold an IMMEDIATE write transaction on a raw connection briefly while another
        // EventStore opens and appends — busy_timeout(5s) prevents immediate SQLITE_BUSY.
        let lock_conn = rusqlite::Connection::open(&db_path).unwrap();
        lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            let _ = lock_conn.execute_batch("COMMIT;");
        });

        let mut store2 = crate::event_store::EventStore::open(&db_path).unwrap();
        let mut ev = crate::types::AgentEvent::new(
            crate::types::EventKind::SessionCreated,
            Some(crate::types::Id::from("s-concurrent")),
            serde_json::json!({}),
            "test",
        );
        store2.append(&mut ev).unwrap();
        holder.join().unwrap();
        assert_eq!(store2.max_seq().unwrap(), 1);
    }
}
