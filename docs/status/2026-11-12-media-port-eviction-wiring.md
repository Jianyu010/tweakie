- 2026-11-12 — **Ephemeral eviction policy reaches production writers (#243, RFC #207)**:
  `probe::MediaPort::put_ephemeral_with` carries a `MediaPutPolicy` (the frame's display and a
  `Normal`/`InactiveDisplay` priority) plus the extraction clock; the extraction writer marks the
  display with the newest fresh cursor crop `Normal` and other displays `InactiveDisplay` (with
  no crop every frame stays `Normal`, so a platform without cursor crops never marks the active
  display inactive), while the legacy `put_ephemeral` keeps the refuse-only default for stores
  that do not opt in. A new `MediaManager::gc_ephemeral` performs the memory-only expiry sweep
  without opening the database or touching `base/media`. The `ambient-rt` composition root injects a `MediaManager`
  through a `MediaPort` adapter (poison-tolerant lock, one lock scope per put, eviction notes,
  empty-id refusals), the Probe daemon uses it with a 256 MiB ephemeral budget in a dedicated OS
  data subdirectory instead of its private `MemoryMedia`, and the desktop app constructs its own
  manager beside the conversation history. Pixels stay in RAM. Closes #243; refs #221 and #207.
