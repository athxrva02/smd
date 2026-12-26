//! SQLite capability configuration and diagnostic probe.

use crate::error::{StoreError, StoreResult};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::{fs::OpenOptions, path::Path, time::Duration};

pub const MIN_SQLITE_VERSION_NUMBER: i32 = 3_051_003;

#[derive(Debug, Clone, Serialize)]
pub struct SqliteSettings {
    pub sqlite_version: String,
    pub sqlite_version_number: i32,
    pub journal_mode: String,
    pub synchronous: i64,
    pub foreign_keys: bool,
    pub busy_timeout_ms: i64,
    pub wal_autocheckpoint: i64,
    pub fullfsync: bool,
    pub compile_options: Vec<String>,
}

/// Create a brand-new database file exclusively with mode `0600` on Unix.
/// Existing files and symlinks are never overwritten.
pub(crate) fn create_exclusive_db_file(path: &Path) -> StoreResult<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    drop(options.open(path)?);
    Ok(())
}

/// Open an existing database file without silently creating a new one.
pub(crate) fn open_existing_connection(path: &Path) -> StoreResult<Connection> {
    if !path.exists() {
        return Err(StoreError::NotFound(format!(
            "database file does not exist: {}",
            path.display()
        )));
    }
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Configuration(format!(
            "refusing to open symlink database path: {}",
            path.display()
        )));
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(connection)
}

/// Apply and verify all mandatory SMD SQLite durability pragmas (STORAGE.md §1).
pub(crate) fn configure_and_verify_connection(
    connection: &Connection,
) -> StoreResult<SqliteSettings> {
    if rusqlite::version_number() < MIN_SQLITE_VERSION_NUMBER {
        return Err(StoreError::UnsupportedVersion(format!(
            "SQLite {} lacks the required minimum 3.51.3",
            rusqlite::version()
        )));
    }
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "wal_autocheckpoint", 0)?;
    #[cfg(target_os = "macos")]
    connection.pragma_update(None, "fullfsync", "ON")?;

    let mut statement = connection.prepare("PRAGMA compile_options")?;
    let compile_options = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    drop(statement);

    let settings = SqliteSettings {
        sqlite_version: rusqlite::version().into(),
        sqlite_version_number: rusqlite::version_number(),
        journal_mode: connection.pragma_query_value(None, "journal_mode", |r| r.get(0))?,
        synchronous: connection.pragma_query_value(None, "synchronous", |r| r.get(0))?,
        foreign_keys: connection
            .pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0))?
            == 1,
        busy_timeout_ms: connection.pragma_query_value(None, "busy_timeout", |r| r.get(0))?,
        wal_autocheckpoint: connection
            .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))?,
        fullfsync: connection.pragma_query_value(None, "fullfsync", |r| r.get::<_, i64>(0))? == 1,
        compile_options,
    };

    if !settings.journal_mode.eq_ignore_ascii_case("wal")
        || settings.synchronous != 2
        || !settings.foreign_keys
        || settings.busy_timeout_ms != 5000
        || settings.wal_autocheckpoint != 0
    {
        return Err(StoreError::Configuration(format!(
            "unexpected effective settings: {settings:?}"
        )));
    }
    #[cfg(target_os = "macos")]
    if !settings.fullfsync {
        return Err(StoreError::Configuration("fullfsync is not enabled".into()));
    }
    Ok(settings)
}

/// Owns one configured connection to an exclusively created diagnostic database.
pub struct SqliteProbe {
    connection: Connection,
    settings: SqliteSettings,
}

impl SqliteProbe {
    /// Caller must supply an existing private parent directory on a local
    /// filesystem. Existing files (including symlinks) are never overwritten.
    pub fn create(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        create_exclusive_db_file(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::configure(connection)
    }

    fn configure(connection: Connection) -> StoreResult<Self> {
        let settings = configure_and_verify_connection(&connection)?;
        Ok(Self {
            connection,
            settings,
        })
    }

    pub fn settings(&self) -> &SqliteSettings {
        &self.settings
    }

    /// Checks SQLite B-tree integrity only (for the standalone probe).
    pub fn integrity_check(&self) -> StoreResult<()> {
        let result: String = self
            .connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if result != "ok" {
            return Err(StoreError::Configuration(result));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_actual_settings_and_rejects_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.sqlite");
        let probe = SqliteProbe::create(&path).unwrap();
        assert!(probe.settings().sqlite_version_number >= MIN_SQLITE_VERSION_NUMBER);
        assert_eq!(probe.settings().synchronous, 2);
        assert_eq!(probe.settings().journal_mode, "wal");
        probe.integrity_check().unwrap();
        assert!(matches!(SqliteProbe::create(&path), Err(StoreError::Io(_))));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn committed_rows_survive_reopen_and_abandoned_transaction_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.sqlite");
        {
            let mut probe = SqliteProbe::create(&path).unwrap();
            probe
                .connection
                .execute_batch(
                    "CREATE TABLE probe_data (id INTEGER PRIMARY KEY, value TEXT NOT NULL);",
                )
                .unwrap();
            {
                let transaction = probe.connection.transaction().unwrap();
                transaction
                    .execute("INSERT INTO probe_data VALUES (1, 'accepted')", [])
                    .unwrap();
                transaction.commit().unwrap();
            }
            {
                let transaction = probe.connection.transaction().unwrap();
                transaction
                    .execute("INSERT INTO probe_data VALUES (2, 'rolled back')", [])
                    .unwrap();
            }
        }
        let reopened = SqliteProbe::configure(Connection::open(path).unwrap()).unwrap();
        let values = reopened
            .connection
            .prepare("SELECT value FROM probe_data ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(values, ["accepted"]);
        reopened.integrity_check().unwrap();
    }
}
