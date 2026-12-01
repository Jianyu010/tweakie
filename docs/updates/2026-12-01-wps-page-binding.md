- 2026-12-01 — **The WPS PDF page label is read through the captured window (#423)**. #418 gave
  the readers a capture-time window binding but the WPS PDF page-label read built its
  `UiTreeRequest` with only `expected_pid`, so once Tweakie's panel was frontmost the read was
  `Skipped` and the current page was unavailable while the reader job ran. The provider now
  forwards `ReaderContext.live`'s window and `process_started_at` into `viewed_page`
  (`expected_window` / `expected_started_at`), the same way the generic reader does. The driver's
  bound path keeps its rules: a closed or reused window is `Expired`, and a foreground app the
  user switched to is still refused. Unit tests cover the bound request and the provider
  forwarding the context binding. The Notepad caret read is unchanged; its window-targeted walk
  is not yet scheduled.
