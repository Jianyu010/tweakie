//! SQL for the history domain: conversations, their turns, the FTS index and erasure.

use contracts::ModelMode;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::database::{from_unix_millis, fts_query, unix_millis};
use crate::history::{Conversation, ConversationQuery, ConversationTurn, HistoryErase};

/// The largest page a query may ask for, so one search cannot load the whole history.
pub(crate) const MAX_QUERY_LIMIT: usize = 500;

/// Every conversation, newest first, plus how many rows had an unusable id and how many had
/// an answer mode this build does not recognise (read back as "never chosen").
pub(crate) fn load_all(
    conn: &Connection,
    limit: usize,
) -> rusqlite::Result<(Vec<Conversation>, usize, usize)> {
    let mut statement =
        conn.prepare("SELECT id FROM conversations ORDER BY updated_at DESC, id ASC LIMIT ?1")?;
    let ids: Vec<String> = statement
        .query_map([limit as i64], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(statement);

    let mut conversations = Vec::with_capacity(ids.len());
    let mut skipped = 0;
    let mut unknown_modes = 0;
    for id in ids {
        match load_one(conn, &id)? {
            Some((conversation, mode_unknown)) => {
                if mode_unknown {
                    unknown_modes += 1;
                }
                conversations.push(conversation);
            }
            None => skipped += 1,
        }
    }
    Ok((conversations, skipped, unknown_modes))
}

/// The conversations matching `query`, newest or most relevant first, plus skipped rows.
pub(crate) fn search(
    conn: &Connection,
    query: &ConversationQuery,
    default_limit: usize,
) -> rusqlite::Result<(Vec<Conversation>, usize, usize)> {
    let limit = match query.limit {
        0 => default_limit,
        requested => requested.min(MAX_QUERY_LIMIT),
    };
    let since = query.since.map(unix_millis);
    let until = query.until.map(unix_millis);

    let ids: Vec<String> = match query.text.as_deref().and_then(fts_query) {
        Some(fts) => {
            // bm25 is an FTS auxiliary function and cannot appear in an aggregate or GROUP BY
            // context, so rank turn rows and collapse to conversations here, keeping the first
            // (best-ranked) turn per conversation.
            let mut statement = conn.prepare(
                "SELECT t.conversation_id
                 FROM turns_fts
                 JOIN turns t ON t.turn_id = turns_fts.rowid
                 WHERE turns_fts MATCH ?1
                   AND (?2 IS NULL OR t.asked_at >= ?2)
                   AND (?3 IS NULL OR t.asked_at <= ?3)
                 ORDER BY bm25(turns_fts) ASC",
            )?;
            let ranked: Vec<String> = statement
                .query_map(params![fts, since, until], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut seen = std::collections::HashSet::new();
            ranked
                .into_iter()
                .filter(|id| seen.insert(id.clone()))
                .take(limit)
                .collect()
        }
        None => {
            // The window applies to turns, as it does in the FTS branch and as
            // `ConversationQuery` documents: a conversation matches when one of its turns is
            // inside the window, even if its newest turn is not.
            let mut statement = conn.prepare(
                "SELECT c.id FROM conversations c
                 WHERE EXISTS (
                     SELECT 1 FROM turns t
                     WHERE t.conversation_id = c.id
                       AND (?1 IS NULL OR t.asked_at >= ?1)
                       AND (?2 IS NULL OR t.asked_at <= ?2)
                 )
                 ORDER BY c.updated_at DESC, c.id ASC
                 LIMIT ?3",
            )?;
            statement
                .query_map(params![since, until, limit as i64], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        }
    };

    let mut conversations = Vec::with_capacity(ids.len());
    let mut skipped = 0;
    let mut unknown_modes = 0;
    for id in ids {
        match load_one(conn, &id)? {
            Some((conversation, mode_unknown)) => {
                if mode_unknown {
                    unknown_modes += 1;
                }
                conversations.push(conversation);
            }
            None => skipped += 1,
        }
    }
    Ok((conversations, skipped, unknown_modes))
}

/// Inserts or replaces one conversation and trims the store to `max` conversations.
pub(crate) fn save(
    conn: &Connection,
    conversation: &Conversation,
    max: usize,
) -> rusqlite::Result<()> {
    let transaction = conn.unchecked_transaction()?;
    save_one(&transaction, conversation)?;
    trim(&transaction, max)?;
    transaction.commit()
}

/// Inserts or replaces one conversation without trimming; the caller owns the transaction.
pub(crate) fn save_one(conn: &Connection, conversation: &Conversation) -> rusqlite::Result<()> {
    let id = conversation.id.to_string();
    if conversation.turns.is_empty() {
        conn.execute("DELETE FROM turns WHERE conversation_id = ?1", [&id])?;
        conn.execute("DELETE FROM conversations WHERE id = ?1", [&id])?;
        return Ok(());
    }

    let created_at = conversation
        .turns
        .first()
        .map_or(0, |turn| unix_millis(turn.asked_at));
    let updated_at = conversation
        .turns
        .last()
        .map_or(created_at, |turn| unix_millis(turn.asked_at));
    let allowed_apps = match &conversation.allowed_apps {
        Some(apps) => Some(
            serde_json::to_string(apps)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
        ),
        None => None,
    };
    let mode = conversation.mode.map(mode_text);
    // The two wire names this build reads, so the CASE below can name them without a second
    // copy of the vocabulary.
    let known = [
        mode_text(ModelMode::SingleTurn),
        mode_text(ModelMode::AgentLoop),
    ];

    conn.execute(
        // `NULL` means "never chosen". Written over a value this build reads, it clears the
        // choice — the only deliberate reset. Written over a name this build does not
        // recognise (a newer build wrote it; it loaded as `None` and was reported), it keeps
        // the stored value, so a re-save cannot erase what this build cannot read.
        "INSERT INTO conversations (id, allowed_apps, mode, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
             allowed_apps = excluded.allowed_apps,
             mode = CASE
                 WHEN excluded.mode IS NULL AND conversations.mode NOT IN (?6, ?7)
                 THEN conversations.mode
                 ELSE excluded.mode
             END,
             updated_at = excluded.updated_at",
        params![
            id,
            allowed_apps,
            mode,
            created_at,
            updated_at,
            known[0],
            known[1]
        ],
    )?;
    conn.execute("DELETE FROM turns WHERE conversation_id = ?1", [&id])?;

    let mut statement = conn.prepare(
        "INSERT INTO turns
             (conversation_id, position, question, answer, context_description, asked_at,
              tool_calls)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for (position, turn) in conversation.turns.iter().enumerate() {
        statement.execute(params![
            id,
            position as i64,
            turn.question,
            turn.answer,
            turn.context_description,
            unix_millis(turn.asked_at),
            turn.tool_calls,
        ])?;
    }
    Ok(())
}

/// Keeps only the newest `max` conversations (and their turns).
pub(crate) fn trim(conn: &Connection, max: usize) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM turns WHERE conversation_id IN (
             SELECT id FROM conversations ORDER BY updated_at DESC, id ASC LIMIT -1 OFFSET ?1
         )",
        [max as i64],
    )?;
    conn.execute(
        "DELETE FROM conversations WHERE id IN (
             SELECT id FROM conversations ORDER BY updated_at DESC, id ASC LIMIT -1 OFFSET ?1
         )",
        [max as i64],
    )?;
    Ok(())
}

/// Removes every conversation and turn.
pub(crate) fn clear(conn: &Connection) -> rusqlite::Result<(usize, usize)> {
    let transaction = conn.unchecked_transaction()?;
    let turns = transaction.execute("DELETE FROM turns", [])?;
    let conversations = transaction.execute("DELETE FROM conversations", [])?;
    transaction.commit()?;
    Ok((conversations, turns))
}

/// Deletes what `target` names; returns the removed conversation and turn counts.
pub(crate) fn erase(conn: &Connection, target: &HistoryErase) -> rusqlite::Result<(usize, usize)> {
    let transaction = conn.unchecked_transaction()?;
    let (conversations, turns) = match target {
        HistoryErase::All => {
            let turns = transaction.execute("DELETE FROM turns", [])?;
            let conversations = transaction.execute("DELETE FROM conversations", [])?;
            (conversations, turns)
        }
        HistoryErase::TimeRange { since, until } => {
            let turns = transaction.execute(
                "DELETE FROM turns WHERE asked_at >= ?1 AND asked_at <= ?2",
                params![unix_millis(*since), unix_millis(*until)],
            )?;
            let conversations = transaction.execute(
                "DELETE FROM conversations
                 WHERE id NOT IN (SELECT DISTINCT conversation_id FROM turns)",
                [],
            )?;
            // Survivors must not keep a timestamp from an erased turn: ordering, the time
            // filter and the 100-conversation cap all read `conversations.updated_at`.
            transaction.execute(
                "UPDATE conversations
                 SET created_at = (
                         SELECT MIN(asked_at) FROM turns
                         WHERE conversation_id = conversations.id
                     ),
                     updated_at = (
                         SELECT MAX(asked_at) FROM turns
                         WHERE conversation_id = conversations.id
                     )",
                [],
            )?;
            (conversations, turns)
        }
        HistoryErase::Conversation { id } => {
            let id = id.to_string();
            let turns =
                transaction.execute("DELETE FROM turns WHERE conversation_id = ?1", [&id])?;
            let conversations =
                transaction.execute("DELETE FROM conversations WHERE id = ?1", [&id])?;
            (conversations, turns)
        }
    };
    transaction.commit()?;
    Ok((conversations, turns))
}

/// Merges conversations missing from the store (matched by id) and trims to `max`.
pub(crate) fn import_conversations(
    conn: &Connection,
    conversations: &[Conversation],
    max: usize,
) -> rusqlite::Result<usize> {
    let transaction = conn.unchecked_transaction()?;
    let mut imported = 0;
    for conversation in conversations.iter().filter(|c| !c.turns.is_empty()) {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            [conversation.id.to_string()],
            |row| row.get(0),
        )?;
        if !exists {
            save_one(&transaction, conversation)?;
            imported += 1;
        }
    }
    trim(&transaction, max)?;
    transaction.commit()?;
    Ok(imported)
}

