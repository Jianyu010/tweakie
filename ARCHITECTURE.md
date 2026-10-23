# Tweakie architecture

This file describes the code on `main` today. §1–§6 are the Swift app (`Sources/`), the macOS v0:
one agent at a time, screenshots plus basic metadata for context. §7 is the Rust workspace
(`crates/`), the cross-platform core and Tauri app that will replace it, laid out by the layered
design in `docs/specs/2026-10-22-layered-architecture.md` (the target, including what is not built
yet). `docs/idea.md` is the product idea and roadmap; ADRs in `docs/adr/` hold decisions;
AGENTS.md §6.2 is the working guide for the Rust code.

## 1. Targets

The Swift package (`Package.swift`, macOS 14+) has three targets:

- **TweakieCore** — a plain library with no UI: context capture, the agent providers and the
  conversation store. Everything here is unit-testable off-screen.
- **Tweakie** — the executable menu-bar app (`main.swift`, `AppDelegate`): the status item, the
  global hotkey, the floating ask panel and the Settings window. This is the only UI.
- **TweakieCoreTests** — Swift Testing (`@Test`, `#expect`) tests for TweakieCore.

`make check` runs the Python helper-script tests; `make swift` builds and tests the package on a
Mac (ADR-0001). `scripts/bundle.sh` assembles and signs `build/Tweakie.app`.

## 2. TweakieCore

### Context/ — what Tweakie knows about the screen

- `ContextPacket` is the one value passed to a provider. It holds the capture time, the frontmost
  app's name and bundle id, the window title, the document path (via AXDocument), the browser URL,
  the selected text, the cursor position as fractions of the screenshot, the screenshot JPEG (in
  memory only) and `captureIssues` — the reasons part of the context is missing. `describe()`
  renders the non-image fields as the model-readable text block; `chipSummary` is the short line
  shown in the panel.
- `ContextCapture.capture()` runs on the main actor, *before* any Tweakie UI appears, so the
  frontmost app is still the one the user was looking at. It reads:
  - the frontmost application from `NSWorkspace`;
  - window title, document path and selected text through the Accessibility API (skipped, with a
    capture issue, when Accessibility is off);
  - the current page URL through AppleScript for Safari and the Chromium-family browsers (needs
    Automation permission, which macOS prompts for on first use);
  - the cursor position and a screenshot through ScreenCaptureKit, sizing the long edge to 1568 px
    and excluding Tweakie's own windows. A missing Screen Recording grant adds a capture issue and
    the ask continues text-only.

### Agent/ — who does the thinking

- `AgentProvider` is the interface: `ask(question:context:history:)` returns an
  `AsyncThrowingStream<AgentOutput, Error>`. Tweakie owns context; a provider only answers with the
  `ContextPacket` it is given. `AgentOutput` is `.text` (an answer chunk) or `.status` (what the
  agent is doing, e.g. "Searching the web…"). `TweakiePrompt` holds the shared system prompt and
  the helpers that wrap the context, history and question.
- `ClaudeCodeProvider` runs the local Claude Code CLI in headless mode (`claude -p`) with
  `--input-format stream-json`; the screenshot is sent as an image block, only `WebSearch` and
  `WebFetch` are allowed, and the user's settings, hooks and session persistence are off. It uses
  the user's Claude subscription login.
- `AnthropicProvider` calls the Messages API over raw HTTP + server-sent events (there is no
  official Swift SDK). The API key comes from the Keychain, falling back to `ANTHROPIC_API_KEY` for
  local development.
- `AgentChoice` is which agent the user connected (persisted in `UserDefaults`), and
  `makeProvider()` returns a ready provider for it or nil when it is not configured.

### Support/ — Keychain and permissions

- `Keychain` is a minimal generic-password wrapper (service `app.tweakie`); the Anthropic API key
  lives there, account `anthropic-api-key`.
- `Permissions` reports and requests the Accessibility and Screen Recording grants. All are
  optional: capture degrades gracefully when one is missing.

### Conversation

- `ConversationTurn` is one finished exchange: the question, the answer, the context description
  (never the screenshot) and the time.
- `Conversation` is a same-session conversation: its turns, a title from the first question and an
  id.
- `ConversationStore` keeps past conversations newest first, capped at 100, as JSON at
  `~/Library/Application Support/Tweakie/history.json`.

## 3. The app target (Tweakie/)

