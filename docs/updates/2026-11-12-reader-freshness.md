- 2026-11-12 — **Reader freshness and live handles (#226)**: the reader block now always carries
  `source.saved` and `source.dirty_source`, and `protocols::readers` resolves freshness from the
  content origin and the opener's flag: app-live content is `live` even when the buffer is dirty,
  file content with unsaved changes is `stale` plus one `Downgraded` note, and a raw `live` or
  `saved` claim without its evidence is reported as `unknown`. A window-title heuristic
  recognizes the common unsaved markers (`*`, `●`, `•`, `[Modified]`, `[Unsaved]`, `已修改`,
  `未保存`) and records
  `title-marker`; a clean title stays `unknown` because an absent marker proves nothing. The
  heuristic requires a saved copy or an unsaved document (a file-backed PDF/web/document report
  or an `unsaved` locator), so media titles and URL/live browser titles are never taken as dirty
  state. Live
  results emit `handle.live.*` (pid, window, creation stamp) and `LiveHandle::validate` detects
  process exit (including a process object another handle keeps alive), PID reuse and window loss
  (including a recycled window id owned by another pid) at an expand boundary, reporting
  `unverified` where the platform cannot answer. A UWP frame-host window belongs to the host
  process, so that handle carries no window and validates by pid and creation stamp. `ReaderContext` samples the handle read-only, and the driver gains
  read-only `process_identity`/`window_exists` (implemented on Windows; other platforms keep the
  unsupported default). No new `contracts` field or `IssueKind`. Windows evidence is local;
  macOS declares the validation unsupported until AX evidence exists; Linux stays compile/test
  only. Refs #205, refs #226.
