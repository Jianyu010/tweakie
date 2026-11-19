- 2026-11-19 — **Usage ledger: hourly model-call counts that survive a restart (#299, S0 of #297)**:
  `AgentOutput::Usage` is no longer dropped at `src/ambient-rt/src/session.rs`; `Session` charges it
  into a new `ambient_rt::api::Ledger`. The ledger keeps at most 200 per-call records in memory and
  persists one aggregate row per `(hour, mode)` — calls, input/output/cached tokens, images, spoke,
  silent, errors and over-budget — in a third SQLite domain, `usage.sqlite3`, owned by a new
  `media_manager::api::UsageStore` (`Schema::Usage`, version 1) with its own `usage_hours` table.
  Per-call details never reach disk, so a restart keeps the hourly totals while losing the detail
  ring; buckets older than 30 days are pruned. A schema test fails if a content-like column
  (question, answer, title, URL, document, body) is ever added. `clear()` deletes the rows, vacuums
  and drops the stale checkpoint note. `PanelState` now carries the last real call's tokens and the
  current hour's totals, and the panel shows both. [ADR-0009](adr/0009-usage-ledger.md) is
  `Proposed`. Refs #299, #297.
