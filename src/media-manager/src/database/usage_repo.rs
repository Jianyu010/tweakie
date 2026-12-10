//! SQL for the usage domain: one row per `(hour, mode)` with counts only (ADR-0009).

use contracts::{UsageBucket, UsageMode};
use rusqlite::{Connection, params};

/// The stored spelling of a mode. It is part of the schema, so it must not follow a UI rename.
pub(crate) fn mode_name(mode: UsageMode) -> &'static str {
    match mode {
        UsageMode::Dialogue => "dialogue",
        UsageMode::Proactive => "proactive",
    }
}

fn mode_from(name: &str) -> Option<UsageMode> {
    match name {
        "dialogue" => Some(UsageMode::Dialogue),
        "proactive" => Some(UsageMode::Proactive),
        _ => None,
    }
}

fn sql_count(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn rust_count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Every stored bucket, oldest first, plus the number of rows whose mode this build does not
/// know. An unknown mode is skipped rather than failing the whole ledger.
pub(crate) fn load_all(conn: &Connection) -> rusqlite::Result<(Vec<UsageBucket>, usize)> {
    let mut statement = conn.prepare(
        "SELECT hour, mode, calls, input_tokens, output_tokens, cached_tokens, images,
                spoke, tool, silent, errors, over_budget
         FROM usage_hours ORDER BY hour ASC, mode ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, i64>(10)?,
            row.get::<_, i64>(11)?,
        ))
    })?;
    let mut buckets = Vec::new();
    let mut skipped = 0;
    for row in rows {
        let (
            hour,
            mode,
            calls,
            input_tokens,
            output_tokens,
            cached_tokens,
            images,
            spoke,
            tool,
            silent,
            errors,
            over_budget,
        ) = row?;
        let Some(mode) = mode_from(&mode) else {
            skipped += 1;
            continue;
        };
        buckets.push(UsageBucket {
            hour: rust_count(hour),
            mode,
            calls: rust_count(calls),
            input_tokens: rust_count(input_tokens),
            output_tokens: rust_count(output_tokens),
            cached_tokens: rust_count(cached_tokens),
            images: rust_count(images),
            spoke: rust_count(spoke),
            tool: rust_count(tool),
            silent: rust_count(silent),
            errors: rust_count(errors),
            over_budget: rust_count(over_budget),
        });
    }
    Ok((buckets, skipped))
}

/// Adds one partial bucket to its `(hour, mode)` row, creating it on first use.
pub(crate) fn add(conn: &Connection, bucket: &UsageBucket) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO usage_hours
             (hour, mode, calls, input_tokens, output_tokens, cached_tokens, images,
              spoke, tool, silent, errors, over_budget)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(hour, mode) DO UPDATE SET
             calls = calls + excluded.calls,
             input_tokens = input_tokens + excluded.input_tokens,
             output_tokens = output_tokens + excluded.output_tokens,
             cached_tokens = cached_tokens + excluded.cached_tokens,
             images = images + excluded.images,
             spoke = spoke + excluded.spoke,
             tool = tool + excluded.tool,
             silent = silent + excluded.silent,
             errors = errors + excluded.errors,
             over_budget = over_budget + excluded.over_budget",
        params![
            sql_count(bucket.hour),
            mode_name(bucket.mode),
            sql_count(bucket.calls),
            sql_count(bucket.input_tokens),
            sql_count(bucket.output_tokens),
            sql_count(bucket.cached_tokens),
            sql_count(bucket.images),
            sql_count(bucket.spoke),
            sql_count(bucket.tool),
            sql_count(bucket.silent),
            sql_count(bucket.errors),
            sql_count(bucket.over_budget),
        ],
    )?;
    Ok(())
}

/// Removes every stored hour.
pub(crate) fn clear(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM usage_hours", [])
}

/// Removes buckets whose hour starts before `before_hour`.
pub(crate) fn prune(conn: &Connection, before_hour: u64) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM usage_hours WHERE hour < ?1",
        [sql_count(before_hour)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_has_a_stable_stored_name() {
        for mode in [UsageMode::Dialogue, UsageMode::Proactive] {
            assert_eq!(mode_from(mode_name(mode)), Some(mode));
        }
        assert_eq!(mode_from("future-mode"), None);
    }

    #[test]
    fn extreme_counts_saturate_instead_of_wrapping() {
        assert_eq!(sql_count(u64::MAX), i64::MAX);
        assert_eq!(rust_count(-1), 0);
        assert_eq!(rust_count(i64::MAX), i64::MAX as u64);
    }
}
