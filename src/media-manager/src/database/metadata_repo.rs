//! SQL for the media domain: structured metadata records, their flattened FTS text, the
//! app/URL/document indexes, migration from `metadata.jsonl`, and erasure.

use std::path::Path;

use contracts::{MetadataKind, MetadataRecord};
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::database::{from_unix_millis, fts_query, unix_millis};
use crate::media::{MediaErase, MetadataQuery};

/// The most text one record contributes to the FTS index; a structured payload is small by
/// construction, and the cap keeps one oversized value from doubling the database.
const MAX_SEARCH_TEXT: usize = 8 * 1024;

/// How many containers the flattener descends into, so a pathological payload cannot recurse
/// without bound.
const MAX_TEXT_DEPTH: usize = 16;

/// What one `metadata.jsonl` import did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ImportReport {
    pub imported: usize,
    pub skipped: usize,
}

/// Inserts or replaces one record and its FTS row.
pub(crate) fn insert(conn: &Connection, record: &MetadataRecord) -> rusqlite::Result<()> {
    let payload = serde_json::to_string(&record.payload)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    conn.execute(
        "INSERT INTO metadata
             (id, session_id, kind, recorded_at, payload, search_text, app, url, document)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
             session_id = excluded.session_id,
             kind = excluded.kind,
             recorded_at = excluded.recorded_at,
             payload = excluded.payload,
             search_text = excluded.search_text,
             app = excluded.app,
             url = excluded.url,
             document = excluded.document",
        params![
            record.id,
            record.session_id,
            kind_name(record.kind),
            unix_millis(record.recorded_at),
            payload,
            search_text(&record.payload),
            app_of(&record.payload),
            url_of(&record.payload),
            document_of(&record.payload),
        ],
    )?;
    Ok(())
}

/// The records matching `query`, newest first, plus how many stored rows were unreadable.
pub(crate) fn query(
    conn: &Connection,
    query: &MetadataQuery,
    default_limit: usize,
) -> rusqlite::Result<(Vec<MetadataRecord>, usize)> {
    let limit = match query.limit {
        0 => default_limit,
        requested => requested.min(MAX_QUERY_LIMIT),
    };
    let text = query.text.as_deref().and_then(fts_query);
    let mut statement = conn.prepare(
        "SELECT m.id, m.session_id, m.kind, m.recorded_at, m.payload
         FROM metadata m
         WHERE (?1 IS NULL OR m.session_id = ?1)
           AND (?2 IS NULL OR m.kind = ?2)
           AND (?3 IS NULL OR m.app = ?3)
           AND (?4 IS NULL OR m.url = ?4)
           AND (?5 IS NULL OR m.document = ?5)
           AND (?6 IS NULL OR m.recorded_at >= ?6)
           AND (?7 IS NULL OR m.recorded_at <= ?7)
           AND (?8 IS NULL OR m.row_id IN (
                   SELECT rowid FROM metadata_fts WHERE metadata_fts MATCH ?8
               ))
         ORDER BY m.recorded_at DESC, m.row_id DESC
         LIMIT ?9",
    )?;
    let rows = statement.query_map(
        params![
            query.session_id,
            query.kind.map(kind_name),
            query.app,
            query.url,
            query.document,
            query.since.map(unix_millis),
            query.until.map(unix_millis),
            text,
            limit as i64,
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        },
    )?;

    let mut records = Vec::new();
    let mut skipped = 0;
    for row in rows {
        let (id, session_id, kind, recorded_at, payload) = row?;
        let (Some(kind), Ok(payload), Some(recorded_at)) = (
            kind_from_name(&kind),
            serde_json::from_str::<Value>(&payload),
            from_unix_millis(recorded_at),
        ) else {
            skipped += 1;
            continue;
        };
        records.push(MetadataRecord {
            id,
            session_id,
            kind,
            recorded_at,
            payload,
        });
    }
    Ok((records, skipped))
}

/// The largest page a metadata query may ask for.
pub(crate) const MAX_QUERY_LIMIT: usize = 4096;

