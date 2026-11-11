# ADR-0007: An embedded SQLite store for MediaManager history and metadata

- Status: Proposed
- Date: 2026-11-11

## Context

`media-manager` (L1), the sole owner of conversation history and structured metadata,
currently persists both as whole-file rewrites:

- `ConversationStore` rewrites `history.json` on every finished turn (`src/media-manager/src/history.rs`).
- `MediaManager` appends `MetadataRecord`s to `metadata.jsonl` and keeps only the newest
  1024 in memory (`src/media-manager/src/media.rs`).

A high-frequency observation stream makes this prototype expensive and search-poor: each
turn rewrites the full history, concurrent readers and writers contend on one file, and
neither store can answer "what happened between 09:00 and 10:00 in application X" or a
keyword query. RFC #207 (Stream 3) asks for an embedded database with WAL concurrency,
versioned schema migration, full-text search, privacy erasure, and crash recovery.

The alternatives considered were:

1. **Keep JSON/JSONL and add indexes in memory.** No new dependency, but the I/O
   amplification, rewrite cost, and crash window remain; search would re-read the log.
2. **A pure-Rust embedded database (for example `redb`).** No C toolchain in the build, but
   no SQL, no FTS5, and a bespoke query language and migration mechanism.
3. **Embedded SQLite via `rusqlite` with the bundled C amalgamation.** SQL, FTS5, WAL,
   `PRAGMA user_version`, `secure_delete`, and a mature recovery path, at the cost of a
   vendored C compile and a new third-party dependency.

The project already documents SQLite WAL as the target in `docs/protocols/data-ownership.md`
and `docs/protocols/packages-and-processes.md`, and RFC #207 requires FTS5 explicitly, so
option 3 is the only one that satisfies the requested query surface without inventing it.

## Decision

Adopt **`rusqlite` with the `bundled` feature** (SQLite compiled from the vendored
amalgamation, including FTS5; verify with a schema test) for `media-manager`'s persistence.

1. **Two database files, one private engine.** History lives in `history.sqlite3`
   (`ConversationStore`); observation metadata lives in `media.sqlite3` (`MediaManager`).
   Both use a private `database` module for connection setup, migration, integrity checks,
   and the FTS query sanitiser, but each has its own small, independently versioned schema.
   Separate files keep the two state domains decoupled and bound the blast radius of a
   corrupt file.
2. **WAL and durability.** Every connection enables `journal_mode=WAL`,
   `synchronous=NORMAL`, `secure_delete=ON`, `foreign_keys=ON`, and a `busy_timeout`.
3. **Versioned migration.** Each schema declares `SCHEMA_VERSION` under
   `PRAGMA user_version`; a fresh file gets its schema in one transaction. A database newer
   than the crate understands opens read-only and reports an `Issue` instead of being
   rewritten, and an intermediate version this crate cannot migrate is refused rather than
   guessed. Adding a migration step is deliberate work, not automatic.
4. **Corruption degrades, never crashes.** On open, the file is checked with
   `PRAGMA quick_check`; when the open, configuration, or check fails, the file is renamed
   to a timestamped `.corrupt-*` backup, a new empty database is created, and an `Issue`
   records the recovery (Invariant 8).
5. **Legacy migration.** `ConversationStore::open` reads a sibling `history.json`,
   imports it in one transaction, verifies that the newest conversations are readable by
   id, and deletes the legacy file only after that check. `MediaManager` imports
   `metadata.jsonl` on first use and deletes it only when every line parsed. A failed or
   partial import keeps the legacy file and returns an `Issue`; the old format is never the
   write path again.
6. **Privacy erasure.** Alongside the existing `CapturePolicy` entry gate, the API exposes
   erase-by-time-range, erase-by-session, erase-by-app, and erase-all. Erasure deletes rows
   and their FTS entries in a transaction, then checkpoints and `VACUUM`s so deleted text
   is not left in free pages.
7. **Pixels stay ephemeral.** FTS5 indexes text fields only. `put_ephemeral` continues to
   hold bytes strictly in RAM and is tested to create no database or file.

This ADR does not authorize persisting the live `ThemeRouter` registry, which
`docs/protocols/data-ownership.md` keeps in memory. It only indexes structured metadata
that callers already choose to record.

## Consequences

- **Easier:** time/app/URL/document/keyword queries, concurrent readers under WAL,
  schema upgrades with a known version, consistent privacy erasure, and corruption
  recovery with an audit trail.
- **Harder:** the build now compiles a vendored SQLite (a C compiler on the build host);
  `media-manager` carries a native dependency and must keep its schema migrations tested;
  FTS shadow tables enlarge the database, so retention remains the separate open question
  in `docs/current-status.md`.
- **Enforced at the boundary:** only `media_manager::api` is public; the `database`,
  repository, and migration modules stay private. Callers keep using
  `ConversationStore`/`MediaManager`; no upper-layer crate learns which engine is used.
- **Rollback:** the legacy import is one-way only after verification. A pre-merge copy of
  the database file plus the corrupt-backup path are the recovery routes; deleting
  `history.sqlite3` starts empty and the legacy file (when still present) is re-imported.
- **Verification:** migration, FTS, filter, erasure, corruption, newer-schema, and
  zero-disk-ephemeral tests in `cargo test -p media-manager`; `cargo clippy -D warnings`;
  the layer/facade check. The artifact store (SHA-256, orphan GC) and the cross-process
  ephemeral transport remain separate RFC #207 child issues.
