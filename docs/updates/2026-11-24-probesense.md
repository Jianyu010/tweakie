- 2026-11-24 — **Senses behind a `ProbeSense` port (#339)**: the look finally has a seam that can
  move it out of the UI process. `probe` now owns `SensePort`; `LocalSense` is today's in-process
  capture, `ProbeSense` is one authenticated `Freeze` over loopback plus `FetchMedia` for the
  fallback image. The client degrades to `LocalSense` on a transport error, the 300 ms deadline,
  an `Unsupported`/`Failed` answer, or a lost image fetch, and the step trace names where it went
  (`snapshot`, `probe_freeze`, `probe_fetch_image`, `degrade_local`). A refusal the policy asked
  for is different: a paused capture, a stale policy revision or an unreadable pause state comes
  back as a `Scene` marked refused, is never bypassed with a local look, and makes the UI skip
  the body/selection read as well — the pause stops all sensing, not only the pixels. The Probe
  daemon serves `Freeze` only when a launch token is configured, checks it before touching
  anything, applies the caller's effective allowlist to both the Recorder and the driver,
  refuses a revision older than the one it applied, honours `respect_pause` and reports an
  unreadable pause state as the same refusal kind so the client cannot fall back around it. The frozen payload stays
  metadata-only; image bytes remain ephemeral behind a `MediaRef`, and the fetch runs under one
  absolute deadline like the freeze. The UI opts in with `TWEAKIE_PROBE_SENSE_ADDR` and
  `TWEAKIE_PROBE_MEDIA_TOKEN` (the same launch bearer also turns the daemon's freeze and fetch
  on) only while Recent Activity is on: the daemon's Recorder always runs, so using it while the
  user turned that setting off would put events back into the look. On Windows the two
  `WH_MOUSE_LL` install points are one process-wide hook: clicks/scrolls go to the Recorder and
  coalesced moves to the pointer-proximity watch, a copy-on-write subscriber set is read without
  holding a lock inside the callback, and the hook is unhooked once the last watch stops.
  Live evidence: 24 `Freeze` round trips through the daemon in a release build gave p50 88.5 ms,
  p95 129.1 ms, max 134.4 ms; that host denied screen capture (`E_ACCESSDENIED`), so no sample
  carried an image and the screenshot cost is not part of those numbers. The ignored
  `freeze_p95_evidence` test re-measures on an interactive desktop. Refs #339, #308, #297.
