- 2026-11-11 — **Stream 1 reader context, registry and Probe capture seam (#225)**: `protocols`
  adds `ReaderContext`, populated only from the focused app's identity, window title, browser URL,
  document path and selection under the driver's default-deny policy and the request's privacy
  policy; it never takes a second screenshot. `ReaderRegistry` catalogs independent read-only
  readers, invokes one by tool name, runs each applicable reader once per capture, mints the
  evidence handle, and turns a failed reader into an `Issue` rather than a failed capture.
  `probe::capture_readers_from` reads the context and runs the registry after the Recorder
  snapshot, bounded by the request's deadline and remaining time budget; `probe-cli`'s daemon
  service appends reader evidence and notes to the observation. The Connector's admission,
  debounce, dedup and lease lifecycle are unchanged, and an empty registry costs no driver call.
  `ReaderToolPort` exposes the same registry in the Hunter's `ToolRegistryPort` shape. Tests cover
  discoverability, one run per admitted capture, debounce/expiry drops, cancellation, budget
  overrun, failed readers and the capability view. Windows and macOS share the same L2/L3 seam
  (macOS evidence comes from CI); Linux stays compile/test only. Refs #205, refs #225.
