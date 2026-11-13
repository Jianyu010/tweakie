- 2026-11-13 — **Bounded reusable buffers for large ephemeral frames (#251, RFC #207)**: the
  `media-manager` ephemeral store keeps a pool of released frame buffers of at least 256 KiB,
  bounded at 16 buffers and 16 MiB by default, so a burst of high-resolution screenshots reuses
  allocations instead of spiking transient memory even while the byte budget holds. A released
  buffer is zeroed across its whole capacity before retention, a small frame never consumes a
  retained large one, and a reused buffer is at most twice the frame's size so checked-out
  capacity cannot hide memory outside the item budget; the buffer carries no item identity, so
  nothing survives a session boundary, and a refused put stores or retains nothing. Eviction and
  expired-TTL cleanup both return their buffers to the pool, and `put_ephemeral` /
  `put_ephemeral_with` (including the `fetch_into` re-home path) still create no file, database
  or mmap mapping (Invariant 4). Tests cover burst reuse, both caps, full-capacity zeroing, the
  small-frame guard, the oversize guard, refusal, and that a reused buffer holds exactly the new
  frame; the existing zero-disk tests stay green. Closes #251; refs #207.
