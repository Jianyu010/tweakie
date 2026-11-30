- 2026-11-30 — **The panel opens at the no-reader speed and readers keep reading the captured
  window (#418)**. Two reports had one root cause: the pre-panel path synchronously sampled a
  second `ReaderContext`, and once the panel was frontmost the generic reader hit Tweakie's own
  self-exclusion.
  - **No second context sample.** `capture_context` already read the focused app, its URL and
    its selection; it now also returns the process/window binding it sampled
    (`capture_context_with_binding_traced` → `Scene::live`). `open_ask` builds the readers'
    `ReaderContext` from that packet plus `LiveHandle` (`context_from_capture`) and starts the
    job before showing the panel. `READER_CONTEXT_BUDGET` and the pre-panel
    `read_reader_context` call are gone. The capture pause gate survives as one cheap
    `capture_pause()` check (`capture_pause_issue`), with the same note and fail-closed
    behaviour; the driver's allowlist, identity and accessibility gates are the capture's own
    and are unchanged. Both capture paths carry the binding: the local sensors sample it, and
    the resident Probe ships it in `FreezeResponse.live` (`LiveTarget`), with no second UI
    Automation read on either side.
  - **Self is not denied.** `CapturePolicy::exclusion_parts` now returns a tri-state
    `Exclusion { Allowed, Denied, SelfPanel }`; `is_excluded()` still answers `!Allowed`, so the
    sensors' deny behaviour is identical. `read_source()` decides what a read may do: a
    `Denied` foreground or an unbound self foreground is refused, a different foreground app is
    refused as before (#240), and a self foreground with a valid capture binding reads the
    bound window.
  - **Window binding.** `UiTreeRequest` gains `expected_window` and `expected_started_at`;
    `AccessibleTextReader` fills them from `ReaderContext.live`. Before reading a bound window
    the Windows driver revalidates `window_alive` and the process creation stamp, and the macOS
    driver revalidates the window number and owner pid through `CGWindowList`. A closed window
    or reused pid is `Expired`, an unbound self foreground is `Skipped` (`Downgraded`), never a
    `ui_tree failed` note. A foreground app the user switched to is still refused.
    The binding names only the window the packet was read from: a platform whose focus read
    does not carry the window samples it with one extra driver call (`OsDriver::front_window`,
    macOS) right where the focus read is taken and again at the confirming read, and a
    same-app window switch between them drops the window binding (the process is kept) instead
    of pairing the packet with another window. On macOS the accessibility walk follows the
    app's AX-focused window, so a bound read also requires the captured window to still be
    that app's front window; a window the app focused itself (a popup, an OAuth window), or
    one minimized or on another Space, is `Skipped`, and only a closed one is `Expired` (the
    existence check scans the full window list, the front-window check the on-screen one).
    macOS `focused_app` itself stays cheap: the recorder's and the return-tail watcher's
    frequent focus polls do not run a `CGWindowList` enumeration.
    A capture that cannot name a window (a UWP/frame-hosted app, or a window switch between the
    two reads) still binds the process: the pid reaches the generic reader and the pid-based
    adapters, and only the window-bound read is refused while Tweakie's panel is frontmost.
  - **Reader selection.** Specific readers run in a fixed content priority (Pdf/Document →
    WebPage → Video → Audio → ScreenText, registration order within a rank). The fallback runs
    unless a specific reader produced a PDF/document body or a body of at least 200 characters,
    and the specific pass may spend only 70% of the remaining time, leaving 30% so a slow
    reader cannot starve the fallback. Exact-body dedupe was left out as optional.
  - **Tests.** Unit tests cover the capture binding (including the excluded case, a
    same-app window switch, a platform-named window and the wire round trip), the packet-based
    context construction and pause gate, `Exclusion`/`read_source` tri-state, the
    `Expired`/`Skipped` mappings, the bound `UiTreeRequest`, the Probe binding reaching `Scene`,
    reader ordering, the 200-character/document fallback rules and the 70/30 split. The macOS
    driver's window-number path is compiled and checked by CI, not locally.
