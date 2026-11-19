//! The private SQLite engine behind [`crate::history::ConversationStore`] and
//! [`crate::media::MediaManager`] (RFC #207, ADR-0007).
//!
//! One connection per store behind a mutex; WAL so other processes may read while this one
//! writes. Opening is defensive but conservative: a file is only moved aside and rebuilt when
//! the engine confirms physical damage. A schema this build cannot read, or a transient
//! failure such as a busy lock or a full disk, leaves the file untouched and reports an
//! `Issue`; a schema newer than this build opens read-only. Every failure is an `Issue`,
//! never a panic (Invariant 8).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use contracts::{Issue, IssueKind};
use rusqlite::{Connection, OpenFlags};

pub(crate) mod artifacts_repo;
pub(crate) mod history_repo;
pub(crate) mod metadata_repo;
mod schema;
pub(crate) mod usage_repo;

pub(crate) use schema::Schema;

/// How much the write-ahead log may grow before a passive checkpoint is due. SQLite's own
/// auto-checkpoint is page-count based and can stall behind a long-lived reader, so the stores
/// also check the sidecar's growth after writes and on a caller tick.
pub(crate) const WAL_CHECKPOINT_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

/// The connection state of one store. `None` means opening failed; the store then answers
/// every operation with an `Issue`.
#[derive(Debug)]
pub(crate) struct Database {
    path: PathBuf,
    connection: Mutex<Option<Connection>>,
    writable: bool,
    /// The `-wal` length at the last threshold check. A passive checkpoint leaves the sidecar
    /// at its high-water mark, so the trigger is growth since this mark, not absolute size.
    wal_checkpoint_mark: AtomicU64,
    /// Test-only count of passive checkpoint attempts, so tests can prove a large log does
    /// not turn every later write into a checkpoint.
    #[cfg(test)]
    pub(crate) checkpoint_runs: AtomicU64,
}

/// Why [`prepare`] did not yield a usable writable connection.
#[derive(Debug)]
enum Problem {
    /// The engine confirmed physical damage; a backup and rebuild is the recovery.
    Damaged(String),
    /// The file is intact but this build cannot use it, or the failure was transient. It must
    /// be left exactly as it is, so a later run or a newer build can still read it.
    Unusable(String),
}

impl Problem {
    fn classify(context: &str, error: rusqlite::Error) -> Self {
        if is_damage(&error) {
            Self::Damaged(format!("{context}: {error}"))
        } else {
            Self::Unusable(format!("{context}: {error}"))
        }
    }

    fn message(self) -> String {
        match self {
            Self::Damaged(message) | Self::Unusable(message) => message,
        }
    }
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

