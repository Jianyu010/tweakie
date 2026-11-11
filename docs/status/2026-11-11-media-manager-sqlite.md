- 2026-11-11 — **MediaManager history and metadata move to SQLite WAL (#219, RFC #207)**:
  `ConversationStore` now keeps conversations and turns in `history.sqlite3`, and
  `MediaManager` keeps accepted metadata in `base/media.sqlite3`; the stores are separate and
  open lazily, so ephemeral-only use still creates no file. Both use the platform SQLite
  (Windows `winsqlite3`, macOS/Linux system `libsqlite3`; no vendored C build), probed for
  FTS5 at open, with WAL and `secure_delete`; each store inspects the file with
  `quick_check` before use, back a damaged file up (`.corrupt-<time>-<n>`)
  and rebuild, and open a newer `user_version` read-only instead of overwriting it. Search is
  FTS5 (`unicode61`, external-content tables with sync triggers) over history turns and flattened
  metadata payloads, with app/URL/document indexes; user text is quoted and AND-ed, never run as
  FTS syntax. Privacy erasure removes history by all/time range/conversation and metadata by
  all/time range/session/app, then checkpoints and `VACUUM`s so erased text does not linger in
  free pages. A sibling legacy `history.json` is imported in one transaction, verified by the
  newest ids, and deleted only after that check; `metadata.jsonl` is deleted only when every
  line parsed. Malformed files are kept and reported.
  Ephemeral media and `EvidenceCache` remain memory-only (invariant 4). Design:
  [ADR-0007](../adr/0007-media-manager-sqlite-store.md), still `Proposed` pending owner
  acceptance. Refs #207, closes #219; artifact dedup/orphan GC (#220) and ephemeral
  eviction/cross-process transport (#221) remain child issues.
