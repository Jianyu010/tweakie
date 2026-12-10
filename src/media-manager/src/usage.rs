//! The usage domain: hourly counts of model calls, in `usage.sqlite3` (ADR-0009).
//!
//! A usage record is deliberately not stored. Only the aggregate for one `(hour, mode)` is
//! written, so the file holds no question, answer, title, URL or document — it cannot be
//! full-text searched for what the user was doing. The aggregation and the budget decision
//! live in `ambient-rt`'s ledger; this store is the persistence boundary.

use std::path::{Path, PathBuf};

use contracts::{Issue, IssueKind, UsageBucket};

use crate::database::{Database, Schema, usage_repo};

/// Hourly buckets in `usage.sqlite3`, owned by `media-manager` and exposed through [`crate::api`].
#[derive(Debug)]
pub struct UsageStore {
    db: Database,
    path: PathBuf,
}

impl UsageStore {
    /// Opens the store at `path`. Use [`Self::open_with_issues`] when the opening notes matter.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self::open_with_issues(path).0
    }

    /// Opens the store and returns the `Issue`s from a migration, a corruption rebuild, or a
    /// newer schema.
    pub fn open_with_issues(path: impl Into<PathBuf>) -> (Self, Vec<Issue>) {
        let path = path.into();
        let (db, issues) = Database::open(path.clone(), Schema::Usage);
        let store = Self { db, path };
        (store, issues)
    }

    /// `<data dir>/Tweakie/usage.sqlite3`, the desktop app's location.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("Tweakie").join("usage.sqlite3")
    }

    /// Where the SQLite store lives.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every stored bucket, oldest first, plus notes about rows this build skipped.
    pub fn load(&self) -> (Vec<UsageBucket>, Vec<Issue>) {
        match self.db.with_connection(usage_repo::load_all) {
            Ok((buckets, skipped)) => {
                let issues = if skipped > 0 {
                    vec![Issue::new(
                        IssueKind::Failed,
                        format!(
                            "{skipped} stored usage rows have an unknown mode and were skipped"
                        ),
                    )]
                } else {
                    Vec::new()
                };
                (buckets, issues)
            }
            Err(issue) => (Vec::new(), vec![issue]),
        }
    }

    /// Adds one partial bucket to its `(hour, mode)` row. A failed write is returned for the
    /// caller to surface; the caller's in-memory ledger remains authoritative for this run.
    pub fn add(&mut self, bucket: &UsageBucket) -> Vec<Issue> {
        match self
            .db
            .with_writable_connection(|conn| usage_repo::add(conn, bucket))
        {
            Ok(()) => self.db.checkpoint_if_due().unwrap_or_default(),
            Err(issue) => vec![issue],
        }
    }

    /// Removes buckets whose hour starts before `before_hour`.
    pub fn prune(&mut self, before_hour: u64) -> Vec<Issue> {
        match self
            .db
            .with_writable_connection(|conn| usage_repo::prune(conn, before_hour))
        {
            Ok(_) => Vec::new(),
            Err(issue) => vec![issue],
        }
    }

    /// Removes every stored hour and vacuums so the counts do not linger in free pages.
    pub fn clear(&mut self) -> Vec<Issue> {
        match self.db.with_writable_connection(usage_repo::clear) {
            Ok(_) => self.db.vacuum(),
            Err(issue) => vec![issue],
        }
    }

    /// Runs a passive WAL checkpoint for a caller's periodic tick.
    pub fn checkpoint(&mut self) -> Vec<Issue> {
        self.db.checkpoint_passive()
    }
}

#[cfg(test)]
mod tests {
    use contracts::UsageMode;

    use super::*;
    use crate::testutil::unique_temp_dir;

    fn temp_path() -> PathBuf {
        unique_temp_dir("usage").join("usage.sqlite3")
    }

    fn bucket(hour: u64, mode: UsageMode) -> UsageBucket {
        UsageBucket {
            hour,
            mode,
            calls: 1,
            input_tokens: 812,
            output_tokens: 28,
            cached_tokens: 640,
            images: 1,
            spoke: 1,
            ..UsageBucket::default()
        }
    }

