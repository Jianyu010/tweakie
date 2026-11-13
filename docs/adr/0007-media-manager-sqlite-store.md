# ADR-0007: An embedded SQLite store for MediaManager history and metadata

- Status: Accepted (2026-11-13 by the repository owner, recorded in #207)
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
3. **Embedded SQLite via `rusqlite`, linked against the SQLite the platform ships.**
   SQL, FTS5, WAL, `PRAGMA user_version`, `secure_delete`, and a mature recovery path, with
   no C compilation in this repository.
4. **Embedded SQLite via `rusqlite` with the bundled C amalgamation.** The same engine at a
   pinned version, but it requires a C compiler for every target. The self-hosted CI runner
   cross-compiles both Windows (MSVC) and macOS (arm64) from Linux and has neither `clang-cl`
   nor an Apple SDK, so this option cannot pass the required checks without rebuilding the
   CI infrastructure.

The project already documents SQLite WAL as the target in `docs/protocols/data-ownership.md`
and `docs/protocols/packages-and-processes.md`, and RFC #207 requires FTS5 explicitly, so
option 3 is the only one that satisfies the requested query surface and the existing CI.

## Decision

Adopt **`rusqlite` (0.36, no `bundled` feature) linked against the platform SQLite** for
`media-manager`'s persistence:

1. **Two database files, one private engine.** History lives in `history.sqlite3`
   (`ConversationStore`); observation metadata lives in `media.sqlite3` (`MediaManager`).
   Both use a private `database` module for connection setup, migration, integrity checks,
   and the FTS query sanitiser, but each has its own small, independently versioned schema.
   Separate files keep the two state domains decoupled and bound the blast radius of a
   corrupt file.
2. **WAL and durability.** Every connection enables `journal_mode=WAL`,
   `synchronous=NORMAL`, `secure_delete=ON`, `foreign_keys=ON`, and a `busy_timeout`.
3. **Versioned migration.** Each `Schema` declares its own version under
   `PRAGMA user_version`, so the two domains upgrade independently; a fresh file gets its
   schema in one transaction. The version is read before any pragma that would write the
   file header. A database newer than the crate understands opens read-only and reports an
   `Issue` instead of being rewritten, and an unversioned or intermediate version this
   crate cannot migrate is refused untouched rather than guessed. Adding a migration step
   is deliberate work, not automatic.
4. **Corruption degrades, never crashes.** On open, the file is checked with
   `PRAGMA quick_check`. Only confirmed physical damage (`SQLITE_CORRUPT`/`SQLITE_NOTADB`
   or a failed check) renames the file to a timestamped `.corrupt-*` backup and creates a
   new empty database, with an `Issue` recording the recovery (Invariant 8). The `-wal`,
   `-shm` and `-journal` sidecars move with it; a sidecar that cannot be moved, or a
   failure while creating the replacement, aborts the rebuild and renames the original and
   its sidecars back, because a replay of stale pages into the new file—or leaving the
   original only in a backup—would be worse than an unavailable store. A transient failure (busy lock,
   permissions, full disk) or an unsupported schema leaves the file byte-for-byte
   untouched and marks the store unavailable for this run, so no healthy database is ever
   discarded.
5. **Legacy migration.** `ConversationStore::open` reads a sibling `history.json`,
   imports it in one transaction, verifies that the newest conversations are readable by
   id, and deletes the legacy file only after that check. `MediaManager` imports
   `metadata.jsonl` on first use and then removes it; unparseable lines are reported and
   discarded, and a failed deletion renames the file to a non-importable name. An
   incomplete import keeps the legacy file and returns an `Issue`. Any successful history
   erasure also removes a retained `history.json`, and every successful metadata erasure
   removes legacy metadata text; erase-all does so even when the store could not erase. If
   an erase-time deletion fails, the importable file is renamed out of the importer's path.
   The non-importable `.rejected` renames count as erased text, are tracked across restarts
   and are retried on later erasures. The old format is never the write path again.
6. **Privacy erasure.** Alongside the existing `CapturePolicy` entry gate, the API exposes
   erase-by-time-range, erase-by-session, erase-by-app, and erase-all. Erasure deletes rows
   and their FTS entries in a transaction, then checkpoints and `VACUUM`s so deleted text
   is not left in free pages. Stored times are milliseconds since the epoch; time filters
   and time-range erasure apply to turns, so a conversation matches when one of its turns
   is inside the window. The in-memory metadata index is pruned only after the store
   confirms the erasure and on the same millisecond grid, and a partial history erase
   recomputes the surviving conversations' `created_at`/`updated_at` from their remaining
   turns, so the two views and the ordering cannot diverge. If a concurrent reader blocks
   the WAL truncation, the checkpoint's busy result is reported as an `Issue` rather than
   claiming the erased text is already physically gone.
7. **Pixels stay ephemeral.** FTS5 indexes text fields only. `put_ephemeral` continues to
   hold bytes strictly in RAM and is tested to create no database or file.
8. **The platform library, probed at open.** Windows links `winsqlite3.dll` (Windows 10
   2004 and later) and macOS/Linux link their system `libsqlite3`. `media-manager/build.rs`
   turns `sqlite3.def` into a `sqlite3.lib` import library for Windows, and points the
   linker at a versioned runtime library on a Linux host without the `-dev` package. Since
   the engine version follows the OS, `Database::open` probes FTS5 on an in-memory
   connection: a library without FTS5 is reported as an `Issue` and the store stays
   unavailable, never mistaken for corruption. `rusqlite` is held at 0.36 because 0.41
   calls `sqlite3_set_clientdata` (added in SQLite 3.44), which the 3.43 library on
   Windows does not export.

This ADR does not authorize persisting the live `ThemeRouter` registry, which
`docs/protocols/data-ownership.md` keeps in memory. It only indexes structured metadata
that callers already choose to record.

## Consequences

- **Easier:** time/app/URL/document/keyword queries, concurrent readers under WAL,
  schema upgrades with a known version, consistent privacy erasure, and corruption
  recovery with an audit trail. The build gains no C toolchain requirement.
- **Harder:** the SQLite version and compile options now follow the operating system
  instead of a pinned amalgamation. Windows 10 2004+ (winsqlite3 3.43.2, verified with
  FTS5 and `secure_delete`) and current macOS releases are the supported floor; the FTS5
  probe at open turns an older or stripped library into a reported degradation.
  `media-manager` carries a native dependency and must keep its schema migrations tested;
  FTS shadow tables enlarge the database, so retention remains the separate open question
  in `docs/current-status.md`.
- **Enforced at the boundary:** only `media_manager::api` is public; the `database`,
  repository, and migration modules stay private. Callers keep using
  `ConversationStore`/`MediaManager`; no upper-layer crate learns which engine is used.
- **Rollback:** the legacy import is one-way only after verification. A pre-merge copy of
  the database file plus the corrupt-backup path are the recovery routes; deleting
  `history.sqlite3` starts empty and the legacy file (when still present) is re-imported.
- **Verification:** migration, FTS, filter, millisecond erasure, corruption, newer-schema,
  unsupported-schema-untouched, legacy-resurrection, FTS5 capability, and
  zero-disk-ephemeral tests in `cargo test -p media-manager`;
  `cargo clippy -D warnings`; the layer/facade check. The Windows test binary is checked
  to import `winsqlite3.dll`. The artifact store (SHA-256, orphan GC) and the
  cross-process ephemeral transport remain separate RFC #207 child issues.
