# Core invariants and privacy guarantees

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted and enforced (ADRs 0001–0006, #131, #164, #177).**

These nine invariants are non-negotiable architectural boundaries. No pull request,
optimization or feature addition may compromise them. If a task appears to require
modifying or bypassing an invariant, stop and propose an ADR superseding the existing
decisions before writing code.

---

### 1. UI separation and headless testability
**Only `ui` (`src/ui`) has UI; all code below it runs off-screen and is unit-tested.**

- **Locations:** `src/ui/` (L5), `ARCHITECTURE.md` §1.
- **Enforcement:** Crate layer DAG (`scripts/ci_layers.py`). Crates in L0–L4 must never depend on Tauri, GTK, AppKit or Win32 UI libraries. Sensing, model invocation, action routing, evidence caching and conversation storage run completely off-screen and are validated with unit tests using mocked ports (`cargo test --workspace`).

### 2. Context ownership and thinking delegation
**Tweakie owns context and hands; agent providers own the thinking and never capture context themselves.**

- **Locations:** `src/model-call/src/api/provider.rs`, `docs/specs/2026-10-22-layered-architecture.md` §1.
- **Enforcement:** An `AgentProvider` receives an assembled `AskRequest` (carrying a `ContextBundle` or `ContextPacket`) and streams `AgentOutput`. Providers have no access to `OsDriver` or sensors, and cannot capture screen pixels, focus state or user activity directly. External agents actuate user environments solely through Tweakie's governed `act` tool (`ADR-0004`).

### 3. OS secret storage
**API keys live exclusively in the OS secret store (macOS Keychain, Windows Credential Manager); base URLs and model IDs are never read from environment variables.**

- **Locations:** `src/driver-macos/src/keychain.rs`, `src/driver-windows/src/credential.rs`, `src/driver/src/api.rs` (`OsDriver::secret_{get,set,delete}`), `ARCHITECTURE.md` §1.
- **Enforcement:** Keys are stored under service accounts (`anthropic-api-key`, `openai-api-key`, `claude-code-api-key`). Non-secret configuration (endpoint base URLs, model names, image toggle) is persisted in `settings.json`. Base URLs and model IDs are never read from environment variables, preventing ambient shell variables from silently redirecting requests or hijacking credentials.

### 4. Ephemeral pixels and memory-only caches
**Screenshots and pixel frames are never saved in history; `EvidenceCache` and `Recorder` frame rings are memory-only and cleared on session switch or policy change.**

- **Locations:** `src/media-manager/src/history.rs`, `src/media-manager/src/media.rs`, `src/media-manager/src/evidence_cache.rs`, `src/media-manager/src/database/`, `src/recorder/src/api.rs`, ADR-0003, ADR-0007.
- **Enforcement:** `ConversationStore` (`history.sqlite3`, SQLite WAL with `secure_delete`, checkpoint + `VACUUM` after erasure) stores only the user question, the provider answer, and a text description of the context (`describe_for_history()`, omitting clips, earlier frames, and tails). `MediaManager` writes metadata to `media.sqlite3` and opens that store lazily, so ephemeral-only use creates no file; ephemeral bytes stay in memory and `EvidenceCache` never touches disk. The rolling `Recorder` buffer (10 s dense, 3 min sparse) and `EvidenceCache` (`h-<session>-<n>` handles, capped at 64 items or 32 MiB) reside strictly in RAM and are purged immediately when the session ends, when the user resumes an older thread, or when app access permissions change.

### 5. On-device capture and self-exclusion
**Capture stays on device (`CapturePolicy` default-deny by stable app ID, #177) and screenshots never include Tweakie's own windows.**

- **Locations:** `src/driver/src/api.rs` (`CapturePolicy`), `src/driver-macos/src/screen.rs`, `src/driver-windows/src/screen.rs`, `docs/idea.md` principle 4.
- **Enforcement:** Context capture uses a strict default-deny allowlist keyed by stable platform IDs (macOS bundle identifiers, Windows executable paths). An empty allowlist denies every app. Unallowed apps yield zero text and blacked-out pixel regions. On macOS, `SCContentFilter` excludes Tweakie windows; on Windows, capture passes window exclusion lists or fills unallowed visible regions before crop. Raw captures leave the device only when intentionally transmitted to the chosen model provider in the user-approved prompt request.

### 6. Pre-UI capture and bounded tail settlement
**Attention up to the hotkey is captured *before* any Tweakie UI appears, with bounded return/post tails excluding Tweakie windows.**

- **Locations:** `ask` in `src/ui/src/main.rs`, `src/recorder/src/api.rs`, `src/ambient-rt/src/tails.rs`, ADR-0003.
- **Enforcement:** Pressing the global hotkey triggers `protocols::api::capture_context` or takes a snapshot of the in-memory rolling buffer *prior* to displaying the ask panel, ensuring the frontmost application reflects what the user was actually looking at. Proposed amendment (ADR-0013, effective when accepted, #605): the hotkey capture samples the sensors without pixels; the screenshot is taken at submit, only when the ask will send an image, with Tweakie's own windows excluded, and the packed look refreshes when focus returns to the open panel (guarded by `proactive.look-refresh-ms`). Question submission triggers a 0.75 s grace window and a 1.5 s return tail (settled before or during agent execution), followed by a cancellable post-tail watcher. Neither the rolling buffer nor its tails are ever written to disk.

### 7. Untrusted screen text isolation and governed acting
**Untrusted screen text is sanitized and XML-fenced; agents act only through Tweakie's `act` tool behind Guard, and no backend gets raw OS, file or command tools. URL + API-key providers are the primary path; the Claude Code provider stays read-only.**

- **Locations:** `src/model-call/src/render.rs`, `src/model-call/src/backends/claude_code.rs`, `src/guard/src/api.rs`, ADR-0004, `docs/protocols/events-and-authority.md`.
- **Enforcement:** All text extracted from the user's screen (accessibility labels, window titles, OCR, URLs) is marked `Trust::Untrusted` and rendered within strict `<context>` and `<item>` XML tags. Tag terminators, attribute injections, and pseudo-system prompts are escaped or rejected. Providers get no raw OS, file or command tools. URL + API-key providers receive Tweakie's tool definitions natively (including `act` once Guard and the Tweaker engine ladder are built; Guard alone only decides allow or deny). The `ClaudeCodeProvider` runs in headless mode with `--dangerously-skip-permissions` disabled and keeps only its own `WebSearch`/`WebFetch`; once its deferred MCP bridge is built it may also receive Tweakie's read-only tools. It is never offered `act`; command execution, local file modifications, and persistent sessions are forbidden. Acting on screen proceeds strictly via `tweaker` through `Guard` validation; a vendor's own computer-use path is reachable only as a delegated engine behind the same Guard.

### 8. Graceful degradation without panics
**A missing permission or unbuilt capability degrades gracefully via `contracts::Issue` notes and never panics or fails hard.**

- **Locations:** `src/contracts/src/issue.rs`, `src/protocols/src/sensors.rs`.
- **Enforcement:** When an OS permission (Screen Recording, Accessibility, Automation) is denied or missing, sensing functions append structured `Issue` notes to `ContextPacket.capture_issues` and return degraded context (e.g., text-only context when screen recording is absent; app-name-only context when accessibility is blocked). Unbuilt component methods return `Issue::unsupported("<crate>.<method>")` instead of panicking or generating dummy data.

### 9. Platform baseline: macOS 14+ and Windows 10/11
**Tweakie supports modern macOS and Windows operating systems through clean platform driver abstractions.**

- **Locations:** `src/ui/tauri.conf.json`, `docs/windows-driver.md`, `src/driver-macos/`, `src/driver-windows/`.
- **Enforcement:** macOS code requires Sonoma 14+ (`ScreenCaptureKit`, modern CoreGraphics event taps). Windows code targets Windows 10 (1903+) and Windows 11 (`Windows.Graphics.Capture`, UI Automation v3, low-level mouse hooks `WH_MOUSE_LL`). Linux is supported for headless builds, tests and CI verification, but the interactive UI requires native platform drivers.
