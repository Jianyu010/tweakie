- 2026-11-13 — **CapturePolicy at every MediaManager write entry point (#250, RFC #207)**:
  the repository owner accepted [ADR-0007](../adr/0007-media-manager-sqlite-store.md) and decided
  that `put_ephemeral`, `put_ephemeral_with` and `put_artifact` must enforce `CapturePolicy`
  themselves. All three now require the caller's policy and refuse with `PermissionDenied` before
  any budget check, sweep, database open, directory creation or object write while capture is
  paused or the frontmost app is denied; an unidentified frontmost app is denied whenever a deny
  list exists, matching the metadata gate's fail-closed rule. `MediaManager::capture_refusal` lets
  a port adapter reject before its pre-put sweep. `probe::MediaPort` carries the policy on both
  put methods, the extractor derives it from the request's deny list and the focus event in force
  when each frame was captured (the Probe itself has no pause signal, so it passes
  `paused: false`), and `ambient-rt`'s
  `fetch_into` checks it before contacting the Probe so a refused capture neither reads nor
  re-homes pixels. Tests cover paused, denied and unknown-frontmost refusals for ephemeral and
  artifact writes (nothing stored, no file or database created), the allowing path, the Probe
  extractor's derived policy, the adapter's pre-sweep refusal, and the fetch gate. The same owner
  decision accepted the chunked base64 loopback fetch as the RFC's low-overhead transport, kept
  shared memory as a future option, excluded `ThemeSessionId` queries and artifact app-scoping
  from #207, and recorded everything on the RFC. Closes #250; refs #207.
