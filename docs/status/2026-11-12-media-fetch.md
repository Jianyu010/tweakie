- 2026-11-12 — **Chunked media fetch over the Probe loopback IPC (#242, RFC #207)**:
  [ADR-0008](../adr/0008-loopback-media-fetch.md) is accepted and implemented. `contracts` adds
  the additive `FetchMedia`/`MediaChunk` messages (base64 byte ranges with `total_len` and an EOF
  flag) and the serde-defaulted `media_fetch`/`max_media_chunk_bytes` capability fields; the
  Probe daemon serves fetch only when launched with `TWEAKIE_PROBE_MEDIA_TOKEN` (absent or empty
  keeps it off and unadvertised), refuses a missing or wrong token, clamps each raw chunk to 4 MiB,
  leases the item on the first chunk, releases it at EOF or disconnect, and answers an unknown or
  expired id with `Expired`. `probe::MediaPort` gains defaulted read/lease/release methods that
  the `ambient-rt` adapter implements over its `MediaManager`. The consumer side in `ambient-rt`
  (`api::fetch_media`, `api::fetch_into`) reassembles and validates consecutive chunks and
  re-homes the bytes in its own in-memory manager under a memory-only sweep and the evicting put;
  a truncated, stalled or wrong-range transfer is an issue, never partial bytes, and no fetch path
  writes pixels to disk. Closes #242; refs #207 and #221.
