- 2026-11-10 — **MediaManager lands (#193)**: `media-manager` gains the unified
  Recorder/Writer/MediaManager data boundary (RFC #198) — `api::MediaManager` stores ephemeral
  bytes strictly in memory under a TTL with a lease/GC scheme (`acquire`/`release`/`gc`, leases
  carry their own TTL so a crashed reader cannot pin memory; GC evicts expired items oldest
  first and never a leased item; an over-budget put is an `OverBudget` issue, not an eviction),
  writes user-approved artifacts under `base/media` with length-prefixed FNV-1a content hashes
  (std-only), and records `MetadataRecord`s in memory plus `base/metadata.jsonl`, where an
  explicit caller-supplied `CapturePolicy` privacy gate drops sensitive records while capture is
  paused or the frontmost app is denied. All paths return `Issue`s, never panic.
