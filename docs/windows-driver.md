# Writing the Windows driver

Tweakie is moving from the Swift-only v0 to a Rust workspace that builds on macOS and Windows
(issue #11). Everything above the OS is shared. The Windows port therefore comes down to
implementing one trait, `OsDriver`, in `crates/tweakie-driver-windows` (issue #5).

## Workspace map

| Crate | What it is | Who changes it |
|---|---|---|
| `crates/tweakie-driver` | The `OsDriver` trait, its types and the behavior contract (crate docs) | Everyone; trait changes need both platforms |
| `crates/tweakie-contracts` | `ContextPacket` (port of v0) and the other boundary types | Shared |
| `crates/tweakie-tools` | `capture_context` (the `sensors` module): turns driver calls into a `ContextPacket` | Shared |
| `crates/tweakie-driver-windows` | `WindowsDriver`: the full ask-flow capture (focused app, cursor, selection, browser URL, screenshot), Credential Manager secrets and the global hotkey | Windows devs |
| `crates/tweakie-driver-macos` | `MacDriver`: the v0 port (AX, AppleScript, ScreenCaptureKit, Keychain, hotkey) | macOS devs |
| `crates/tweakie-probe` | CLI that captures through the current driver and prints the result | Shared |

The rest of the workspace (the Tauri app, the agent backends, the runtime and the layered
components) is platform-independent: see AGENTS.md §6.2 and `ARCHITECTURE.md` §7. None of it
needs Windows-specific code beyond the driver.
The Swift app under `Sources/` keeps working until the Rust app reaches parity.

## Set up on Windows

1. Install the Visual Studio Build Tools with the **Desktop development with C++** workload
   (for the MSVC linker and Windows SDK).
2. Install Rust from <https://rustup.rs> (the default `x86_64-pc-windows-msvc` toolchain).
3. Clone, then from the repo root:

```powershell
cargo test --workspace
cargo run -p tweakie-probe
```

The probe prints `driver: Windows` and one `note: … is not supported on Windows yet` per
method you have not implemented. As you implement methods those notes disappear and the
captured fields show up. `cargo run -p tweakie-probe -- --screenshot shot.jpg` also writes the
screenshot so you can look at it.

## What to implement, in order

The v0 ask flow needs only the first group. The global hotkey (#62) and the whole ask-flow
capture are done; `ui_tree`, `perform` and `request_permission` remain stubs. Each stub in
`crates/tweakie-driver-windows/src/lib.rs` has a comment with the Windows API to start from.

1. **Ask flow (parity with macOS v0)**
   - `focused_app`: **done** — `GetForegroundWindow` -> `GetWindowThreadProcessId` -> `OpenProcess`
     + `QueryFullProcessImageNameW`; the display name comes from the executable's version resource
     (`FileDescription`, falling back to the file stem); `GetWindowTextW` gives the window title.
     `id` is the executable path (the contract allows this; AUMID is deferred). UWP apps hosted by
     `ApplicationFrameHost.exe` resolve to the child process. `document_path` stays `None`.
   - `cursor`: **done** — `GetCursorPos` -> `MonitorFromPoint` -> `GetMonitorInfoW`; the process is
     per-monitor DPI aware v2, so coordinates are physical pixels; `DisplayId` is the `HMONITOR`.
   - `screenshot`: **done** — Windows.Graphics.Capture of that monitor, Tweakie's windows excluded,
     long edge at most 1568 px, JPEG. See the Windows Graphics Capture section below.
   - `selected_text`: **done** — UI Automation `GetFocusedElement` -> `TextPattern`/`TextPattern2`
     -> `GetSelection` -> a bounded `GetText`, capped at 16 KiB. Password fields, no pattern or no
     selection are `Ok(None)`; the driver never sends Ctrl+C or touches the clipboard.
   - `browser_url`: **done** — UI Automation address bar of Chromium browsers
     (Chrome/Chromium/Edge/Brave/Vivaldi/Arc) and Firefox. Non-browsers return `Ok(None)` before
     UI Automation starts. See the UI Automation section below.
   - `register_hotkey` / `unregister_hotkey`: **done** (#62) with `RegisterHotKey` on a
     message-only-window thread; default Ctrl+Alt+T.
   - `secret_get` / `secret_set` / `secret_delete`: **done** — Credential Manager, target
     `app.tweakie/<account>`. The round-trip test writes one temporary credential:
     `cargo test -p tweakie-driver-windows -- --ignored`.
2. **Later**: `ui_tree` (UIA tree for the Tool API, #6), `perform` (`SendInput`, the action
   ladder, #17), `permissions` / `request_permission` (only if a real block exists).

## UI Automation

`uia.rs` starts one lazily created MTA worker thread that owns the `IUIAutomation` client; every
method may be called from any thread and only sends it a request. The worker sets UI Automation's
connection and transaction timeouts and turns off `AutoSetFocus`, so a hung provider cannot stall
capture for long and reading a control never moves focus. A request that times out causes the
worker handle to be dropped; the next call starts a fresh one.

- `selected_text` asks for the focused element and its `TextPattern` (or `TextPattern2`). A
  password field, a provider without the pattern, or an empty selection is `Ok(None)`.
- `browser_url` first matches the exe against the browser whitelist, then reads `ValuePattern`s of
  the window's Edit controls. `browser.rs` ranks them: a locale-independent automation-id/class
  hint (`omnibox`, `urlbar`, `address`) **and** a URL-shaped value are required, with top-of-window
  geometry breaking ties. A localized `Name` is only a bonus, never a qualifier. This rejects page
  search boxes. Chromium builds its accessibility tree lazily, so the scan retries after 200 ms and
  400 ms; Firefox is best-effort and may return `Ok(None)`. Never fabricate a URL.
- Work is bounded: geometry is read first, the top half is scanned and a second bounded pass covers
  browsers with a bottom address bar, at most 256 controls and 16 qualifying candidates per pass,
  and selected text is capped at 16 KiB. A provider that never returns can leave at most one
  replacement worker until it drains; further requests report `UI Automation is busy` instead of
  spawning threads without limit.
- The live test needs a browser window. Pass `TWEAKIE_TEST_BROWSER_PID` to test one that is not
  focused: `cargo test -p tweakie-driver-windows -- --ignored browser_url_live`.

## Windows Graphics Capture

`screenshot.rs` creates the item with `IGraphicsCaptureItemInterop::CreateForMonitor`, a
`Direct3D11CaptureFramePool::CreateFreeThreaded` (no dispatcher queue, so any thread can capture),
polls `TryGetNextFrame` for up to 2 s, copies the texture to a staging texture, converts BGRA to
RGB, scales the long edge to `max_dimension` (never upscaling) and encodes JPEG at quality 80.

- The D3D11 device is hardware first with a WARP fallback. `E_ACCESSDENIED` maps to
  `PermissionDenied(ScreenCapture)`; other failures are short `Os` notes.
- Tweakie's visible top-level windows get `WDA_EXCLUDEFROMCAPTURE` before the capture. That needs
  Windows 10 2004 or later and is best effort; the ask flow also captures before showing the panel.
  There is no DXGI Desktop Duplication fallback.
- `SetIsCursorCaptureEnabled` and `SetIsBorderRequired(false)` are best effort: older builds do not
  implement the border setter.
- Live check: `cargo test -p tweakie-driver-windows -- --ignored screenshot_live` prints the JPEG
  size and dimensions without saving the image.

## Rules every driver follows

The full contract is in the `tweakie_driver` crate docs (`cargo doc -p tweakie-driver --open`).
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
`crates/tweakie-driver-windows/Cargo.toml`, for example the `windows` crate with only the
features you use. The crate is `#![cfg(windows)]`, so macOS and Linux builds never see them.

## Before opening a PR

```powershell
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p tweakie-probe
```

Paste the probe output into the PR (redact anything private on your screen). CI runs on a
Linux runner and checks the Windows target with `cargo check --target x86_64-pc-windows-msvc`,
which type-checks but does not link or run your code, so the probe run on a real Windows
machine is the only runtime evidence. If you change the `OsDriver` trait, update the macOS stub
and the `FakeDriver` in `tweakie-tools` (`src/sensors.rs`) in the same PR.

Contributors on macOS or Linux can type-check the Windows crate too:

```bash
rustup target add x86_64-pc-windows-msvc
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
```