- `main.swift` starts `NSApplication` with the `.accessory` policy (menu-bar only, no Dock icon).
- `AppDelegate` owns the status item and its menu, registers the global hotkey and opens the ask
  panel or Settings. On first launch it opens Settings to connect an agent.
- `HotKey` registers the global shortcut through Carbon's `RegisterEventHotKey` (no Accessibility
  permission needed). `HotKeyPreset` holds the choices; the default is ⌃⌥T.
- `AskPanel` is a non-activating floating `NSPanel`, positioned near the cursor. `AskModel` drives
  it: it holds the current `ContextPacket` and provider, sends a question with the conversation's
  earlier turns, streams the answer in, and saves the finished turn to the store. Closing or
  pressing the hotkey again dismisses it; a panel that is still answering stays up.
- `SettingsView` connects an agent (Claude Code subscription or an API key saved to the Keychain),
  checks the Claude Code login, shows the permission checklist and picks the hotkey.

## 4. The ask flow

1. The user presses the hotkey (default ⌃⌥T) or picks *Ask Tweakie* from the menu.
2. `AppDelegate.ask()` captures context first (`ContextCapture.capture()`), then presents the panel.
3. The panel shows the context chip and a text field. On submit, `AskModel.submit()` picks the
   provider from `AgentChoice.current` and calls `provider.ask(...)` with the question, the context
   and the earlier turns.
4. The provider streams `AgentOutput`; `.text` chunks append to the answer and `.status` values are
   shown as progress. A provider that is not configured shows `AgentError.notConfigured`.
5. On completion the turn is appended to the conversation and saved; the panel can start a new
   conversation, continue a past one, or clear history.

Data never leaves the device except as the provider request (the Claude Code subprocess or the
Anthropic API call). Screenshots live only for the duration of an ask and are never written to
history.

## 5. Scripts and CI

- `scripts/bundle.sh` builds the executable, writes `build/Tweakie.app` and signs it (with a
  `Tweakie Dev` certificate when present, else ad-hoc). The bundle, not `swift run`, is required
  because macOS ties privacy permissions to the app bundle and its signature.
- `scripts/ci_autolabel.py` labels a new issue from `LABELING.md` with the model gateway;
  `scripts/sync-labels.sh` syncs the manifest to GitHub. `scripts/ci_hygiene.py` checks a PR's
  linked issue and Conventional Commit title. Their tests are in `scripts/tests/`.
- `scripts/ci_layers.py` is the Rust layer and facade check (§7); it reads the crate manifests and
  `lib.rs` files, so it needs no Rust toolchain.
- `make check` (the scripts tests and the layer check) is exactly what `ci.yml` runs on the
  self-hosted `tweakie-gate` runner. `rust.yml` runs `cargo fmt`, clippy and `cargo test` on Linux
  and clippy for the Windows and macOS targets, but cannot build `tweakie-app` for Linux or macOS.
  There is no Swift toolchain there either, so `make check-mac` on a Mac (`check`, `make rust`,
  `make swift`) is the full build (ADR-0001).
- The merge gate is a second layer (ADR-0002): `scripts/ci_gate.py` posts the `merge-gate` commit
  status from `main` (`gate.yml`), and `scripts/ci_merge.py` merges every eligible green PR,
  oldest first (`gate-queue.yml`). Both run on the trusted `tweakie-merge` runners (never on
  `tweakie-gate`, which runs PR code) and fetch their scripts from `main`, so no PR code judges or merges a PR; a draft or a `pr/hold` PR never merges.
  `gate-tick.yml` dispatches the 15-minute sweep from its own `tweakie-tick` runner, because
  GitHub's schedule fires only every few hours (#92).
- The AI review is part of that gate (ADR-0005): once tier 1 passed, the gate dispatches
  `opencode-review.yml` on `main`, which runs PPMA's tool-less OpenCode reviewer on the PR's diff
  on hp-laptop's `opencode-review` runner. `merge-gate` goes green only on a clean review of the
  head with every finding answered, or on a maintainer's `ready` override.

## 6. Permissions, in one table

| Permission | Used for | Without it |
|---|---|---|
| Screen & System Audio Recording | Screenshot of the display the cursor is on | Text-only context |
| Accessibility | Window title, selected text, open document path | App name only |
| Automation (per browser, prompted on first use) | Current page URL | No URL |

## 7. The Rust workspace (crates/)

