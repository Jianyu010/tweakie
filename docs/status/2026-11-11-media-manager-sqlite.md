- 2026-11-11 — **MediaManager history and metadata move to SQLite WAL (#219, RFC #207)**:
  `ConversationStore` now keeps conversations and turns in `history.sqlite3`, and
  `MediaManager` keeps accepted metadata in `base/media.sqlite3`; the stores are separate and
  open lazily, so ephemeral-only use still creates no file. Both use the platform SQLite
  (Windows `winsqlite3`, macOS/Linux system `libsqlite3`; no vendored C build), probed for
  FTS5 at open, with WAL and `secure_delete`; each store reads its per-domain
  `user_version` before writing anything, inspects the file with `quick_check`, backs up and
  rebuilds only confirmed physical damage (`.corrupt-<time>-<n>`, with `-wal`/`-shm`/`-journal`
  moved alongside it; a sidecar or replacement failure rolls the original back), and leaves an
  unsupported, unversioned or transiently unavailable file byte-for-byte untouched instead of
  rebuilding it. A newer `user_version` opens read-only instead of being overwritten. Times
  are stored in milliseconds. Search is
  FTS5 (`unicode61`, external-content tables with sync triggers) over history turns and flattened
  metadata payloads, with app/URL/document indexes; user text is quoted and AND-ed, never run as
  FTS syntax. Privacy erasure removes history by all/time range/conversation and metadata by
  all/time range/session/app, then checkpoints and `VACUUM`s so erased text does not linger in
  free pages; time windows apply to turns, a partial history erase recomputes the surviving
  conversations' timestamps, the in-memory metadata index is pruned only after the store
  confirms the erasure, and a WAL checkpoint still held busy by a reader is reported instead
  of being treated as a completed erasure. A sibling legacy `history.json` is imported in one transaction,
  verified by the newest ids, and deleted only after that check; a retained one is removed by
  any successful erasure, and erase-all removes legacy text even when the store cannot erase.
  `metadata.jsonl` is removed after a successful import, unparseable lines are reported and
  discarded, and a failed deletion (at import or erase time) renames it to a non-importable
  name; `.rejected` renames are erased text, tracked across restarts and removed on later
  erasures. Erased records cannot be re-imported.
  Ephemeral media and `EvidenceCache` remain memory-only (invariant 4). Design:
  [ADR-0007](../adr/0007-media-manager-sqlite-store.md), still `Proposed` pending owner
  acceptance. Refs #207, closes #219; artifact dedup/orphan GC (#220) and ephemeral
  eviction/cross-process transport (#221) remain child issues.
