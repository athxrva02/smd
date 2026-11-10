//! SQLite capability and configuration probe for the first implementation increment.
//!
//! This is not yet the SMD DurableStore: it does not persist proposals, accepted
//! workspace state or identity history. Configuration checks are a prerequisite,
//! not evidence of the complete crash/power-loss guarantee.

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::{fmt, fs::OpenOptions, path::Path, time::Duration};

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    UnsupportedVersion(String),
    Configuration(String),
}
impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "database file: {e}"),
            Self::Sqlite(e) => write!(f, "SQLite: {e}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "SQLite {v} lacks the required minimum 3.51.3")
            }
            Self::Configuration(e) => write!(f, "SQLite configuration: {e}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<std::io::Error> for StoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<rusqlite::Error> for StoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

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

/// Owns one configured connection to an exclusively created diagnostic database.
pub struct SqliteProbe {
    connection: Connection,
    settings: SqliteSettings,
}

impl SqliteProbe {
    /// Caller must supply an existing private parent directory on a local
    /// filesystem. Existing files (including symlinks) are never overwritten.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        drop(options.open(path)?);
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::configure(connection)
    }

    fn configure(connection: Connection) -> Result<Self, StoreError> {
        if rusqlite::version_number() < 3_051_003 {
            return Err(StoreError::UnsupportedVersion(rusqlite::version().into()));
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
            fullfsync: connection.pragma_query_value(None, "fullfsync", |r| r.get::<_, i64>(0))?
                == 1,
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
        Ok(Self {
            connection,
            settings,
        })
    }

    pub fn settings(&self) -> &SqliteSettings {
        &self.settings
    }

    /// Checks database integrity only; does not validate the not-yet-implemented
    /// SMD object graph or provide a power-loss test.
    pub fn integrity_check(&self) -> Result<(), StoreError> {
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
        assert!(probe.settings().sqlite_version_number >= 3_051_003);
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