The cross-platform core (issue #11) is laid out as the layered design of #50
(`docs/specs/2026-10-22-layered-architecture.md`; built in #53). One crate per box, six layers:

```
L5 edges        tweakie-app (Tauri) · tweakie-probe · tweakie-usecase · tweakie-mcp-server (not created yet)
L4 runtime      tweakie-runtime
L3 components   tweakie-hunter · tweakie-agent-bridge · tweakie-tweaker
L2 capabilities tweakie-recorder · tweakie-tools · tweakie-inference · tweakie-engines
L1 foundation   tweakie-driver (+ -macos, -windows) · tweakie-guard · tweakie-store
L0 shared       tweakie-contracts · tweakie-common
```

Rules, each enforced by `make check` (`scripts/ci_layers.py`) or review (AGENTS.md §6.2):

- **Downward only.** A crate depends only on crates in lower layers, in every dependency table.
  Same-layer exceptions: `tweakie-contracts` → `tweakie-common`, and an implementation over its
  interface (`tweakie-driver-*` → `tweakie-driver`, `tweakie-tool-*` → `tweakie-tools`).
  `tweakie-hunter` never depends on `tweakie-engines`. A crate with no layer fails the check.
- **One facade.** Every crate in L1–L4 except the driver crates exposes only `pub mod api;`;
  other crates import `tweakie_<crate>::api::…`.
- **Ports.** The L3 components take their L2 pieces as `ports` traits; only the runtime and the
  app binary name concrete types.
- **Errors are notes.** Partial results plus `Issue`s; an unbuilt method returns
  `Issue::unsupported(..)`.

The ask flow today: the hotkey or the tray calls `ask` (`tweakie-app/src/main.rs`), which runs
`tweakie_tools::api::capture_context` *before* showing the panel and resets the runtime's
`Session` with the `ContextPacket`. `submit` builds an `AskRequest` from the session, streams it
through the selected `AgentProvider` (`tweakie-agent-bridge`), and saves the finished
conversation to `ConversationStore` (`tweakie-store`). Hunter, Tweaker, Guard, Recorder,
inference and engines are not on this path yet.

| Layer | Crate | Holds today |
|---|---|---|
| L0 | `tweakie-common` | `rfc3339_utc` (clock), `Cancel` (a shared cancel flag) |
| L0 | `tweakie-contracts` | `ContextPacket`: what the user saw, `describe()`, `describe_for_history()` (without the recent activity, ADR-0003) and `chip_summary()`, plus `recent_activity` and `earlier_frames`; the boundary types of spec §4, serde values with no logic: `Issue`, `Budget`, `AttentionClip`/`AttentionReport`, `ToolManifest`/`SideEffect`, `HuntRequest`/`HuntPlan`/`HuntOutcome`/`ContextBundle`, `Evidence`, `ActionRequest`/`ActMode`/`ActionOutcome`/`ConfirmTicket`, `TraceEvent` |
| L1 | `tweakie-driver` (+ `-macos`, `-windows`) | the `OsDriver` trait and its platform implementations; `watch_input` (listen-only clicks and scrolls) and `capture_pause` (Secure Input, lock) default to `Unsupported` and are built on macOS (a CGEventTap, `IsSecureEventInputEnabled`, the CG session) |
| L1 | `tweakie-guard` | facade only: `api::Guard::{check, record}` refuse everything with an `Unsupported` issue; `grants`, `budgets`, `confirm`, `audit` are empty |
| L1 | `tweakie-store` | `api::{Conversation, ConversationTurn, ConversationStore}` (the `history` module): past conversations, newest first, capped at 100, in `history.json`; `evidence_cache` and `settings` are empty |
| L2 | `tweakie-tools` | `api::capture_context(driver) -> ContextPacket` (the `sensors` module, the Quick lane's sensor set) and `api::ui_tree_evidence(driver, request, handle) -> Evidence` (the UI tree as the compiler's untrusted text tier, #105); `manifest`, `fetchers`, `media` and `adapters` are empty |
| L2 | `tweakie-recorder` | `api::Recorder::{new, start, stop, is_recording, snapshot}` (#100): a background loop through `OsDriver` keeps the dense tier (`frames`: changed frames of the display under the cursor, 2 fps, 10 s, newest per display kept) and the event track (`events`: focus, clicks, scrolls, 10 min), cleared while `capture_pause` says so (`pause`); memory only. `tail` still returns an `Unsupported` issue; no sparse tier, cursor crops, other displays or deny list yet |
| L2 | `tweakie-inference` | facade only: `api::Inference::infer::<T: Schema>(prompt, images)` returns an `Unsupported` issue; `clients` is empty |
| L2 | `tweakie-engines` | facade only: the `api::ActionEngine` trait and `api::Engines::invoke`, which returns `ActionOutcome::NotDone` (`Unsupported`); `manifest`, `primitive/*`, `delegated` are empty |
| L3 | `tweakie-agent-bridge` | `api`: `AgentProvider`, `AskRequest`, `AgentError`, `AgentChoice`, `ModelConfig`, `test_connection`; `backends` (Anthropic API over SSE, OpenAI-compatible chat completions, Claude Code headless), `model` (endpoints), `http`, `prompt`, `stream` (`AgentOutput`, `AnswerStream`); `tools` is empty |
| L3 | `tweakie-hunter` | facade only: `api::Hunter::{hunt, expand}` return a `HuntOutcome` with an `Unsupported` issue; `api::Ports` (`ModelPort`, `ToolRegistryPort`, `RecorderPort`); the assembler core (#107) ranks evidence by tier, dedupes exact content and fits `Budget::tokens` to `TargetModel`, crate-private until the executor lands; `attention`, `strategist` and `executor` hold the empty submodules of #50 |
| L3 | `tweakie-tweaker` | facade only: `api::Tweaker::{act, confirm}` return `ActionOutcome::NotDone` (`Unsupported`); `api::Ports` (`EngineRegistryPort`, `SensorPort`); `normalizer`, `router`, `executor`, `verifier`, `undo` hold the empty submodules of #50 |
| L4 | `tweakie-runtime` | `api::{Session, PanelState, TurnView}` (the `session` module): the ask panel's model, one conversation about the screen captured when the panel opened; `api::attach_attention` (the `attention` module, a stand-in for Hunter's Attention): a clip's timeline and the screens before the last two focus switches into the `ContextPacket`; `lanes`, `budget`, `router` and `wiring` are empty |
| L5 | `tweakie-app` | the Tauri tray app: hotkey, ask panel, Settings; wires the driver, the provider and the Recorder (off by default; a Settings switch and a tray item, with ● in the menu bar while it records) |
| L5 | `tweakie-probe` | prints what the current driver captures; `--attention <s>` runs the Recorder first and adds its recent activity |
| L5 | `tweakie-usecase` | the use-case runner (`docs/specs/2026-10-23-use-cases.md`): reads `usecases/`, runs each case on a Mac through the real driver, Recorder, capture and provider (no keystrokes, no tray UI), checks its deterministic expectations, asks the agent and has a judge score the answer, and writes `run.json`; macOS only |

- **Providers.** `AgentProvider` streams `AgentOutput::{Text, Status}` from an `AskRequest`
  (question, context, earlier turns). `AgentChoice` names the three built-in choices and builds
  the selected one:
  - `ClaudeCodeProvider` — the local `claude` CLI in headless mode (subscription login).
  - `AnthropicProvider` — the Messages API over HTTP + SSE. `ModelConfig.base_url` and
    `.model` override the endpoint and model id; requests to Anthropic's own endpoint keep the
    `output_config` effort, `fallbacks` and beta header, while custom endpoints get only the
    standard Messages API fields. `supports_images = false` omits the screenshot.
  - `OpenAiProvider` — any OpenAI-compatible `chat/completions` endpoint. The key (optional) is
    sent as a Bearer token; the screenshot is an `image_url` data URL when images are enabled.
- **Settings.** `ModelConfig` is persisted in `settings.json` next to the agent choice. It holds
  only the base URL, model id and image flag; API keys are read and written through
  `OsDriver::secret_{get,set,delete}` under the provider's account (`anthropic-api-key`,
  `openai-api-key`). The macOS driver uses the Keychain; the Windows driver uses Credential
  Manager (`app.tweakie/<account>`). `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and
  `OPENAI_API_KEY` are development fallbacks only. Base URLs and model ids are never read from
  the environment, so variables set for other tools cannot silently redirect Tweakie. Settings
  also offers a read-only “Test connection” probe of the provider's models endpoint.
- **Windows driver.** The ask flow is implemented: secret storage, the global hotkey, the focused
  app, the cursor, UI Automation selection and browser URL, and Windows.Graphics.Capture
  screenshots with Tweakie's own windows excluded. The UI Automation tree (`ui_tree`) is
  implemented for the Tool API; `perform` and `request_permission` remain `Unsupported`.
