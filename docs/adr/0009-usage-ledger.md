# ADR-0009: A third SQLite domain for model-call usage

- Status: Proposed
- Date: 2026-11-19

## Context

Model calls already report their token counts as `AgentOutput::Usage`, but the panel discards
them (`src/ambient-rt/src/session.rs:234`) and nothing persists a budget. Context supply v2
(#297, §7.1) proposes a proactive mode that spends calls on its own, so "how much has this hour
cost?" must survive a restart; otherwise restarting the app would reset the cap.

The existing stores do not fit:

- Conversation history is FTS5-searchable text in `history.sqlite3`. Putting usage there would
  make cost rows searchable alongside what the user was reading, which contradicts the rule that
  usage records carry no content.
- `media.sqlite3` is an artifact/metadata index. Usage is neither.
- In-memory only would make an hourly budget trivially bypassable.

Alternatives considered: one row per call on disk (searchable surface, unbounded growth), a log
file outside SQLite (no transactions or versioning), and folding usage into the history store
(leaks content and couples two independent state domains).

## Decision

Add usage as a **third, independently versioned domain**:

1. `contracts` defines plain data: `UsageRecord` (one call, memory only) and `UsageBucket`
   (persisted aggregate for one `(hour, mode)`), with mode, trigger and outcome enums.
2. `media-manager` owns `usage.sqlite3` through `Schema::Usage` (version 1) and the public
   `UsageStore` facade. The only table is `usage_hours`, keyed by `(hour, mode)`, with call,
   token, cached-token, image, spoke, silent, error and over-budget counts. **No column can hold
   a question, answer, title, URL, document or body**; a schema test pins that. `clear()` deletes
   every row and vacuums.
3. `ambient-rt` owns aggregation and budget admission in a new `Ledger`: it loads the persisted
   buckets, keeps at most 200 per-call records in memory, charges from `Session` on
   `AgentOutput::Usage`, prunes buckets older than 30 days, and answers `within_hour_budget`.
4. `Session` exposes the last call and the current hour's totals in `PanelState`, so the panel
   can show what one real call cost without a new Settings page.

Details are intentionally not persisted: restarting loses the "recent calls" list but keeps the
hourly totals, which is exactly what the budget needs.

## Consequences

- An hourly token budget survives a restart. If the store cannot be read or written, the ledger
  degrades to memory for this run and reports an `Issue`; it never fails the ask.
- The disk footprint is 24 rows/day × 30 days at most (a few dozen KB), and the file has no
  searchable content.
- `cached_tokens` is present but stays zero until providers report cache reads; `images` and
  `body_chars` are filled from the assembled request, and never carry the text itself.
- A provider stream error charges one `Error` record with zero tokens: `AgentOutput` reports
  usage only on success, so spend before a failed stream is unknown while the failure is counted.
  Non-provider failures (no provider configured, a stopped hunt, a revoked policy) charge nothing.
- **Known S0 gap:** a call cancelled or superseded after the request reached the provider but
  before any usage output is not counted, because an aborted stream has no token report. S1's
  budget enforcement must close this (for example, charge a conservative estimate when the
  request is sent) instead of assuming the ledger is complete.
- Proactive mode does not exist yet; this ADR fixes the accounting surface so it can charge the
  same ledger later.
- The ADR stays `Proposed` until a maintainer accepts it. The implementation follows the owner's
  explicit S0 instruction in #299.
