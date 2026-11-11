//! The artifact index in `media.sqlite3` (RFC #207, #220): one row per logical name pointing
//! at a content-addressed object. The object store is the source of bytes; this table is the
//! identity map and the garbage-collector's reference set. Every query is a plain parameterised
//! statement; callers get `Issue`s through `Database`, never a panic.

use rusqlite::Connection;

/// One persisted artifact descriptor, before it is turned into an [`contracts::ArtifactDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredArtifact {
    pub media_id: String,
    /// The logical name the caller chose; unique across the store.
    pub name: String,
    /// The object path relative to the artifact root, always `objects/<2 hex>/<hex>`.
    pub object: String,
    /// `sha256:<hex>`, the content identity.
    pub sha256: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub created_at: i64,
}

/// Inserts one row. A duplicate logical name is the caller's error to report as an `Issue`.
/// Sizes beyond `i64` cannot occur for a buffer written in this process; saturating keeps a
/// forged or corrupted value from failing an insert.
pub(crate) fn insert(conn: &Connection, artifact: &StoredArtifact) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO artifacts \
         (media_id, name, object, sha256, media_type, size_bytes, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            artifact.media_id,
            artifact.name,
            artifact.object,
            artifact.sha256,
            artifact.media_type,
            i64::try_from(artifact.size_bytes).unwrap_or(i64::MAX),
            artifact.created_at,
        ],
    )?;
    Ok(())
}

/// Every row, ordered by insertion so a reload assigns the same ids in the same order.
pub(crate) fn all(conn: &Connection) -> rusqlite::Result<Vec<StoredArtifact>> {
    let mut statement = conn.prepare(
        "SELECT media_id, name, object, sha256, media_type, size_bytes, created_at \
         FROM artifacts ORDER BY rowid",
    )?;
    let rows = statement.query_map([], row_to_artifact)?;
    rows.collect()
}

/// Removes one row; `true` when it existed.
pub(crate) fn delete(conn: &Connection, media_id: &str) -> rusqlite::Result<bool> {
    let removed = conn.execute("DELETE FROM artifacts WHERE media_id = ?1", [media_id])?;
    Ok(removed > 0)
}

fn row_to_artifact(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredArtifact> {
    let size: i64 = row.get(5)?;
    Ok(StoredArtifact {
        media_id: row.get(0)?,
        name: row.get(1)?,
        object: row.get(2)?,
        sha256: row.get(3)?,
        media_type: row.get(4)?,
        size_bytes: u64::try_from(size).unwrap_or(0),
        created_at: row.get(6)?,
    })
}