/// Deletes the records `target` names; returns how many were removed.
pub(crate) fn erase(conn: &Connection, target: &MediaErase) -> rusqlite::Result<usize> {
    let transaction = conn.unchecked_transaction()?;
    let removed = match target {
        MediaErase::All => transaction.execute("DELETE FROM metadata", [])?,
        MediaErase::TimeRange { since, until } => transaction.execute(
            "DELETE FROM metadata WHERE recorded_at >= ?1 AND recorded_at <= ?2",
            params![unix_millis(*since), unix_millis(*until)],
        )?,
        MediaErase::Session { session_id } => {
            transaction.execute("DELETE FROM metadata WHERE session_id = ?1", [session_id])?
        }
        MediaErase::App { app_id } => {
            transaction.execute("DELETE FROM metadata WHERE app = ?1", [app_id])?
        }
    };
    transaction.commit()?;
    Ok(removed)
}

/// Imports every parseable line of a legacy `metadata.jsonl`; records are upserted by id, so
/// running this twice is safe.
pub(crate) fn import_jsonl(conn: &Connection, path: &Path) -> Result<ImportReport, String> {
    let data = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let mut report = ImportReport::default();
    for line in data.lines().filter(|line| !line.trim().is_empty()) {
        match serde_json::from_str::<MetadataRecord>(line) {
            Ok(record) => {
                insert(&transaction, &record).map_err(|error| error.to_string())?;
                report.imported += 1;
            }
            Err(_) => report.skipped += 1,
        }
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(report)
}

/// The stable app id a payload names, if it uses one of the documented top-level keys.
pub(crate) fn app_of(payload: &Value) -> Option<String> {
    field_of(
        payload,
        &[
            "app",
            "appId",
            "app_id",
            "frontmostApp",
            "bundleId",
            "bundle_id",
            "processPath",
        ],
    )
}

fn url_of(payload: &Value) -> Option<String> {
    field_of(payload, &["url", "pageUrl", "page_url", "href"])
}

fn document_of(payload: &Value) -> Option<String> {
    field_of(
        payload,
        &[
            "document",
            "documentId",
            "document_id",
            "documentPath",
            "document_path",
        ],
    )
}

/// The first non-empty string or number at one of `keys`, top level only.
fn field_of(payload: &Value, keys: &[&str]) -> Option<String> {
    let object = payload.as_object()?;
    keys.iter().find_map(|key| match object.get(*key)? {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    })
}

/// A bounded, flattened rendering of every string and scalar in the payload, for FTS5.
fn search_text(payload: &Value) -> String {
    let mut out = String::new();
    collect_text(payload, &mut out, MAX_TEXT_DEPTH);
    out
}

fn collect_text(value: &Value, out: &mut String, depth: usize) {
    if depth == 0 || out.len() >= MAX_SEARCH_TEXT {
        return;
    }
    match value {
        Value::String(text) => push_token(out, text),
        Value::Number(number) => push_token(out, &number.to_string()),
        Value::Bool(flag) => push_token(out, if *flag { "true" } else { "false" }),
        Value::Array(items) => {
            for item in items {
                collect_text(item, out, depth - 1);
            }
        }
        Value::Object(fields) => {
            for field in fields.values() {
                collect_text(field, out, depth - 1);
            }
        }
        Value::Null => {}
    }
}

fn push_token(out: &mut String, token: &str) {
    if out.len() >= MAX_SEARCH_TEXT {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    let remaining = MAX_SEARCH_TEXT.saturating_sub(out.len());
    let mut end = token.len().min(remaining);
    while end > 0 && !token.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&token[..end]);
}

/// The kebab-case name a `MetadataKind` is stored and matched under.
pub(crate) fn kind_name(kind: MetadataKind) -> &'static str {
    match kind {
        MetadataKind::Observation => "observation",
        MetadataKind::SessionTransition => "session-transition",
        MetadataKind::BubbleFeedback => "bubble-feedback",
    }
}

fn kind_from_name(name: &str) -> Option<MetadataKind> {
    match name {
        "observation" => Some(MetadataKind::Observation),
        "session-transition" => Some(MetadataKind::SessionTransition),
        "bubble-feedback" => Some(MetadataKind::BubbleFeedback),
        _ => None,
    }
}
