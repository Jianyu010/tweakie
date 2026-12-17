//! The private SQLite schemas, one per state domain (RFC #207, ADR-0007, ADR-0009).
//!
//! History, media metadata and usage hours live in separate files with their own
//! `user_version`, so a future change to one domain cannot rewrite or corrupt the other.
//! Every statement here is idempotent; [`apply`] is only called for a database whose
//! `user_version` is 0.

use rusqlite::Connection;

/// Which domain a database file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Schema {
    /// `history.sqlite3`: conversations and their turns.
    History,
    /// `media.sqlite3`: structured metadata records.
    Media,
    /// `usage.sqlite3`: hourly token and call counts, never content.
    Usage,
}

impl Schema {
    /// The schema version this crate writes for this domain. A database with a higher version
    /// is opened read-only; the two domains version independently, so a change to one never
    /// reinterprets the other.
    pub(crate) fn version(self) -> i64 {
        match self {
            Self::History => 3,
            Self::Media => 2,
            // v2 adds the tool-round counter (#546): a step-by-step call that ends in a tool
            // call is work, not the model staying silent.
            Self::Usage => 2,
        }
    }

    /// Whether this build knows how to upgrade `from` to [`Self::version`]. An unknown
    /// intermediate version is left untouched rather than guessed at (ADR-0007).
    pub(crate) fn can_migrate(self, from: i64) -> bool {
        matches!(
            (self, from),
            (Self::History, 1 | 2) | (Self::Media, 1) | (Self::Usage, 1)
        )
    }
}

/// Upgrades a store from `from` to the schema's current version. The caller runs this in a
/// transaction and records the new `user_version` there, so a failed migration leaves the file
/// exactly as it was.
pub(crate) fn migrate(conn: &Connection, schema: Schema, from: i64) -> rusqlite::Result<()> {
    match (schema, from) {
        // v2 adds the conversation's answer mode (#440); v3 adds the turn's tool-call count.
        (Schema::History, 1) => {
            conn.execute_batch(HISTORY_V2_MODE)?;
            conn.execute_batch(HISTORY_V3_TOOL_CALLS)
        }
        (Schema::History, 2) => conn.execute_batch(HISTORY_V3_TOOL_CALLS),
        // v2 adds the content-addressed artifact index (#220); the metadata tables and their
        // FTS triggers are unchanged.
        (Schema::Media, 1) => conn.execute_batch(ARTIFACTS),
        // v2 adds the tool-round counter; existing rows read it as zero.
        (Schema::Usage, 1) => conn.execute_batch(USAGE_V2_TOOL),
        (schema, from) => Err(rusqlite::Error::InvalidParameterName(format!(
            "no migration for {schema:?} schema version {from}"
        ))),
    }
}

/// Creates the tables, indexes, FTS5 indexes and triggers for `schema`.
pub(crate) fn apply(conn: &Connection, schema: Schema) -> rusqlite::Result<()> {
    match schema {
        Schema::History => apply_history(conn),
        Schema::Media => apply_media(conn),
        Schema::Usage => apply_usage(conn),
    }
}

fn apply_history(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS conversations (
            id           TEXT PRIMARY KEY NOT NULL,
            allowed_apps TEXT,
            mode         TEXT,
            created_at   INTEGER NOT NULL,
            updated_at   INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS turns (
            turn_id             INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_id     TEXT NOT NULL
                                REFERENCES conversations(id) ON DELETE CASCADE,
            position            INTEGER NOT NULL,
            question            TEXT NOT NULL,
            answer              TEXT NOT NULL,
            context_description TEXT NOT NULL,
            asked_at            INTEGER NOT NULL,
            tool_calls          INTEGER NOT NULL DEFAULT 0,
            UNIQUE(conversation_id, position)
        );

        CREATE INDEX IF NOT EXISTS turns_by_time ON turns(asked_at);
        CREATE INDEX IF NOT EXISTS turns_by_conversation ON turns(conversation_id, position);

        CREATE VIRTUAL TABLE IF NOT EXISTS turns_fts USING fts5(
            question,
            answer,
            context_description,
            content='turns',
            content_rowid='turn_id',
            tokenize='unicode61'
        );

        CREATE TRIGGER IF NOT EXISTS turns_ai AFTER INSERT ON turns BEGIN
            INSERT INTO turns_fts(rowid, question, answer, context_description)
            VALUES (new.turn_id, new.question, new.answer, new.context_description);
        END;

        CREATE TRIGGER IF NOT EXISTS turns_ad AFTER DELETE ON turns BEGIN
            INSERT INTO turns_fts(turns_fts, rowid, question, answer, context_description)
            VALUES ('delete', old.turn_id, old.question, old.answer, old.context_description);
        END;

        CREATE TRIGGER IF NOT EXISTS turns_au AFTER UPDATE ON turns BEGIN
            INSERT INTO turns_fts(turns_fts, rowid, question, answer, context_description)
            VALUES ('delete', old.turn_id, old.question, old.answer, old.context_description);
            INSERT INTO turns_fts(rowid, question, answer, context_description)
            VALUES (new.turn_id, new.question, new.answer, new.context_description);
        END;
        ",
    )
}

