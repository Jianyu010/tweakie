- 2026-10-26 — **Recent activity works on Windows (#124)**: the Windows driver implements
  `capture_pause` (WTS session flags; the Recorder pauses and clears while the session is locked)
  and `watch_input` (a listen-only `WH_MOUSE_LL` hook, with the element under a click named by UI
  Automation off the hook thread and scroll bursts coalesced as on macOS). `can_record()` is now
  true on Windows, so the "Recent activity" Settings switch and tray item appear; Windows has no
  Secure Input equivalent, so a password field alone does not pause recording.