        let opened = open_writable(&path)
            .map_err(|error| Problem::classify("cannot open", error))
            .and_then(|conn| prepare(conn, schema, &path));
        match opened {
            Ok((conn, writable, mut prepared)) => {
                issues.append(&mut prepared);
                (
                    Self {
                        path,
                        connection: Mutex::new(Some(conn)),
                        writable,
                        wal_checkpoint_mark: AtomicU64::new(0),
                        #[cfg(test)]
                        checkpoint_runs: AtomicU64::new(0),
                    },
                    issues,
                )
            }
            Err(Problem::Damaged(error)) => match rebuild(&path, schema) {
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
                            wal_checkpoint_mark: AtomicU64::new(0),
                            #[cfg(test)]
                            checkpoint_runs: AtomicU64::new(0),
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
            Err(Problem::Unusable(error)) => {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "database {} is unavailable ({error}); the file was left untouched",
                        path.display()
                    ),
                ));
                (Self::unavailable(path), issues)
            }
        }
    }

    fn unavailable(path: PathBuf) -> Self {
        Self {
            path,
            connection: Mutex::new(None),
            writable: false,
            wal_checkpoint_mark: AtomicU64::new(0),
            #[cfg(test)]
            checkpoint_runs: AtomicU64::new(0),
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

    /// Whether this run may write to the store. A read-only or unavailable store stays
    /// readable where possible but its files must not be swept as if their rows were current.
    pub(crate) fn writable(&self) -> bool {
        self.writable
    }

    /// Whether a connection exists at all. A read-only store is readable; an unavailable one
    /// is not, and its open failure has already been reported as an `Issue`.
    pub(crate) fn readable(&self) -> bool {
        self.lock().is_some()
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

    /// Checkpoints when the write-ahead log has grown by [`WAL_CHECKPOINT_THRESHOLD_BYTES`]
    /// since the last check. Callers tick this after a write or on their periodic maintenance
    /// so a long-running, write-heavy session cannot let the log grow without a bound. Growth,
    /// not absolute size, is the trigger: a passive checkpoint leaves the sidecar at its
    /// high-water mark, so an absolute check would run one on every later write. The check is a
    /// sidecar metadata read, so an idle or small store does no SQLite work. `None` means no
    /// checkpoint was due. `Some` means the log is now clear of the frames an earlier note may
    /// have warned about — either a checkpoint ran (carrying its issues), or the sidecar shrank
    /// because a truncating checkpoint already finished — so a caller replaces or withdraws the
    /// outstanding note only for `Some`.
    pub(crate) fn checkpoint_if_due(&self) -> Option<Vec<Issue>> {
        if !self.writable {
            return None;
        }
        // An unreadable sidecar cannot prove the log is clear, so keep the mark and any note.
        let size = self.wal_size()?;
        let mark = self.wal_checkpoint_mark.load(Ordering::Relaxed);
        if size < mark {
            // A truncating checkpoint (or a reopen) shrank the file, so the frames an earlier
            // incomplete checkpoint left behind are gone: report "ran with no issue" so a
            // stale warning is withdrawn, and start a new window.
            self.wal_checkpoint_mark.store(size, Ordering::Relaxed);
            return Some(Vec::new());
        }
        if size - mark < WAL_CHECKPOINT_THRESHOLD_BYTES {
            return None;
        }
        Some(self.checkpoint_passive())
    }

    /// The current `-wal` sidecar length: `Some(0)` when it does not exist yet, `None` when it
    /// exists but cannot be read. An unreadable sidecar must not look like a truncated one.
    fn wal_size(&self) -> Option<u64> {
        let wal = sidecar_path(&self.path, "-wal");
        match std::fs::metadata(&wal) {
            Ok(metadata) => Some(metadata.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
            Err(_) => None,
        }
    }

    /// Runs `PRAGMA wal_checkpoint(PASSIVE)`, which copies what it can without blocking a
    /// reader. It never replaces the post-erasure `TRUNCATE` + `VACUUM`. An incomplete result
    /// (a reader still holds a snapshot) is reported as an `Issue` — the log still holds the
    /// frames — and the next write or tick retries.
    pub(crate) fn checkpoint_passive(&self) -> Vec<Issue> {
        if !self.writable {
            return Vec::new();
        }
        #[cfg(test)]
        self.checkpoint_runs.fetch_add(1, Ordering::Relaxed);
        let result = self.with_connection(|conn| -> Result<(), String> {
            let (busy, log, copied): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|error| error.to_string())?;
            // A passive checkpoint always copies the frames no reader needs and reports the
            // rest instead of blocking; a reader snapshot therefore shows up as fewer copied
            // frames, not necessarily as the busy flag.
            if busy != 0 || copied < log {
                return Err(format!(
                    "the passive WAL checkpoint is incomplete ({copied} of {log} frames copied, \
                     busy {busy}); the log will be retried on the next write or tick"
                ));
            }
            Ok(())
        });
        // Advance the window even when the checkpoint was incomplete: a busy log is retried
        // after another threshold of growth, or immediately by the explicit tick, instead of
        // running a checkpoint after every write. If the sidecar cannot be read, keep the old
        // mark rather than treating the failure as a completed checkpoint.
        if let Some(size) = self.wal_size() {
            self.wal_checkpoint_mark.store(size, Ordering::Relaxed);
        }
        match result {
            Ok(()) => Vec::new(),
            Err(issue) => vec![issue],
        }
    }

    /// Checkpoints the WAL and rewrites the file so erased text does not linger in free pages.
    /// A checkpoint that stays busy because a concurrent reader holds a snapshot cannot
    /// truncate the log, so it is reported instead of silently claiming the text is gone.
    pub(crate) fn vacuum(&self) -> Vec<Issue> {
        if !self.writable {
            return Vec::new();
        }
        let result = self.with_connection(|conn| -> Result<(), String> {
            let busy: i64 = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .map_err(|error| error.to_string())?;
            if busy != 0 {
                return Err(format!(
                    "the WAL checkpoint is busy ({busy}); erased pages may remain in the \
                     write-ahead log until the next successful checkpoint"
                ));
            }
            conn.execute_batch("VACUUM;")
                .map_err(|error| error.to_string())
        });
        match result {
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

/// Reads the version without writing, returns a newer-schema file read-only, and otherwise
/// checks integrity before applying or accepting the schema.
fn prepare(
    conn: Connection,
    schema: Schema,
    path: &Path,
) -> Result<(Connection, bool, Vec<Issue>), Problem> {
    let expected = schema.version();

    // Read the version before configuring anything: `journal_mode=WAL` writes the header, so a
    // database from a newer build must not be touched on the way to the read-only reopen.
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| Problem::classify("cannot read the schema version", error))?;
    if version > expected {
        drop(conn);
        let read_only = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| {
            Problem::Unusable(format!("cannot open {} read-only: {error}", path.display()))
        })?;
        configure_read_only(&read_only).map_err(|error| {
            Problem::Unusable(format!(
                "cannot configure the read-only connection: {error}"
            ))
        })?;
        return Ok((
            read_only,
            false,
            vec![Issue::new(
                IssueKind::Failed,
                format!(
                    "database {} uses schema version {version}, newer than this build's \
                     {expected}; opened read-only",
                    path.display()
                ),
            )],
        ));
    }

    // Decide whether this file is one we may write before configuring it: the pragmas below
    // change the file header, and an unsupported or foreign file must stay exactly as it is.
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| Problem::classify("cannot inspect the schema", error))?;
    if version == 0 && tables > 0 {
        return Err(Problem::Unusable(
            "schema version 0 but the file already contains tables".to_owned(),
        ));
    }
    if version > 0 && version < expected && !schema.can_migrate(version) {
        return Err(Problem::Unusable(format!(
            "schema version {version} has no migration path to {expected}"
        )));
    }

    configure(&conn)
        .map_err(|error| Problem::classify("cannot configure the connection", error))?;

    let quick: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|error| Problem::classify("integrity check failed", error))?;
    if quick != "ok" {
        return Err(Problem::Damaged(format!("integrity check failed: {quick}")));
    }

    if version == 0 {
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| Problem::Unusable(format!("cannot start a transaction: {error}")))?;
        schema::apply(&transaction, schema)
            .map_err(|error| Problem::Unusable(format!("cannot create the schema: {error}")))?;
        transaction
            .pragma_update(None, "user_version", expected)
            .map_err(|error| {
                Problem::Unusable(format!("cannot record the schema version: {error}"))
            })?;
        transaction
            .commit()
            .map_err(|error| Problem::Unusable(format!("cannot commit the schema: {error}")))?;
    } else if version < expected {
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| Problem::Unusable(format!("cannot start a transaction: {error}")))?;
        schema::migrate(&transaction, schema, version)
            .map_err(|error| Problem::Unusable(format!("cannot migrate the schema: {error}")))?;
        transaction
            .pragma_update(None, "user_version", expected)
            .map_err(|error| {
                Problem::Unusable(format!("cannot record the schema version: {error}"))
            })?;
        transaction
            .commit()
            .map_err(|error| Problem::Unusable(format!("cannot commit the migration: {error}")))?;
    }

    Ok((conn, true, Vec::new()))
}