fn apply_media(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(METADATA)?;
    conn.execute_batch(ARTIFACTS)
}

/// One row per `(hour, mode)`. Counts only: there is deliberately no column for a question,
/// title, URL or document, so nothing in this file can be full-text searched for content.
fn apply_usage(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS usage_hours (
            hour          INTEGER NOT NULL,
            mode          TEXT NOT NULL,
            calls         INTEGER NOT NULL DEFAULT 0,
            input_tokens  INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cached_tokens INTEGER NOT NULL DEFAULT 0,
            images        INTEGER NOT NULL DEFAULT 0,
            spoke         INTEGER NOT NULL DEFAULT 0,
            tool          INTEGER NOT NULL DEFAULT 0,
            silent        INTEGER NOT NULL DEFAULT 0,
            errors        INTEGER NOT NULL DEFAULT 0,
            over_budget   INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (hour, mode)
        );

        CREATE INDEX IF NOT EXISTS usage_hours_by_time ON usage_hours(hour);
        ",
    )
}

/// Usage v1 → v2: counts the calls that ended in a tool call, so a step-by-step tool round is
/// not reported as silence (#546).
const USAGE_V2_TOOL: &str = "ALTER TABLE usage_hours ADD COLUMN tool INTEGER NOT NULL DEFAULT 0";

/// History v1 → v2: a conversation remembers the answer mode the user picked. `NULL` is
/// "never chosen" and replays as a single-turn answer.
const HISTORY_V2_MODE: &str = "ALTER TABLE conversations ADD COLUMN mode TEXT";

/// History v2 → v3: a turn remembers how many tool calls its run made; existing rows read 0.
const HISTORY_V3_TOOL_CALLS: &str =
    "ALTER TABLE turns ADD COLUMN tool_calls INTEGER NOT NULL DEFAULT 0";

/// The artifact index: one row per logical name, pointing at a content-addressed object under
/// `base/media/objects/`. Several names may share one object (dedup), while `name` stays unique
/// so name → bytes → hash identity is exact.
const ARTIFACTS: &str = "
        CREATE TABLE IF NOT EXISTS artifacts (
            media_id   TEXT PRIMARY KEY NOT NULL,
            name       TEXT NOT NULL UNIQUE,
            object     TEXT NOT NULL,
            sha256     TEXT NOT NULL,
            media_type TEXT NOT NULL,
            size_bytes INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS artifacts_by_object ON artifacts(object);
";

const METADATA: &str = "
        CREATE TABLE IF NOT EXISTS metadata (
            row_id      INTEGER PRIMARY KEY AUTOINCREMENT,
            id          TEXT NOT NULL UNIQUE,
            session_id  TEXT NOT NULL,
            kind        TEXT NOT NULL,
            recorded_at INTEGER NOT NULL,
            payload     TEXT NOT NULL,
            search_text TEXT NOT NULL DEFAULT '',
            app         TEXT,
            url         TEXT,
            document    TEXT
        );

        CREATE INDEX IF NOT EXISTS metadata_by_time ON metadata(recorded_at);
        CREATE INDEX IF NOT EXISTS metadata_by_session ON metadata(session_id, recorded_at);
        CREATE INDEX IF NOT EXISTS metadata_by_app ON metadata(app, recorded_at);
        CREATE INDEX IF NOT EXISTS metadata_by_url ON metadata(url, recorded_at);
        CREATE INDEX IF NOT EXISTS metadata_by_document ON metadata(document, recorded_at);

        CREATE VIRTUAL TABLE IF NOT EXISTS metadata_fts USING fts5(
            search_text,
            content='metadata',
            content_rowid='row_id',
            tokenize='unicode61'
        );

        CREATE TRIGGER IF NOT EXISTS metadata_ai AFTER INSERT ON metadata BEGIN
            INSERT INTO metadata_fts(rowid, search_text) VALUES (new.row_id, new.search_text);
        END;

        CREATE TRIGGER IF NOT EXISTS metadata_ad AFTER DELETE ON metadata BEGIN
            INSERT INTO metadata_fts(metadata_fts, rowid, search_text)
            VALUES ('delete', old.row_id, old.search_text);
        END;

        CREATE TRIGGER IF NOT EXISTS metadata_au AFTER UPDATE ON metadata BEGIN
            INSERT INTO metadata_fts(metadata_fts, rowid, search_text)
            VALUES ('delete', old.row_id, old.search_text);
            INSERT INTO metadata_fts(rowid, search_text) VALUES (new.row_id, new.search_text);
        END;
";
