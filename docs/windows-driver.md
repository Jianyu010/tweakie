# Writing the Windows driver

Tweakie is a Rust workspace that builds on macOS and Windows
(issue #11). Everything above the OS is shared. The Windows port therefore comes down to
implementing one trait, `OsDriver`, in `src/driver-windows` (issue #5).

## Workspace map

| Crate | What it is | Who changes it |
|---|---|---|
| `src/driver` | The `OsDriver` trait, its types and the behavior contract (crate docs) | Everyone; trait changes need both platforms |
| `src/contracts` | `ContextPacket` (port of v0) and the other boundary types | Shared |
| `src/protocols` | `capture_context` (the `sensors` module): turns driver calls into a `ContextPacket` | Shared |
| `src/driver-windows` | `WindowsDriver`: the full ask-flow capture (focused app, cursor, selection, browser URL, screenshot), session idle time, Credential Manager secrets, the global hotkey and the Recorder's input watch/lock pause | Windows devs |
| `src/driver-macos` | `MacDriver`: the v0 port (AX, AppleScript, ScreenCaptureKit, Keychain, hotkey) | macOS devs |
| `src/probe-cli` | CLI that captures through the current driver and prints the result | Shared |

The rest of the workspace (the Tauri app, the agent backends, the runtime and the layered
components) is platform-independent: see AGENTS.md §6.2 and `ARCHITECTURE.md` §1. None of it
needs Windows-specific code beyond the driver.

## Set up on Windows

1. Install the Visual Studio Build Tools with the **Desktop development with C++** workload
   (for the MSVC linker and Windows SDK).
2. Install Rust from <https://rustup.rs> (the default `x86_64-pc-windows-msvc` toolchain).
3. Clone, then from the repo root:

```powershell
cargo test --workspace
cargo run -p probe-cli
```

The probe prints `driver: Windows` and one `note: … is not supported on Windows yet` per
method you have not implemented. As you implement methods those notes disappear and the
captured fields show up. `cargo run -p probe-cli -- --screenshot shot.jpg` also writes the
screenshot so you can look at it.

## What to implement, in order

The v0 ask flow needs only the first group. The global hotkey (#62), the whole ask-flow capture,
the read side of the UI tree (#102) and recent activity (#124) are done; `perform` and
`request_permission` remain stubs. Each stub in `src/driver-windows/src/lib.rs` has a comment with the Windows API
to start from.

1. **Ask flow (parity with macOS v0)**
   - `focused_app`: **done** — `GetForegroundWindow` -> `GetWindowThreadProcessId` -> `OpenProcess`
     + `QueryFullProcessImageNameW`; the display name comes from the executable's version resource
     (`FileDescription`, falling back to the file stem); `GetWindowTextW` gives the window title.
     `id` is the executable path (the contract allows this; AUMID is deferred). UWP apps hosted by
     `ApplicationFrameHost.exe` resolve to the child process; when that child cannot be resolved
     the app keeps the window's process id but no name or id, so default-deny access fails closed
     and the selection cannot be bound to an identified app (#177). `display` is the
     foreground window's
     monitor (`MonitorFromWindow`), not the cursor's. `document_path` stays `None`.
   - `cursor`: **done** — `GetCursorPos` -> `MonitorFromPoint` -> `GetMonitorInfoW`; the process is
     per-monitor DPI aware v2, so coordinates are physical pixels; `DisplayId` is the `HMONITOR`.
   - `screenshot`: **done** — Windows.Graphics.Capture of that monitor, Tweakie's windows and
     unallowed apps' visible pixels masked, long edge at most 1568 px, JPEG.
     `ScreenshotRequest::cursor_crop` is taken from the same full-resolution frame after the
     exclusion, clamped to the display and never scaled (#141). See the Windows Graphics Capture
     section below.
   - `displays`: **done** — `EnumDisplayMonitors` returns every attached `HMONITOR`; the Recorder
     captures the display under the cursor at 2 fps and the others at one frame every 2 s (#103).
   - `idle_time`: **done** (#301) — `GetLastInputInfo` for the last keyboard/mouse input in this
     session. Its `dwTime` is the 32-bit `GetTickCount` tick, so it is subtracted with wrapping
     from the low 32 bits of `GetTickCount64`; the result stays correct past the 49.7-day tick
     wrap. No permission is needed and no input is injected. A failed call is an `Os` error
     rather than a made-up idle time.
   - `selected_text`: **done** — UI Automation `GetFocusedElement` -> `TextPattern`/`TextPattern2`
     -> `GetSelection` -> a bounded `GetText`, capped at 16 KiB. The caller names the app that was
     checked and the driver drops the element unless it belongs to that app, so a focus change
     during the read cannot return another app's selection (#164). Password fields, no pattern or
     no selection are `Ok(None)`; the driver never sends Ctrl+C or touches the clipboard.
   - `browser_url`: **done** — UI Automation address bar of Chromium browsers
     (Chrome/Chromium/Edge/Brave/Vivaldi/Arc) and Firefox. Non-browsers return `Ok(None)` before
     UI Automation starts. See the UI Automation section below.
   - `register_hotkey` / `unregister_hotkey`: **done** (#62) with `RegisterHotKey` on a
     message-only-window thread; default Ctrl+Alt+T.
   - `secret_get` / `secret_set` / `secret_delete`: **done** — Credential Manager, target
     `app.tweakie/<account>`. The round-trip test writes one temporary credential:
     `cargo test -p driver-windows -- --ignored`.
2. **Tool API and actions** (not needed by the v0 ask flow)
   - `ui_tree`: **done** (#102) — the foreground window's UI Automation tree, for the Tool API
     (#6) and the UI-tree tier of the context compiler (#4); refused for an unallowed app (#177).
     See the UI tree section below.
   - `running_apps`: **done** (#164, #177) — every visible top-level window's owner, including
     minimized windows, by executable path (`ApplicationFrameHost.exe` resolves to the hosted UWP
     app), with the number of its windows, for the Settings switches. Tweakie and tool windows are
     left out.
   - `perform`: later — `SendInput` for the action ladder (#17).
   - `permissions` / `request_permission`: only if a real block exists.
3. **Recent activity (ADR-0003)** — both **done** (#124):
   - `capture_pause`: **done** — `WTSQuerySessionInformationW(WTSSessionInfoEx)` reads the current
     session's `SessionFlags`; only `WTS_SESSIONSTATE_UNLOCK` resumes. `LOCK`, `UNKNOWN` and any
     value this driver does not know return `ScreenLocked`, so an unreadable state fails closed.
     The Recorder polls it each tick, so no hidden window or session-notification subscription is
     kept. A failed query or an unreadable session record is an error, and the Recorder fails
     closed. Windows has no Secure Input equivalent, so a password field alone does not pause
     recording. The privacy gate, with its tests and the manual lock check:
     `docs/ops/2026-10-27-privacy-ship-gate.md`.
   - `watch_input`: **done** — a listen-only `SetWindowsHookExW(WH_MOUSE_LL)` hook on its own
     message-loop thread. The callback only stamps the event and queues the point; a worker
     coalesces scroll bursts (one per 500 ms, as on macOS), normalizes the point to its display,
     and names the element under a click through its own UI Automation worker (`ElementFromPoint`,
     password-field names withheld, 80-character cap), so a slow app clicked during recording
     cannot block the ask flow's worker. The hook records the window under the point
     (`WindowFromPoint`) and its owner process (`GetWindowThreadProcessId`), so every event names
     the app it belonged to when it happened — a click that closes its own window (a menu item, a
     dialog button) still names its app from that pid — with a UWP
     frame host resolved to its hosted app (#164): a hit-test that finishes after the user
     switched back cannot move an unallowed app's click into the app they returned to. The
     hit-test likewise names a click only when the element under the point still belongs to that
     app (process id, or the UWP app its window resolves to), or when it is helper-process
     content inside the clicked window (WebView2, CEF report a helper's pid but live in the
     host's window tree); when the click destroyed its own window there is no hit-test at all —
     whatever sits under the point now is not what was clicked — and the click is kept without an
     element, as it is when another window moved over the point, so neither can contribute its
     text. Keys are
     never in the hook's message set. Every mouse event is reported, including one another tool
     injects (an on-screen keyboard, automation, remote desktop); once `perform` exists it must
     suppress the events Tweakie itself injects (#17). `unwatch_input` posts `WM_QUIT`, which
     unhooks and stops the threads, and dropping the driver stops any watch that was never
     unwatched.
4. **Network** — **done** (#161):
   - `system_proxy`: **done** — `WinHttpGetIEProxyConfigForCurrentUser` reads the manual proxy of
     Internet Options and `proxy.rs` parses its list (`host:port` for every protocol or
     `http=…;https=…`, a per-scheme entry winning, port 80 when omitted, an `http://` or
     `https://` prefix in any case accepted). A PAC script or auto-detect is not followed: a
     machine configured only that way yields a `DriverError`, not an empty proxy, so a PAC-managed
     network is not mistaken for one that needs none. The app passes the result to the Claude Code
     CLI as `HTTPS_PROXY` when its environment has none.
5. **Companion geometry** (#280) — **done**:
   - `display_bounds`: **done** — the full monitor rect from `GetMonitorInfoW` divided by the
     monitor's `GetDpiForMonitor` effective scale, so callers get the global logical points
     Tauri's window positions use (mixed-DPI setups included). A failed DPI query keeps the
     96-DPI reading.
   - `visible_windows`: **done** — `EnumWindows` in front-to-back Z-order; visible, non-minimized
     windows without `WS_EX_TOOLWINDOW` only; the desktop and shell windows (`Progman`, `WorkerW`,
     the taskbars and the overflow window) are skipped; DWM-cloaked windows are skipped; UWP
     windows resolve to the hosted app like `focused_app`; bounds come from DWM's extended frame
     bounds (falling back to `GetWindowRect`), normalized to fractions of the window's monitor;
     the foreground app's front window is marked `focused`; and the `CapturePolicy` redacts
     `app`/`title` while keeping the geometry and `window_id`, so an unallowed window still
     occludes. Tweakie's own windows are never listed.

## UI Automation

`uia.rs` starts one lazily created MTA worker thread that owns the `IUIAutomation` client; every
method may be called from any thread and only sends it a request. The worker sets UI Automation's
connection and transaction timeouts and turns off `AutoSetFocus`, so a hung provider cannot stall
capture for long and reading a control never moves focus. A request that times out causes the
worker handle to be dropped; the next call starts a fresh one.

- `selected_text` asks for the focused element and its `TextPattern` (or `TextPattern2`). When the
  caller named an app, the element must belong to it: its `ProcessId`, or the process of its
  window resolved like the foreground app (so a UWP app hosted by `ApplicationFrameHost.exe`
  still matches). A focus change that moved to another app reads `Ok(None)` instead of that app's
  selection (#164). A password field, a
  provider without the pattern, or an empty selection is `Ok(None)`. A failed `IsPassword` read is
  treated as a password (fail closed), so unreadable text is never forwarded.
- `browser_url` first matches the exe against the browser whitelist, then reads `ValuePattern`s of
  the window's Edit controls. `browser.rs` ranks them: a locale-independent automation-id/class
  hint (`omnibox`, `urlbar`, `address`) **and** a URL-shaped value are required, with top-of-window
  geometry breaking ties. A localized `Name` is only a bonus, never a qualifier. This rejects page
  search boxes. Chromium builds its accessibility tree lazily, so the scan retries after 200 ms and
  400 ms; Firefox is best-effort and may return `Ok(None)`. Never fabricate a URL.
- Work is bounded: geometry is read first, the top half is scanned and a second pass covers bottom
  address bars only when the first finds nothing. UIA returns the window's Edit controls in one
  provider call; the scan reads properties for at most 256 of them and ranks at most 16 candidates.
  Address-bar values are capped at 8192 characters (not bytes), and selected text is
  capped at 16 KiB. Requests are served one at a time, so a caller's timeout covers only its own
  request, not time queued behind another. A provider that never returns can leave at most one
  replacement worker until it drains; further requests report `UI Automation is busy` instead of
  spawning threads without limit.
- The live test needs a browser window. Pass `TWEAKIE_TEST_BROWSER_PID` to test one that is not
  focused: `cargo test -p driver-windows -- --ignored browser_url_live`.

### UI tree

`ui_tree` runs on the same worker and reads the foreground window's element
(`GetForegroundWindow` -> `ElementFromHandle`). The driver resolves that window's app and checks
the default-deny policy first (#177): an unallowed app, or an owner whose executable path cannot
be read, is an error instead of a tree. The window is resolved once
and read directly, so a focus change during the walk cannot swap in another app's tree. It walks
the control view's direct children per node (`ControlViewCondition` +
`FindAll(TreeScope_Children)`), so the returned `UiNode` keeps the real hierarchy instead of a
flat list and stays bounded by `max_depth` / `max_nodes` (hard caps: 16 levels and 4000 nodes).
Offscreen children are skipped: virtualized lists and hidden menus only add noise and provider
calls. The walk also stops after 8 s, before the 10 s caller timeout,
so a slow provider yields a partial tree instead of an error and releases the worker; each node
inspects at most the remaining node budget plus 256 offscreen or unreadable children, so one very
wide node cannot cause thousands of cross-process calls.

Each node maps its UIA control type to a shared `UiRole` (the platform's own name stays in
`platform_role`), reads `Name`, `IsEnabled` and `HasKeyboardFocus`, and a `ValuePattern` only for
Edit controls. A password field never exposes its value. Bounds come from
`CurrentBoundingRectangle`, are clamped to the monitor that contains the window, and are
normalized to 0..=1 fractions like the cursor. Names are capped at 512 characters and values at
2048.

The root is whatever owns the foreground window, so call before showing Tweakie's own panel. An
empty bounding rectangle (a provider that does not report geometry) is `None`, not a position at
the monitor's corner. `probe-cli --ui-tree` prints the tree with indentation, roles, names,
bounds and values; a live test needs an interactive desktop: `cargo test -p
driver-windows -- --ignored ui_tree_live`.

The context compiler takes the tree through `protocols::api::ui_tree_evidence`: one compact
line per element (indented children, role, name, bounds, a text field's value, focus and disabled
state), wrapped as `Evidence` with `tool: "ui_tree"`, the window title as its source and the
capture time as its cost. The text is `trusted: false` because names and values come from other
apps, and the tools crate caps it at 20,000 characters (names 160, values 320) so one huge tree
stays bounded. `probe-cli --ui-tree-evidence` prints exactly that block. The handle is minted
by the caller; resolving it belongs to the evidence cache (#6).

## Windows Graphics Capture

`screenshot.rs` creates the item with `IGraphicsCaptureItemInterop::CreateForMonitor`, a
`Direct3D11CaptureFramePool::CreateFreeThreaded` (no dispatcher queue, so any thread can capture),
polls `TryGetNextFrame` for up to 2 s, copies the texture to a staging texture, converts BGRA to
RGB, scales the long edge to `max_dimension` (never upscaling) and encodes JPEG at quality 80.

- The D3D11 device is hardware first with a WARP fallback. `E_ACCESSDENIED` maps to
  `PermissionDenied(ScreenCapture)`; other failures are short `Os` notes.
- Tweakie's visible top-level windows get `WDA_EXCLUDEFROMCAPTURE` before the capture. That needs
  Windows 10 2004 or later. Since #605 the capture runs at submit, when the panel may be in front,
  so exclusion is enforced: if any own visible window cannot be excluded the capture returns an
  `Os` error and the ask sends no image (ADR-0013, proposed). There is no DXGI Desktop Duplication
  fallback.
- Default-deny app access (#177): Windows.Graphics.Capture has no per-window exclusion for another
  process, so after the capture and before the crop, `screenshot.rs` walks the top-level windows
  in Z order, matches only executable paths (`ApplicationFrameHost.exe` resolves to the hosted
  UWP app) and fills the visible part of every unallowed or unidentified window with an opaque
  neutral colour. The window list is read before and after the frame and both are masked, so a window
  that closes or opens during the capture is still covered; a window present in both snapshots at
  different positions is also masked across the union of the two rectangles, because the frame may
  have caught it in between, and that holds under every fallback, including when occluders are
  distrusted. Regions covered by a higher opaque window are not filled; layered, transparent,
  composition-surface (`WS_EX_NOREDIRECTIONBITMAP`), region-shaped, Mica/Acrylic,
  display-affinity-excluded and unreadable-style windows are not treated as occluders, and an
  occluder is inset by its DPI-scaled corner radius. A window whose owner cannot be read is
  treated as excluded. An excluded window whose own geometry is missing fills the whole frame; a
  non-excluded window with missing geometry only makes the mask distrust occluders (every excluded
  window is then filled in full), so the rest of the screen is kept. An excluded window that was
  in front of the frame but is gone from the walk after it (closed, hidden, minimized, destroyed,
  or destroyed while that walk read it) fills the whole frame, since it may have moved before it
  vanished; only the pre-frame walk skips a destroyed window, because the frame comes after it.
  Each app's image path and display name is
  resolved once per frame, shared by both snapshots, and cached by the app's own process rather
  than the window's owner: one `ApplicationFrameHost.exe` hosts several UWP apps, so a frame-host
  window's hosted app is resolved per window. This keeps the cursor crop free of excluded pixels.
- `SetIsCursorCaptureEnabled` and `SetIsBorderRequired(false)` are best effort: older builds do not
  implement the border setter.
- Live check: `cargo test -p driver-windows -- --ignored screenshot_live` prints the JPEG
  size and dimensions without saving the image.

## Rules every driver follows

The full contract is in the `driver` crate docs (`cargo doc -p driver --open`).
The rules that matter most on Windows:

- **Errors are notes, not failures.** Return `DriverError::Unsupported` for anything not done,
  `PermissionDenied` for a real OS block, `Os { .. }` for a failed call with a short message.
  "Nothing there" (no selection, not a browser) is `Ok(None)`. `capture_context` turns errors
  into the notes the user sees, so one failing method never loses the rest of the context.
- **Coordinates are fractions** (0..=1) of the captured display, origin top-left. Make the
  process per-monitor DPI aware (v2) and normalize physical pixels, or mixed-DPI setups break.
- **Never capture Tweakie's own windows.** On Windows that is
  `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` on every Tweakie window.
- **Do not change the user's state to read it.** No Ctrl+C to get the selection, no focus
  changes, no clipboard writes.
- **Any thread may call any method.** UI Automation needs COM initialized; keep a dedicated
  COM thread inside the driver rather than requiring callers to set one up.

## Dependencies

Add Windows-only crates under `[target.'cfg(windows)'.dependencies]` in
`src/driver-windows/Cargo.toml`, for example the `windows` crate with only the
features you use. The crate is `#![cfg(windows)]`, so macOS and Linux builds never see them.

## Before opening a PR

```powershell
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p probe-cli
```

Paste the probe output into the PR (redact anything private on your screen). If you change the
`OsDriver` trait, update the macOS stub and the `FakeDriver` in `protocols` (`src/sensors.rs`)
in the same PR.

### What CI proves, and what needs a Windows machine

CI runs on a Linux runner (`rust.yml`), so it never runs Windows code.

| Proved by CI | How |
|---|---|
| The Windows code type-checks and is clippy-clean | `cargo clippy --target x86_64-pc-windows-msvc` |
| Every crate, binary (`probe-cli.exe`, `tweakie.exe`) and test binary links against the MSVC CRT and Windows SDK import libraries | `cargo xwin build` and `cargo xwin test --no-run` (#65) |

| Needs a real Windows machine | How | Why CI cannot |
|---|---|---|
| Driver methods return the right thing | `cargo run -p probe-cli`, output pasted into the PR | nothing Windows runs in CI: no Wine on the runner |
| Windows unit tests pass | `cargo test --workspace` | the test binaries are linked, not run |
| The app shows its icon and manifest | a native `cargo build -p ui` (it runs the resource compiler) | the runner has no resource compiler, so `tweakie.exe` links without them |
| A dependency that compiles C or C++ builds | any native build | the runner has no `clang-cl`; such a dependency fails the link step until one is added |

So a PR that touches `src/driver-windows` still runs the tests and pastes the probe
output (see "Before opening a PR"): the link step catches a missing import library or a broken
test binary, not wrong behavior.

Contributors on macOS or Linux can type-check the Windows crate too, and link it with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin) (it needs `lld-link`; a symlink to the
toolchain's `rust-lld` works):

```bash
rustup target add x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo install cargo-xwin --version 0.23.1 --locked   # the version CI uses
mkdir -p "$HOME/.local/bin"
ln -sf "$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld" \
  "$HOME/.local/bin/lld-link"
export PATH="$HOME/.local/bin:$PATH"
cargo xwin test --no-run --workspace --target x86_64-pc-windows-msvc
```