/// True only for errors the engine reports as a damaged or non-SQLite file. Anything else
/// (a lock, a permission, a full disk) must not cost the user their database.
fn is_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(
                inner.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

/// The read-only counterpart of [`configure`]: only connection-local settings that never
/// write to the file.
fn configure_read_only(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

/// Moves a damaged file aside (with its WAL and rollback-journal sidecars) and creates a
/// fresh store. A sidecar left at the store path could be replayed into the new file, so a
/// sidecar that cannot be moved aborts the rebuild instead of being ignored.
fn rebuild(path: &Path, schema: Schema) -> Result<(Connection, bool, Vec<Issue>), String> {
    let backup = backup_path(path);
    let main_moved = path.exists();
    if main_moved {
        std::fs::rename(path, &backup).map_err(|error| {
            format!(
                "cannot move the damaged database to {}: {error}",
                backup.display()
            )
        })?;
    }
    let mut moved = Vec::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(path, suffix);
        if !sidecar.exists() {
            continue;
        }
        let moved_to = sidecar_path(&backup, suffix);
        if let Err(error) = std::fs::rename(&sidecar, &moved_to) {
            // Put the main file and any sidecars already moved back, so the store is
            // exactly as it was and can be retried or read by a newer build.
            let problems = restore_store(path, &backup, main_moved, moved);
            return Err(with_restore(
                format!("cannot move {} aside: {error}", sidecar.display()),
                problems,
            ));
        }
        moved.push((moved_to, sidecar));
    }
    let replacement = open_writable(path)
        .map_err(|error| error.to_string())
        .and_then(|conn| prepare(conn, schema, path).map_err(Problem::message));
    match replacement {
        Ok(value) => Ok(value),
        Err(error) => {
            // Creating or initializing the replacement failed; the original must not be left
            // only in a backup the user never sees.
            let problems = restore_store(path, &backup, main_moved, moved);
            Err(with_restore(error, problems))
        }
    }
}

/// Undoes a rebuild's renames: removes a partial replacement, moves the sidecars back, then
/// the main file. Returns what could not be restored.
fn restore_store(
    path: &Path,
    backup: &Path,
    main_moved: bool,
    moved: Vec<(PathBuf, PathBuf)>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if main_moved
        && path.exists()
        && let Err(error) = std::fs::remove_file(path)
    {
        problems.push(format!(
            "cannot remove the partial replacement {}: {error}",
            path.display()
        ));
    }
    for (from, to) in moved.into_iter().rev() {
        if let Err(error) = std::fs::rename(&from, &to) {
            problems.push(format!("cannot restore {}: {error}", to.display()));
        }
    }
    if main_moved && let Err(error) = std::fs::rename(backup, path) {
        problems.push(format!("cannot restore {}: {error}", path.display()));
    }
    problems
}

fn with_restore(error: String, problems: Vec<String>) -> String {
    if problems.is_empty() {
        format!("{error}; the previous store was restored")
    } else {
        format!(
            "{error}; restoring the previous store failed: {}",
            problems.join("; ")
        )
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let stamp = unix_millis(SystemTime::now());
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

/// Milliseconds since the Unix epoch, for SQLite's INTEGER time columns. Pre-epoch times are
/// negative rather than clamped, and values beyond the `i64` range saturate; the store is
/// accurate to the millisecond, which is the resolution erasure and ordering are defined on.
pub(crate) fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

/// The inverse of [`unix_millis`], or `None` for a stored value outside years 1–9999. A row
/// with such a value is unreadable rather than a panic: a corrupted or future-written row must
/// not take the whole store down.
pub(crate) fn from_unix_millis(millis: i64) -> Option<SystemTime> {
    // 0001-01-01T00:00:00Z and 9999-12-31T23:59:59.999Z.
    const MIN_MILLIS: i64 = -62_135_596_800_000;
    const MAX_MILLIS: i64 = 253_402_300_799_999;
    if !(MIN_MILLIS..=MAX_MILLIS).contains(&millis) {
        return None;
    }
    let duration = Duration::from_millis(millis.unsigned_abs());
    if millis >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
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

    /// A missing `-wal` is an empty log, not an unreadable one; a write makes it measurable.
    #[test]
    fn a_missing_wal_sidecar_reads_as_zero_and_a_present_one_is_measured() {
        let dir = crate::testutil::unique_temp_dir("wal-size");
        let path = dir.join("store.sqlite3");
        let missing = super::Database::unavailable(path.clone());
        assert_eq!(missing.wal_size(), Some(0));
        let (db, issues) = super::Database::open(path, super::Schema::History);
        assert!(issues.is_empty(), "{issues:?}");
        assert!(db.wal_size().is_some_and(|size| size > 0));
        std::fs::remove_dir_all(dir).ok();
    }

    /// Extreme stored values are rejected, never a panic from `SystemTime` arithmetic.
    #[test]
    fn extreme_stored_timestamps_are_unreadable_not_fatal() {
        assert!(super::from_unix_millis(i64::MAX).is_none());
        assert!(super::from_unix_millis(i64::MIN).is_none());
        assert!(super::from_unix_millis(0).is_some());
    }

    /// A failed replacement must not leave the original only in a backup.
    #[test]
    fn a_failed_rebuild_restores_the_original_and_its_sidecars() {
        let dir = crate::testutil::unique_temp_dir("rebuild-restore");
        let path = dir.join("store.sqlite3");
        let backup = dir.join("store.sqlite3.corrupt-1-0");
        std::fs::write(&path, b"partial replacement").unwrap();
        std::fs::write(&backup, b"original").unwrap();
        let sidecar = super::sidecar_path(&path, "-wal");
        let moved_sidecar = super::sidecar_path(&backup, "-wal");
        std::fs::write(&moved_sidecar, b"wal").unwrap();

        let problems =
            super::restore_store(&path, &backup, true, vec![(moved_sidecar, sidecar.clone())]);

        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"wal");
        assert!(!backup.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    /// A sidecar left at the store path could be replayed into the fresh database, so the
    /// rebuild moves every sidecar next to the backup before creating the replacement.
    #[test]
    fn rebuild_moves_every_sidecar_before_creating_the_replacement() {
        let dir = crate::testutil::unique_temp_dir("rebuild-sidecars");
        let path = dir.join("store.sqlite3");
        std::fs::write(&path, b"not a database").unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            std::fs::write(format!("{}{suffix}", path.display()), b"stale sidecar").unwrap();
        }

        let (connection, writable, issues) = super::rebuild(&path, super::Schema::History).unwrap();
        drop(connection);

        assert!(writable);
        assert!(issues.is_empty(), "{issues:?}");
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if sidecar.exists() {
                assert_ne!(
                    std::fs::read(&sidecar).unwrap(),
                    b"stale sidecar",
                    "the stale {suffix} was moved aside, not replayed"
                );
            }
        }
        let backups: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert_eq!(
            backups.len(),
            4,
            "the store and its three sidecars were kept together: {backups:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
