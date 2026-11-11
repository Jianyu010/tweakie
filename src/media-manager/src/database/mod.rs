//! The private SQLite engine behind [`crate::history::ConversationStore`] and
//! [`crate::media::MediaManager`] (RFC #207, ADR-0007).
//!
//! One connection per store behind a mutex; WAL so other processes may read while this one
//! writes. Opening is defensive: an integrity check runs first, a damaged file is moved aside
//! and rebuilt, and a schema newer than this build opens read-only. Every failure is an
//! `Issue`, never a panic (Invariant 8).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contracts::{Issue, IssueKind};
use rusqlite::{Connection, OpenFlags};

pub(crate) mod history_repo;
pub(crate) mod metadata_repo;
mod schema;

pub(crate) use schema::{SCHEMA_VERSION, Schema};

/// The connection state of one store. `None` means opening and the one rebuild attempt both
/// failed; the store then answers every operation with an `Issue`.
#[derive(Debug)]
pub(crate) struct Database {
    path: PathBuf,
    connection: Mutex<Option<Connection>>,
    writable: bool,
}

impl Database {
    /// Opens (creating if needed) the database at `path` for `schema`, recovering from damage
    /// or an unsupported newer schema.
    pub(crate) fn open(path: PathBuf, schema: Schema) -> (Self, Vec<Issue>) {
        let mut issues = Vec::new();
        if let Err(error) = fts5_available() {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!(
                    "this platform's SQLite build cannot do FTS5 ({error}); {} was not opened",
                    path.display()
                ),
            ));
            return (Self::unavailable(path), issues);
        }
        if is_symlink(&path) {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!(
                    "{} is a symlink; refusing to open a store through it",
                    path.display()
                ),
            ));
            return (Self::unavailable(path), issues);
        }
        if let Some(parent) = path.parent() {
            if is_symlink(parent) {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} is a symlink; refusing to open a store beneath it",
                        parent.display()
                    ),
                ));
                return (Self::unavailable(path), issues);
            }
            if let Err(error) = std::fs::create_dir_all(parent) {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!("cannot create {}: {error}", parent.display()),
                ));
                return (Self::unavailable(path), issues);
            }
        }

        match open_writable(&path)
            .map_err(|error| error.to_string())
            .and_then(|conn| prepare(conn, schema, &path))
        {
            Ok((conn, writable, mut prepared)) => {
                issues.append(&mut prepared);
                (
                    Self {
                        path,
                        connection: Mutex::new(Some(conn)),
                        writable,
                    },
                    issues,
                )
            }
            Err(error) => match rebuild(&path, schema) {
                Ok((conn, writable, mut recovered)) => {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "database {} could not be opened ({error}); the old file was kept \
                             as a backup and a new store was created",
                            path.display()
                        ),
                    ));
                    issues.append(&mut recovered);
                    (
                        Self {
                            path,
                            connection: Mutex::new(Some(conn)),
                            writable,
                        },
                        issues,
                    )
                }
                Err(rebuild_error) => {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "database {} is unavailable ({error}); rebuilding failed: \
                             {rebuild_error}",
                            path.display()
                        ),
                    ));
                    (Self::unavailable(path), issues)
                }
            },
        }
    }

    fn unavailable(path: PathBuf) -> Self {
        Self {
            path,
            connection: Mutex::new(None),
            writable: false,
        }
    }

    /// Runs `f` with the connection, mapping a closed store or a store error to an `Issue`.
    pub(crate) fn with_connection<T, E: std::fmt::Display>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, Issue> {
        let guard = self.lock();
        let conn = guard.as_ref().ok_or_else(|| {
            Issue::new(
                IssueKind::Failed,
                format!("database {} is unavailable", self.path.display()),
            )
        })?;
        f(conn).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("database {}: {error}", self.path.display()),
            )
        })
    }

    /// As [`Self::with_connection`], but refuses when the store opened read-only.
    pub(crate) fn with_writable_connection<T, E: std::fmt::Display>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, Issue> {
        if !self.writable {
            return Err(Issue::new(
                IssueKind::Failed,
                format!(
                    "database {} is read-only in this build (newer schema or unavailable store)",
                    self.path.display()
                ),
            ));
        }
        self.with_connection(f)
    }

    /// Checkpoints the WAL and rewrites the file so erased text does not linger in free pages.
    pub(crate) fn vacuum(&self) -> Vec<Issue> {
        if !self.writable {
            return Vec::new();
        }
        match self.with_connection(|conn| {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            conn.execute_batch("VACUUM;")
        }) {
            Ok(()) => Vec::new(),
            Err(issue) => vec![issue],
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Connection>> {
        self.connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

/// The schemas need FTS5; the platform library is not guaranteed to include it, so checking
/// once up front turns a missing module into a clear `Issue` instead of a corruption rebuild.
fn fts5_available() -> Result<(), String> {
    let conn = Connection::open_in_memory().map_err(|error| error.to_string())?;
    conn.execute_batch("CREATE VIRTUAL TABLE fts5_probe USING fts5(text);")
        .map_err(|error| error.to_string())
}

fn open_writable(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

fn prepare(
    conn: Connection,
    schema: Schema,
    path: &Path,
) -> Result<(Connection, bool, Vec<Issue>), String> {
    configure(&conn).map_err(|error| error.to_string())?;

    let quick: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if quick != "ok" {
        return Err(format!("integrity check failed: {quick}"));
    }

    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if version > SCHEMA_VERSION {
        drop(conn);
        let read_only = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| error.to_string())?;
        return Ok((
            read_only,
            false,
            vec![Issue::new(
                IssueKind::Failed,
                format!(
                    "database {} uses schema version {version}, newer than this build's \
                     {SCHEMA_VERSION}; opened read-only",
                    path.display()
                ),
            )],
        ));
    }

    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;

    if version == 0 {
        if tables > 0 {
            return Err("schema version 0 but the file already contains tables".into());
        }
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        schema::apply(&transaction, schema).map_err(|error| error.to_string())?;
        transaction
            .pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
    } else if version < SCHEMA_VERSION {
        return Err(format!("schema version {version} has no migration path"));
    }

    Ok((conn, true, Vec::new()))
}

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

/// Moves a damaged file aside (with its WAL sidecars) and creates a fresh store.
fn rebuild(path: &Path, schema: Schema) -> Result<(Connection, bool, Vec<Issue>), String> {
    if path.exists() {
        let backup = backup_path(path);
        std::fs::rename(path, &backup).map_err(|error| {
            format!(
                "cannot move the damaged database to {}: {error}",
                backup.display()
            )
        })?;
        for suffix in ["-wal", "-shm"] {
            let sidecar = sidecar_path(path, suffix);
            if sidecar.exists() {
                std::fs::rename(&sidecar, sidecar_path(&backup, suffix)).ok();
            }
        }
    }
    let conn = open_writable(path).map_err(|error| error.to_string())?;
    prepare(conn, schema, path)
}

fn backup_path(path: &Path) -> PathBuf {
    let stamp = unix_seconds(SystemTime::now());
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    for round in 0..100 {
        let candidate = path.with_file_name(format!("{name}.corrupt-{stamp}-{round}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_file_name(format!("{name}.corrupt-{stamp}"))
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    path.with_file_name(format!("{name}{suffix}"))
}

/// Seconds since the Unix epoch, for SQLite's INTEGER time columns. Pre-epoch times are
/// negative rather than clamped, so ordering stays exact.
pub(crate) fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().min(i64::MAX as u64) as i64,
        Err(error) => -(error.duration().as_secs().min(i64::MAX as u64) as i64),
    }
}

pub(crate) fn from_unix_seconds(seconds: i64) -> SystemTime {
    if seconds >= 0 {
        UNIX_EPOCH + Duration::from_secs(seconds as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs())
    }
}

/// Turns free text into an FTS5 query of quoted, AND-ed terms, so user punctuation cannot be
/// read as FTS syntax.
pub(crate) fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = text
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

#[cfg(test)]
mod tests {
    /// The platform library should provide FTS5; a failure here explains why every store is
    /// unavailable rather than looking like a storage bug.
    #[test]
    fn the_platform_sqlite_has_fts5() {
        super::fts5_available().unwrap();
    }
}
