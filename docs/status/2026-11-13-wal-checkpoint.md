- 2026-11-13 — **Bounded WAL growth for both SQLite stores (#252, RFC #207)**: `history.sqlite3` and
  `media.sqlite3` now run `PRAGMA wal_checkpoint(PASSIVE)` after a successful write once their
  `-wal` sidecar has grown 4 MiB since the last check (growth, not absolute size: a passive
  checkpoint leaves the file at its high-water mark), and `ConversationStore::checkpoint` /
  `MediaManager::checkpoint` let a periodic caller tick the same check; the media manager's
  method is a no-op until the database has been opened, so an ephemeral-only caller still creates
  no file (Invariant 4). A passive checkpoint copies what it can without blocking a reader and
  never replaces the post-erasure `TRUNCATE` + `VACUUM`; when a reader's snapshot keeps it
  incomplete it is reported as an `Issue` and retried on the next write or tick, with the history
  store keeping one such note rather than accumulating one per tick. Tests cover a history write
  burst and a metadata write burst staying below twice the threshold, later writes not
  checkpointing again until the log has grown another window, an uncontended burst checkpointing
  cleanly, and a reader-held snapshot reporting and then succeeding after release, for both
  stores. Closes #252; refs #207.
