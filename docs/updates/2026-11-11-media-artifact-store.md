- 2026-11-11 — **MediaManager artifacts move to a content-addressed SHA-256 object store (#220, RFC #207)**:
  `put_artifact` now writes bytes to `base/media/tmp`, fsyncs, and atomically renames them to
  `base/media/objects/<2 hex>/<sha256>`; identical content is stored once and reused only after
  the existing file is re-hashed, while each logical name keeps exactly one row in the
  `media.sqlite3` artifact index (schema v2, migrated from v1 in place), so name → bytes → hash
  stays exact across restarts. Descriptors carry a `sha256:` content hash instead of the
  length-prefixed FNV-1a checksum. `gc` and the first artifact operation reconcile the store:
  rows are checked before any legacy import, so a row whose object is missing or whose content
  no longer hashes correctly is dropped without deleting the last legacy copy; legacy
  `base/media/<name>` files are then imported once with their names preserved; incomplete temp
  files and unreferenced objects are removed only after a grace period, so another writer's
  in-flight file is not mistaken for a crash leftover. A symlinked root/object/temp path or
  legacy file is never followed (including a symlinked `media/objects`, which is neither walked
  nor served), and an unavailable index skips the sweep rather than deleting files its rows
  cannot vouch for. A read-only index still loads persisted descriptors; a read failure is
  reported and retried rather than silently ignored.
  `GcReport` reports the temp/orphan/missing/legacy counts and sweep issues. Ephemeral media
  remains memory-only and creates no file. Refs #207, closes #220.
