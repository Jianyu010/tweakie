- 2026-11-12 — **Ephemeral budget eviction and a proposed media transport (#221, RFC #207)**:
  `MediaManager::put_ephemeral_with` takes an explicit per-put policy — budget override,
  `Refuse`/`Evict`, display identity and `InactiveDisplay`/`Normal`/`Pinned` priority — and an
  evicting put reclaims, in order, expired items, frames of inactive displays, other unleased
  frames, then the oldest item, never a live-leased or pinned item or a display's newest
  unexpired frame unless the newcomer belongs to that display; a put that still does not fit
  is refused and evicts nothing. `put_ephemeral` keeps its signature, refusal message and
  refuse-only behavior, and neither path writes pixels to disk. Cross-process pixel access is
  designed as an additive chunked fetch over the existing loopback TCP IPC (leases, bounded
  base64 chunks, a capability flag and a per-launch bearer token), recorded in
  [ADR-0008](../adr/0008-loopback-media-fetch.md), still `Proposed`; no protocol or shared-memory
  code landed. Refs #207, closes #221.
