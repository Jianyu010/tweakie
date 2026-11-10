# Tweakie architecture

This file describes the code on `main` today: the Rust workspace (`src/`), the cross-platform
core and Tauri app, laid out by the layered design in
`docs/specs/2026-10-22-layered-architecture.md` (the target, including what is not built yet).
`docs/idea.md` is the product idea and roadmap; ADRs in `docs/adr/` hold decisions; AGENTS.md
§6.2 is the working guide for the Rust code. The Swift v0 was removed (ADR-0006).

## 1. The Rust workspace (src/)

The cross-platform core (issue #11) is laid out as the layered design of #50
(`docs/specs/2026-10-22-layered-architecture.md`; built in #53). One crate per box, six layers:

```
L5 edges        ui (Tauri) · probe-cli · usecase · mcp-server (not created yet)
L4 runtime      ambient-rt
L3 components   probe · model-call · tweaker
L2 capabilities recorder · protocols · inference · engines
L1 foundation   driver (+ -macos, -windows) · guard · media-manager
L0 shared       contracts · common · rules
```

Rules, each enforced by `make check` (`scripts/ci_layers.py`) or review (AGENTS.md §6.2):

- **Downward only.** A crate depends only on crates in lower layers, in every dependency table.
  Same-layer exceptions: `contracts` → `common`, and an implementation over its
  interface (`driver-*` → `driver`, `protocols-*` → `protocols`).
  `probe` never depends on `engines`. A crate with no layer fails the check.
- **One facade.** Every crate in L1–L4 except the driver crates exposes only `pub mod api;`;
  other crates import `tweakie_<crate>::api::…`.
- **Ports.** The L3 components take their L2 pieces as `ports` traits; only the runtime and the
  app binary name concrete types.
- **Errors are notes.** Partial results plus `Issue`s; an unbuilt method returns
  `Issue::unsupported(..)`.

The ask flow today: the hotkey or the tray calls `ask` (`ui/src/main.rs`), which runs
`protocols::api::capture_context` *before* showing the panel and resets the runtime's
`Session` with the `ContextPacket`. `submit` builds an `AskRequest` from the session, streams it
through the selected `AgentProvider` (`model-call`), and saves the finished
conversation to `ConversationStore` (`media-manager`). Hunter, Tweaker, Guard, Recorder,
inference and engines are not on this path yet.

Data never leaves the device except as the provider request (the Claude Code subprocess or the
model API call). Screenshots live only for the duration of an ask and are never written to
history.

| Layer | Crate | Holds today |
|---|---|---|
| L0 | `common` | `rfc3339_utc` (clock), `Cancel` (a shared cancel flag) |
| L0 | `contracts` | `ContextPacket`: what the user saw, `describe()`, `describe_without_images()` (for text-only models), `describe_for_history()` (without the recent activity, earlier screens or tails, ADR-0003) and `chip_summary()`, plus `recent_activity`, `earlier_frames`, `return_tail` (after this ask) and `post_tail` (from the previous turn); the boundary types of spec §4, serde values with no logic: `Issue`, `Budget`, `AttentionClip`/`AttentionReport`, `AttentionTail`, `ToolManifest` (name, input schema, declared `Tier`, `SideEffect`), `HuntRequest` (the question, the clip, the target and a `seed` of evidence the Runtime already holds)/`HuntPlan`/`HuntStep` (a step names its tool, the tier its manifest declares, args, a reason, the steps it follows, a budget and a stop rule)/`HuntOutcome`/`ContextBundle` (items by declared tier plus the return tail), `Evidence` (handle, declared `Tier`, `EvidenceContent::{Text, Image}` with `Image`/`ImageRegion`, `Provenance` with `CaptureMethod` and `Confidence`, `Trust`, `Redaction`, cost, `estimate_tokens` — the schema is `docs/specs/2026-10-30-context-item-schema.md`), `ActionRequest`/`ActMode`/`ActionOutcome`/`ConfirmTicket`, `TraceEvent` |
| L1 | `driver` (+ `-macos`, `-windows`) | the `OsDriver` trait and its platform implementations; the `CapturePolicy` allowlist (stable ids only; empty and unidentified apps are denied, #177) is shared by the Recorder, ask capture and `ui_tree`, with a revision that drops stale captures: macOS captures only allowed windows through `SCContentFilter`, Windows fills unallowed visible regions before any cursor crop; `running_apps` lists running apps for the Settings picker; `system_proxy` (the manual HTTP(S) proxy, handed to the Claude Code CLI) and `watch_input` (listen-only clicks and scrolls, each naming the app its window belonged to when it happened and, for a click, an element only when it still belongs to that app, #164) and `capture_pause` (Secure Input, lock) are built on both platforms: macOS uses a CGEventTap with the window number that can handle the event, `IsSecureEventInputEnabled` and the CG session; Windows uses `WH_MOUSE_LL` with `WindowFromPoint`, a UI Automation hit-test and the WTS session flags (no Secure Input equivalent) |
| L1 | `guard` | facade only: `api::Guard::{check, record}` refuse everything with an `Unsupported` issue; `grants`, `budgets`, `confirm`, `audit` are empty |
| L1 | `media-manager` | `api::{Conversation, ConversationTurn, ConversationStore}` (the `history` module): past conversations, newest first, capped at 100, in `history.json`, each bound to the stable allowlist its turns may be replayed under; legacy or changed-policy conversations remain readable read-only but cannot resume (#177); `api::{EvidenceCache, EvidenceCachePort}` (the `evidence_cache` module, #4): the full items behind a conversation's drill-down handles, `h-<session>-<n>`, minted on insert; in memory only (invariant 4), capped with LRU at 64 items or 32 MiB, cleared on a session switch or app-access change, with a new session id so an old handle can never resolve to a later item; an insert carries the session it was captured in and is refused once the cache has moved on, so a hunt abandoned by a switch cannot write into the next session, and one assembly is stored as a batch that evicts older entries only, so an assembly larger than the cap is admitted whole and every handle it emits resolves; `insert_keeping` admits one later item (the cross-turn diff) only by evicting entries its caller no longer carries, and refuses when every entry is live, so a handle the bundle emitted is never taken back in the same turn; `settings` is empty |
| L2 | `protocols` | `api::capture_context(driver) -> ContextPacket` (the `sensors` module, the Quick lane's sensor set; an excluded frontmost app contributes no text, #164), `api::capture_context_traced(driver, trace)` (the same capture, reporting each step before it runs, for the probe's crash evidence, #149) and `api::ui_tree_evidence(driver, request, handle) -> Evidence` (the UI tree as the compiler's untrusted text tier, #105); `manifest`, `fetchers`, `media` and `adapters` are empty |
| L2 | `recorder` | `api::Recorder::{new, start, stop, is_recording, set_allowed_apps, snapshot, tail}` (#100, #120, #128, #131): a background loop through `OsDriver` keeps the dense tier (`frames`: changed frames of the display under the cursor at 2 fps and of other displays every 2 s, 10 s, newest per display kept), the sparse tier (`frames`: dense frames tied to a focus change, a click or a settled scroll move there when they leave the 10 s window, 3 min, at most 60 frames and 15 MB for both tiers, other displays thinned first, then evenly) and the event track (`events`: focus, clicks, scrolls, 10 min), cleared while `capture_pause` says so (`pause`) or when the allowlist changes; an unreadable focus holds off too; an excluded app in front keeps recording, since the driver leaves its pixels out, with a generic focus event, no click or scroll from it, and an unnamed `returned_to` in a tail; memory only. `snapshot` returns both tiers oldest first. `tail` blocks for its length (or until focus returns or cancel), then returns the events and frames from when focus left, with `returned_to`. The allowlist is edited in Settings; frames of the display under the cursor also carry a full-resolution crop around the cursor (`RecorderConfig::cursor_crop_size`, #141, Windows) |
| L2 | `inference` | `api::Inference::{new, infer::<T: Schema>(prompt, images, budget, cancel)}` (#144): one-shot structured calls to Anthropic Messages or an OpenAI-compatible chat endpoint, forcing an `answer` tool whose input schema is `T::json_schema()`; the key is passed in from the OS secret store, the call is bounded by `Budget::time` (default 60 s), and an unconfigured `Inference` returns `Unsupported`; `clients` holds the request shapes and parsing |
| L2 | `engines` | facade only: the `api::ActionEngine` trait and `api::Engines::invoke`, which returns `ActionOutcome::NotDone` (`Unsupported`); `manifest`, `primitive/*`, `delegated` are empty |
| L3 | `model-call` | `api`: `AgentProvider`, `AskRequest`, `AgentError`, `AgentChoice`, `ModelConfig`, `test_connection`; `backends` (Anthropic API over SSE, OpenAI-compatible chat completions, Claude Code headless), `model` (endpoints), `http`, `prompt` (system text, explaining that a `diff` item lists only what changed since the previous turn), `render` (a `ContextBundle` as one fenced `<context>` with an `<item>` per piece, sanitized so untrusted text cannot close its fence, add an attribute or forge a context line; each image follows a fixed label, its untrusted source staying in the sanitized `source` attribute, and a cursor position travels on its image so a text-only model never sees one; `ContextBundle::return_tail` is the last block, its own `after_asking`: fence and its last frame under the same image label), `stream` (`AgentOutput`, `AnswerStream`); `AgentProvider::supports_images` says whether a provider may be sent a bundle with images, so the hunt plans no image tier for a text-only model (required, so no provider inherits image support by omission: Claude Code sends image blocks and says so, the API choices report their Settings switch); `tools` is empty |
| L3 | `probe` | `api::Hunter::hunt` runs the Quick lane end to end (#4): `plan` (`plan`) puts one step per tier the catalog provides on the ladder, reading each tool's declared `tier`; `executor` walks the steps through `api::Ports::tools`, stopping at the first tier it is sure of, keeping a low-confidence item and trying the next rung, and recording `Downgraded`, `OverBudget` and `Cancelled` for every rung it could not use; `assembler` (#107) then ranks evidence by its declared `Tier` (#12), dedupes exact content and fits `Budget::tokens` to `TargetModel`, honouring a producer's `estimate_tokens` when it set one (text is costed in quarter-tokens: four Latin characters per token, about one token per non-ASCII character, #109); before the fit it stores every surviving item in full in the evidence cache and emits the handle the cache mints, so a truncated or dropped item stays reachable through the handle its issue carries (`Issue::handle`, #4, slice E); `api::Ports` (`ModelPort`, `ToolRegistryPort` with `catalog`/`invoke` taking a budget and a cancel and reporting a failure's spend as `ToolFailure`, `RecorderPort`, `EvidenceCachePort` re-exported from the store, and the cache session the hunt was started in); a `HuntRequest` seed is ranked and fitted with the hunted evidence; `api::Hunter::expand(handle, budget, target)` returns the cached full item re-trimmed by the same fit, or an `Expired` issue when the session no longer holds the handle, without minting a new handle; `api::assemble` is the compiler without a hunt, for the evaluation's `assembler` arm (#4, slice G); `api::v0_bundle` (`v0`) wraps a `ContextPacket` into a complete `ContextBundle` for callers with no Hunter (tests and comparison fixtures), `api::v0_seed` returns its always-on items for the runtime's hunt and `api::v0_screen` its current screen as the screenshot rung; the return tail is the bundle's field, not an item; `attention` is built (#139) and `strategist` holds the empty submodules of #50; the Probe sub-system's IPC (#194) lives behind the same facade: `connector` is the capture lifecycle — `api::Connector::admit` gates each `Observe` against its hard deadline (a passed deadline is dropped with an `Expired` note, never answered stale), the per-trigger quiet windows of `rules::DebounceRules` (bypassed for `Hotkey`/`Explicit`), and the minted `observation_id` (a redelivery is answered from the completed cache, not re-captured); `cancel` trips the `common::Cancel` tokens of in-flight requests by `CancelTarget`; `heartbeat`/`high_cost` track the session lease — high-cost capture (video) pauses at lease expiry until a new heartbeat arrives; all gates check an injected `now`, never a sleep; `attention_extractor` scans a recorder event feed (`api::extract_candidates`, `api::extractor_events` maps an `AttentionClip`'s track) and emits `contracts::ProbeTrigger` candidates — a selection stable through the debounce window, video pause/seek/repeat bursts collapsed to their quiet window, error dialogs, typing starts; `context_extractor` (`api::extract_context`) packages a `ContextBundle` plus the `Vec<MediaRef>` the frames were stored under through `api::MediaPort::put_ephemeral` (a port trait the runtime injects, #193; pixels never go inline and never to disk), honouring the request's `PrivacyPolicy` and pausing video on a dead lease; `server` (`api::ProbeDaemon` over a `ProbeService` impl) speaks `contracts::ProbeMessage` as length-prefixed serde_json frames on 127.0.0.1 TCP — GetCapabilities, Observe, Subscribe (with `resume_cursor` replay from the event log, then live filtered streams), Cancel and one-way Heartbeat — one thread per connection and per request so a panicking capture answers `Failed` and the daemon keeps serving; a redelivery while the first capture runs waits on the in-flight slot for the same result instead of re-capturing, a cancelled or failed capture is answered but never published or cached, the replay snapshot and the subscription registration are one critical section so no cursor is lost or duplicated, the event log (1024) and the dedup cache (FIFO) are bounded with old resume cursors clamped and announced, lapsed leases are swept, a subscriber's own `PrivacyPolicy` narrows what it receives, and a hang-up unregisters its subscriptions without waiting for another event |
| L3 | `tweaker` | facade only: `api::Tweaker::{act, confirm}` return `ActionOutcome::NotDone` (`Unsupported`); `api::Ports` (`EngineRegistryPort`, `SensorPort`); `normalizer`, `router`, `executor`, `verifier`, `undo` hold the empty submodules of #50 |
| L4 | `ambient-rt` | `api::{Session, PanelState, TurnView}` (the `session` module): the ask panel's model, one conversation about the screen captured when the panel opened, cleared with its replayed turns when app access changes; `reset_with_clip` keeps the clip as an `Arc` shared with the hunt (its frames are not copied on submit), `begin` starts a run, and `request(run, bundle)` builds its `AskRequest` from the hunt's bundle once the tails are attached, setting the return tail on the bundle; `api::hunt` (the `hunt` module, #4) runs the Quick lane's hunt from a `HuntInput` (the packet captured before any Tweakie UI, the clip, the question, the lane, the model's capability and the cache session the app captured when the ask began) over a read-only registry whose only tool is the current screen (the Screenshot rung), with the packet's always-on items as the hunt's seed (hunted evidence first, the seed's screens newest first, so a tight budget drops the oldest screens before the screen it gathered), one image's price kept unspent while a return tail may arrive for a model that takes images, and every full item stored in the caller's evidence cache; on a follow-up whose in-memory baseline is still valid (the same app, window and URL, at most 120 s later, an unclipped previous description), the `diff` module replaces the description-backed `sensors`/`selected_text` items with a line diff of what changed, images are always resent, and every reset rule sends the full text, with a summary and one "unchanged, omitted" note per replaced item in the trace (the app sends the packet captured when the panel opened, so a follow-up normally reports unchanged until per-turn re-capture exists); the diff is cached through `insert_keeping` so it cannot evict a handle the bundle keeps or one an issue advertises; the baseline is never written to disk; the app builds the fallback only after checking that the run still owns its hunt, and a stale session's insert is refused; `api::expand` routes an API provider's `context.expand` through the Hunter to that cache (Claude Code stays read-only and is not given the tool); `api::Lane` (`lanes`) picks the Quick or Deep budget and target, and reserves no cost or actions for reading; `api::attach_attention` (the `attention` module, a stand-in for Hunter's Attention): a clip's timeline and the screens before the last two focus switches into the `ContextPacket`; `api::{Tails, PostTail, TailSource}` (the `tails` module, #128): the 0.75 s grace, the 1.5 s return tail and the cancellable post-tail watcher; `api::system_proxy` (the `wiring` module): the driver's proxy as the providers' `ProxySettings`; the app reads it on every provider reload and before each ask, rebuilding the provider when it changed; `budget` and `router` are empty, and `wiring` holds only the proxy |
| L5 | `ui` | the Tauri tray app: hotkey, ask panel, Settings; wires the driver, the provider and the Recorder (off by default; a Settings switch, a tray item and ● in the menu bar while it records), runs `Tails` on submit beside the hunt (the grace and return tail overlap `ambient_rt::api::hunt`, the return tail goes on the bundle, then a post-tail watcher for the next turn), owns the conversation's in-memory `EvidenceCache` and clears it when a hotkey ask, a new conversation, a resume or an app-access change starts a new session, and keeps a Settings allowlist applied to the Recorder and shared driver policy at startup and on change: running apps and saved offline grants have per-app switches, entries store only stable ids plus display labels, empty denies every app, a policy change clears the Recorder and the open Session's captured context and replayed turns, the final provider send is serialized with revocation, and history resumes only under an unchanged allowlist (#177) |
| L5 | `probe-cli` | prints what the current driver captures; `--attention <s>` runs the Recorder first and adds its recent activity; `--allow <stable-id>` applies the default-deny policy to the packet, with or without the Recorder; repeated flags allow several apps and every other app is blind; `daemon` (#194) runs the Probe sub-system as its own process: binds the loopback port (`--port` or `TWEAKIE_PROBE_PORT`, else an OS-chosen one it prints), applies the default-deny capture allowlist to the driver and Recorder (`--allow` / `TWEAKIE_PROBE_ALLOW`) before anything captures, keeps the Recorder running, serves the `ProbeMessage` protocol through `probe::api::ProbeDaemon` with an in-memory `MediaPort` store that evicts expired and over-budget items, until SIGTERM |
| L5 | `usecase` | the use-case runner (`docs/specs/2026-10-23-use-cases.md`): reads `usecases/`, publishes each case's `setup.allow` stable ids before any capture (#177), runs each case through the real driver, Recorder, capture and provider (no keystrokes, no tray UI), checks its deterministic expectations, sends the Runtime's hunted bundle to the agent, has a judge score the answer, and writes `run.json`; its `eval` command runs the context-quality scenarios in raw, compiled (`fixture`/`assembler`/`real`) and empty arms with a per-tier ablation and a two-turn diff (#4, #15, slice G); on macOS it drives `open`/AppleScript, on Windows it launches the case's app (an isolated profile for Chromium browsers) and closes only the document it opened (#155) |

- **Providers.** `AgentProvider` streams `AgentOutput::{Text, Status, Usage}` from an `AskRequest`
  (question, context, earlier turns). `AgentChoice` names the four built-in choices and builds
  the selected one:
  - `ClaudeCodeProvider` — the local `claude` CLI in headless mode, with its own subscription
    login (`claude-code`), or with a `ClaudeCodeEndpoint` from Settings (`claude-code-api-key`):
    `ModelConfig.base_url` becomes `ANTHROPIC_BASE_URL`, the saved key becomes
    `ANTHROPIC_API_KEY` for Anthropic's API or `ANTHROPIC_AUTH_TOKEN` for a gateway, and
    `.model` becomes `--model`. These replace any `ANTHROPIC_*` endpoint, key or model variable
    the app inherited.
  - `AnthropicProvider` — the Messages API over HTTP + SSE. `ModelConfig.base_url` and
    `.model` override the endpoint and model id; requests to Anthropic's own endpoint keep the
    `output_config` effort, `fallbacks` and beta header, while custom endpoints get only the
    standard Messages API fields. `supports_images = false` omits the screenshot.
  - `OpenAiProvider` — any OpenAI-compatible `chat/completions` endpoint. The key (optional) is
    sent as a Bearer token; the screenshot is an `image_url` data URL when images are enabled.
- **Settings.** `ModelConfig` is persisted in `settings.json` next to the agent choice. It holds
  only the base URL, model id and image flag; API keys are read and written through
  `OsDriver::secret_{get,set,delete}` under the provider's account (`anthropic-api-key`,
  `openai-api-key`, `claude-code-api-key`). The macOS driver uses the Keychain; the Windows
  driver uses Credential Manager (`app.tweakie/<account>`). `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and
  `OPENAI_API_KEY` are development fallbacks only. Base URLs and model ids are never read from
  the environment, so variables set for other tools cannot silently redirect Tweakie. Settings
  also offers a read-only “Test connection” probe of the provider's models endpoint.
- **Windows driver.** The ask flow is implemented: secret storage, the global hotkey, the focused
  app, the cursor, the display list, UI Automation selection and browser URL, and
  Windows.Graphics.Capture screenshots with Tweakie's own windows excluded. The UI Automation tree
  (`ui_tree`) is implemented for the Tool API; `perform` and `request_permission` remain
  `Unsupported`.

## 2. Permissions (macOS), in one table

| Permission | Used for | Without it |
|---|---|---|
| Screen & System Audio Recording | Screenshot of the display the cursor is on | Text-only context |
| Accessibility | Window title, selected text, open document path | App name only |
| Automation (per browser, prompted on first use) | Current page URL | No URL |

## 3. Scripts and CI

- `scripts/bundle-app.sh` builds the Tauri app with `cargo tauri build`, signs it (with a
  `Tweakie Dev` certificate when present, else ad-hoc) and with `--install` copies it to
  `/Applications`. The bundle is what gets privacy permissions: macOS ties them to the app bundle
  and its signature.
- `scripts/ci_autolabel.py` labels a new issue from `LABELING.md` with the model gateway;
  `scripts/sync-labels.sh` syncs the manifest to GitHub. `scripts/ci_hygiene.py` checks a PR's
  linked issue and Conventional Commit title. Their tests are in `scripts/tests/`.
- `scripts/ci_layers.py` is the Rust layer and facade check (§1); it reads the crate manifests and
  `lib.rs` files, so it needs no Rust toolchain.
- `make check` (the scripts tests and the layer check) is exactly what `ci.yml` runs on the
  self-hosted `tweakie-gate` runner. `rust.yml` runs `cargo fmt`, clippy and `cargo test` on Linux
  and clippy for the Windows and macOS targets, but cannot build `ui` for Linux or macOS.
  `make check-mac` on a Mac (`check` and `make rust`) is the full build (ADR-0001).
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
