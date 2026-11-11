- 2026-11-11 — **MediaManager artifacts move to a content-addressed SHA-256 object store (#220, RFC #207)**:
  `put_artifact` now writes bytes to `base/media/tmp`, fsyncs, and atomically renames them to
  `base/media/objects/<2 hex>/<sha256>`; identical content is stored once and reused, while each
  logical name keeps exactly one row in the `media.sqlite3` artifact index (schema v2, migrated
  from v1 in place), so name → bytes → hash stays exact across restarts. Descriptors carry a
  `sha256:` content hash instead of the length-prefixed FNV-1a checksum. `gc` and the first
  artifact operation reconcile the store: incomplete temp files are removed, legacy
  `base/media/<name>` files are imported once with their names preserved, rows whose object is
  missing or malformed are dropped with an `Issue`, and objects no row references are removed;
  a symlinked root/object/temp path or legacy file is never followed, and an unavailable or
  read-only index skips the sweep rather than deleting files its rows cannot vouch for.
  `GcReport` reports the temp/orphan/missing/legacy counts and sweep issues. Ephemeral media
  remains memory-only and creates no file. Refs #207, closes #220.