    #[test]
    fn buckets_survive_a_reopen_and_accumulate() {
        let path = temp_path();
        {
            let mut store = UsageStore::open(&path);
            assert!(store.add(&bucket(3_600, UsageMode::Dialogue)).is_empty());
            assert!(store.add(&bucket(3_600, UsageMode::Dialogue)).is_empty());
            assert!(store.add(&bucket(3_600, UsageMode::Proactive)).is_empty());
        }

        let store = UsageStore::open(&path);
        let (loaded, issues) = store.load();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(loaded.len(), 2);
        let dialogue = loaded
            .iter()
            .find(|bucket| bucket.mode == UsageMode::Dialogue)
            .unwrap();
        assert_eq!(dialogue.calls, 2);
        assert_eq!(dialogue.input_tokens, 1_624);
        assert_eq!(dialogue.output_tokens, 56);
        assert_eq!(dialogue.cached_tokens, 1_280);
        assert_eq!(dialogue.images, 2);
        assert_eq!(dialogue.spoke, 2);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn clear_removes_disk_and_a_reopen_is_empty() {
        let path = temp_path();
        let mut store = UsageStore::open(&path);
        store.add(&bucket(3_600, UsageMode::Dialogue));
        assert!(store.clear().is_empty());

        let reopened = UsageStore::open(&path);
        let (loaded, issues) = reopened.load();
        assert!(issues.is_empty(), "{issues:?}");
        assert!(
            loaded.is_empty(),
            "a cleared ledger reads empty after restart"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn pruning_removes_only_hours_before_the_cutoff() {
        let path = temp_path();
        let mut store = UsageStore::open(&path);
        store.add(&bucket(7_200, UsageMode::Dialogue));
        store.add(&bucket(10_800, UsageMode::Dialogue));

        assert!(store.prune(10_800).is_empty());

        let (loaded, issues) = store.load();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].hour, 10_800);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The file contains counts and mode names only. No record content is ever passed to the
    /// store, so this pins the schema shape rather than trusting a comment.
    #[test]
    fn the_schema_has_no_content_columns() {
        let path = temp_path();
        let mut store = UsageStore::open(&path);
        store.add(&bucket(3_600, UsageMode::Dialogue));
        let conn = rusqlite::Connection::open(&path).unwrap();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(usage_hours)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for forbidden in [
            "question", "answer", "title", "url", "document", "body", "text",
        ] {
            assert!(
                !columns.iter().any(|column| column.contains(forbidden)),
                "{forbidden} must not be a usage column: {columns:?}"
            );
        }
        drop(conn);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// v1 counts read back with zero tool rounds after the migration adds the column (#546).
    #[test]
    fn a_v1_usage_database_gains_the_tool_column() {
        let path = temp_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE usage_hours (
                    hour          INTEGER NOT NULL,
                    mode          TEXT NOT NULL,
                    calls         INTEGER NOT NULL DEFAULT 0,
                    input_tokens  INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    cached_tokens INTEGER NOT NULL DEFAULT 0,
                    images        INTEGER NOT NULL DEFAULT 0,
                    spoke         INTEGER NOT NULL DEFAULT 0,
                    silent        INTEGER NOT NULL DEFAULT 0,
                    errors        INTEGER NOT NULL DEFAULT 0,
                    over_budget   INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (hour, mode)
                );
                INSERT INTO usage_hours (hour, mode, calls, spoke, silent)
                VALUES (3600, 'dialogue', 3, 2, 1);
                PRAGMA user_version = 1;
                ",
            )
            .unwrap();
        }

        let store = UsageStore::open(&path);
        let (loaded, issues) = store.load();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].tool, 0);
        assert_eq!((loaded[0].spoke, loaded[0].silent), (2, 1));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// A corrupted or future row must not make the whole ledger unreadable.
    #[test]
    fn an_unknown_mode_row_is_skipped_and_reported() {
        let path = temp_path();
        let mut store = UsageStore::open(&path);
        store.add(&bucket(3_600, UsageMode::Dialogue));
        store.add(&bucket(3_600, UsageMode::Proactive));
        drop(store);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO usage_hours (hour, mode, calls) VALUES (?1, 'future-mode', 1)",
                [3_600i64],
            )
            .unwrap();
        }

        let store = UsageStore::open(&path);
        let (loaded, issues) = store.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].message.contains("unknown mode"), "{issues:?}");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
