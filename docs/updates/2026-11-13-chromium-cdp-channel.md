- 2026-11-13 — **Controlled Chromium CDP channel (#227)**: `protocols` now owns a private,
  headless Chromium session and a read-only page handle for the PDF, web, video and audio
  readers. `ControlledBrowser` launches Chrome, Edge, Brave or Vivaldi with a fresh
  `--user-data-dir` under the OS temp directory, an ephemeral loopback remote-debugging port and
  no user profile, history or cookies; dropping it kills only its own child and removes that
  directory. `CdpEndpoint` requires an explicit port and never scans for one, so a user's normal
  browser is not discoverable. `CdpPage` opens a new controlled tab and exposes typed reads:
  URL, title, selection, scroll, viewport, bounded body/viewport text and links; first
  `<video>`/`<audio>` source, currentTime, duration, state, volume/rate and text tracks; and
  Chrome's PDF viewer page/total from its extension target's shadow DOM, with a caller-bounded
  variant (discovery, connect and evaluation) for a probe that only tests whether a tab is a
  PDF. The synchronous
  loopback WebSocket transport exposes only `Runtime.evaluate` and document navigation; there is
  no input dispatch, no clipboard access and no third-party extension, and non-loopback
  WebSocket URLs are refused. A user tab is reachable only when a caller explicitly names that
  browser's already-open debug port. Every command has a hard deadline (3 s discovery/connect,
  5 s evaluate, 15 s navigation/launch, 8 s PDF viewer) and polls cancellation every 100 ms;
  failures become `Issue` notes, not panics. `cdp_manifest()` declares `MutatesShadowView`;
  Linux returns `Unsupported`; macOS compiles the same mechanism. The capability manifest's
  Chrome CDP rows remain `tested` on Windows and the other Chromium browsers remain `expected`,
  with a regression test pinning that. Hermetic tests cover frame mask/parse, fragmented
  messages, command/event routing, deadlines, cancellation, HTTP target discovery/creation and
  snapshot parsing. The optional live Chrome probe remains an ignored test; an attempt in this
  environment failed when the child browser exited at startup, so no live CDP evidence is
  claimed. Refs #205 and #227.