/// The newest `limit` conversation ids, for verifying a legacy import.
pub(crate) fn ids(conn: &Connection, limit: usize) -> rusqlite::Result<Vec<String>> {
    let mut statement =
        conn.prepare("SELECT id FROM conversations ORDER BY updated_at DESC, id ASC LIMIT ?1")?;
    statement
        .query_map([limit as i64], |row| row.get(0))?
        .collect()
}

/// The stored wire name of a mode. It is `ModelMode`'s serde kebab-case name (ADR-0011).
fn mode_text(mode: ModelMode) -> &'static str {
    match mode {
        ModelMode::SingleTurn => "single-turn",
        ModelMode::AgentLoop => "agent-loop",
    }
}

/// A stored mode, when this build knows it. An unrecognised string is not guessed at: the
/// conversation loads as "never chosen" and the caller reports the row. The legacy JSON import
/// uses the same table, so both storage paths reject the same names.
pub(crate) fn parse_mode(text: &str) -> Option<ModelMode> {
    match text {
        "single-turn" => Some(ModelMode::SingleTurn),
        "agent-loop" => Some(ModelMode::AgentLoop),
        _ => None,
    }
}

/// One conversation and whether its stored mode was unrecognised.
fn load_one(conn: &Connection, id: &str) -> rusqlite::Result<Option<(Conversation, bool)>> {
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT id, allowed_apps, mode FROM conversations WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, allowed_apps, mode)) = row else {
        return Ok(None);
    };
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return Ok(None);
    };
    let allowed_apps = allowed_apps
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok());
    let (mode, mode_unknown) = match mode.as_deref() {
        None => (None, false),
        Some(text) => match parse_mode(text) {
            Some(mode) => (Some(mode), false),
            None => (None, true),
        },
    };
    let Some(turns) = load_turns(conn, &id)? else {
        // One unreadable turn makes the whole conversation unreadable; the caller counts it
        // as skipped instead of failing the page.
        return Ok(None);
    };
    Ok(Some((
        Conversation {
            id: uuid,
            turns,
            allowed_apps,
            mode,
        },
        mode_unknown,
    )))
}

fn load_turns(conn: &Connection, id: &str) -> rusqlite::Result<Option<Vec<ConversationTurn>>> {
    let mut statement = conn.prepare(
        "SELECT question, answer, context_description, asked_at, tool_calls
         FROM turns WHERE conversation_id = ?1 ORDER BY position ASC",
    )?;
    let rows = statement.query_map([id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut turns = Vec::new();
    for row in rows {
        let (question, answer, context_description, asked_at, tool_calls) = row?;
        let Some(asked_at) = from_unix_millis(asked_at) else {
            return Ok(None);
        };
        turns.push(ConversationTurn {
            question,
            answer,
            context_description,
            asked_at,
            tool_calls: u32::try_from(tool_calls).unwrap_or(0),
        });
    }
    Ok(Some(turns))
}
