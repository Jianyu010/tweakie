# Current status

Updated 2026-12-18. This page is mutable current guidance, not a history log.

## What is accepted and built on `main` today

- **Rust-only workspace under `src/*`** ([ADR-0006](adr/0006-rust-only.md), #191) across 6 layers (L0–L5)
  enforced by `make check` (`scripts/ci_layers.py`, [ADR-0001](adr/0001-ci-runs-make-check.md)).
- **End-to-end ask flow**: `ui` → `ambient-rt` → `probe` Quick lane + `recorder` rolling buffer & tails
  → `model-call` streaming (`ClaudeCodeProvider` / `AnthropicProvider` / `OpenAiProvider`) → `media-manager`
  (`ConversationStore` & in-memory `EvidenceCache`).
- **Boundary schemas and declarative rules**: strong-typed boundary schemas in `src/contracts` and
  declarative policy/routing tables in `src/rules` (#192).
- **Usage ledger (S0 of #297, #299)**: `AgentOutput::Usage` now charges an `ambient-rt` `Ledger`
  instead of being discarded. Hourly call and token counts persist in a third SQLite domain,
  `usage.sqlite3` (`media_manager::api::UsageStore`, schema v1), so an hourly budget survives a
  restart; per-call details stay in memory and die with the process. Only counts are written —
  never a question, title, URL or body — and `clear()` removes them from memory and disk. The panel
  shows the last real call's tokens and the current hour's totals. [ADR-0009](adr/0009-usage-ledger.md)
  is `Proposed`.
- **Proactive seams (#301)**: `OsDriver::idle_time` answers the session's time since the last
  keyboard/mouse input on Windows and macOS (default `Ok(None)` where a driver cannot answer);
  `ReaderReport::content()` exposes the bounded window without parsing the rendered block; and
  `common::tokens` is the single text-token basis for the probe assembler and the runtime context
  engine. Nothing calls the new seams yet, so behavior is unchanged.
- **Image tokens from real dimensions (#404)**: `common::tokens::image_tokens` prices an image
  at `w × h / 750`, rounded up (1512×982 → 1980; 800×600 → 640). The Recorder records each
  frame's captured size, `EarlierFrame` and the packet's current screen carry it, and the `v0`
  builder fills `Image::width`/`height`; an image whose size is unknown falls back to a producer
  estimate and then `TargetModel::image_tokens`, with a `Downgraded` note, so a fixed 1600 is
  never silent. The probe assembler, the runtime context engine and the evaluation's reported
  cost share the basis. The one-image ask policy, privacy gates and payload shape are unchanged;
  cropping is still not produced, so a full display is priced higher than the old fixed fallback
  (the spec records the split in §2.5).
- **Payload tails have distinct owners; the dead `Presence` message is gone (#406, #408)**:
  `ContextPayload.tail` is this ask's return tail (events only, filled when the tail settles,
  frames never attached), while `RecorderPart.tail` stays the previous turn's post tail; the
  assembler no longer copies one into the other, and contract/assembler/probe/session tests keep
  the ownership distinct. `ProbeMessage::Presence` — defined but never produced or consumed —
  is removed with `PROTOCOL_VERSION` at 2 and the removal as its migration.
- **Context-quality fixtures live under `usecases/` (#407)**: the 25 gate scenarios moved from
  `docs/research/fixtures/context-quality/` to `usecases/context-quality/fixtures/`, and
  `usecase eval` loads that path by default. `usecases/context-quality/scenario.toml` declares
  the `context-quality` eval family: the usual header, no `cases/`, and its
  `fixtures/<id>/scenario.json` manifests listed in the generated index instead of a cases table.
  `scripts/ci_usecases.py` validates every manifest and its named screenshots, so eval fixtures
  go through the same tree gate as runner cases. No scenario content, arm or output changed.
- **No rolling screenshots by default (#412)**: `FramePolicy` now has three states. `NoFrames` is
  the default and takes no rolling screenshot at all; `Keyframes` (renamed from `Text`) is opt-in
  visual memory that keeps up to four stable keyframes; `Legacy` stays the ADR-0003 dense/sparse
  rollback until #332 removes it. Under `NoFrames` the recording loop skips the whole screenshot
  block, so events and the text ring keep recording and an ask still captures the current screen
  once through `protocols::capture_context`. Tail frames stay empty under `NoFrames` and
  `Keyframes`, and any policy switch still empties the frame track. The default background cost
  is now the tick, focus and text-read cost; Windows evidence is recorded in
  [the update entry](updates/2026-11-30-no-frames-default.md).
- **One capture order, owned by the Probe (#305)**: `probe::api::capture_scene` runs the
  caller's `Recorder::snapshot`, then `protocols::capture_context`, then `attach_attention`,
  and returns the packet and the clip (`capture_scene_traced` reports each step for crash
  evidence, #149). `ui`, `usecase` and `probe-cli` call it instead of keeping their own copy of
  the sequence, and `attach_attention` now lives beside the `attention` heuristic in
  `probe::attention_packet`. Capture still precedes any Tweakie UI and the snapshot still
  precedes the driver read; behavior is unchanged.
- **Default-deny capture policy**: `CapturePolicy` by stable app ID across macOS and Windows drivers,
  `Recorder`, `Session`, and `ConversationStore`, with prompt-injection sanitization in `model-call`
  (#164, #177, #187).
- **Text ring kept on the reader seam (#599)**: `ReaderReport::part()` exposes the structured
  reader part and `ReaderCapture` carries `parts` beside `evidence`; `probe::text_sampler` reads
  `first_body_part()` directly instead of parsing the rendered block and re-cutting the body from
  the head. Truncation follows the slice anchor (a tail body keeps its end) in the samplers,
  the Recorder's re-cap and the proactive digest excerpts. `TargetKey` records the app display
  name (`app_name`, old payloads default to `None`) beside the identity `app_id`. The derived
  interface `probe::ring_text` / `RingItem::render` (short source label, anchor, anchor-aware
  excerpt, source length only when cut, no hash) is re-exported from `ambient_rt::api` and now
  feeds the ask recorder text (#602).
- **Ring spans in the ask recorder text (#602)**: `attach_attention` appends the newest held
  text-ring spans (`RingItem::render()`, newest first) after the event timeline in
  `recent_activity`, under an `ActivityLimits { tokens, spans, span_tokens }` limit. The count
  is `proactive.text-span-send` (default 2, range 0–6, at most `text-span-keep`), shown as
  "Page spans sent" / "发送的页面片段数" in the Activity page's Page text card; each excerpt uses
  `text-span-tokens` and the span's anchor direction. The item exists without events when spans
  are held; every held span is eligible, so the newest span may repeat the current page the
  reader item also carries — the duplicate is accepted because the skip cannot be decided at
  capture time (reader outcome unknown) and web targets carry only the host. The recorder text
  still stays out of `describe_for_history()`. The ring model
  view moved from `ambient-rt` to `probe::ring_text` so probe can render it; `ambient_rt::api`
  keeps the re-exports. The proactive digest keeps its own constant span cap.
- **Ask timeline grouped by window switch (#593)**: `probe::attention_packet::attach_attention`
  renders recent activity as switch-anchored blocks with clicks indented underneath
  (`clicked <element>`, same-target clicks coalesced into `double-clicked` / `clicked N×`), no
  click coordinates and no scroll lines. Each block caps at six action lines, and the newest
  blocks fill an estimated-token budget (default 300, adjustable 100–2000 as
  `proactive.recent-activity-tokens` in the Activity page's recent-activity card); older blocks
  fold into one explicit line. The Recorder's clip, events, text ring, frames, digest and tails
  are unchanged, and the system prompt wording no longer mentions scrolls.
- **Background CUA is open (ADR-0012, 2026-12-11; #571, 2026-12-14)**: an explicit `background`
  mode may act on the bound window without changing focus, behind an exact-mode grant and
  default deny; text input, paste, keys and opening a menu stay inline-only. The gate keeps every
  binding, allowlist and pause check, skips only the foreground rule, and requires a session
  idle for at least one second. A background action is decided from the snapshot: the driver
  re-checks the process and window were not reused, then compares the node's enabled and state
  facets after locating it, and refuses without retrying or falling back to inline on any
  difference. `desktop.windows` lists the bound app's windows read-only as the proof an action
  did not raise it. Background read stays a separate capture exception: `desktop.snapshot` and
  `desktop.read` take an explicit `background` choice, and on Windows a read may describe the
  bound window while another app is in front after the same binding, allowlist and pause checks;
  macOS reports both as unsupported.
- **Automation and CI infrastructure**: CI, hygiene, gate, merger, and the 15-minute `gate-tick`
  sweep run on GitHub-hosted runners (`ubuntu-24.04`, `windows-2025` for the Rust Windows link;
  #640), with the AI review gate on hp-laptop's `opencode-review` runner
  ([ADR-0005](adr/0005-ai-review-gate.md)), the automatic merger
  ([ADR-0002](adr/0002-merge-gate-and-merger.md)), and the auto-label bot on hp-laptop's
  `tweakie-merge` runner (local model gateway).
  There is no review-override label: a collaborator's `ai-review` label forces the internal AI
  review of an outsider's PR. External PRs are governed by the external-PR policy (#642): at most
  2 open PRs per author (drafts included), CI-definition/workflow-tree checks, budgeted automatic
  workflow approval (8 heads per PR/author per 7 days, 40 globally), automatic strict-JSON fork
  review within scope (1-25 files, <=1000 changed lines, <45KB request; 8 review runs per
  PR/author per 7 days, 20 globally, one external slot) posting a digest-bound `Fork review #<pr>`
  status, and a narrow public-docs auto-merge route gated by a collaborator's `pr/docs-approved`
  scope label and pre-merge rechecking after internal PRs. Other outsider PRs are merged by a
  person ([ADR-0015](adr/0015-collaborator-ai-review-label.md), #615) and the internal flow is
  unchanged.
- **Owner-approved self-evolving documentation governance** (#211): concise static [AGENTS.md](../AGENTS.md)
  / `CLAUDE.md`, [docs/README.md](README.md), `docs/protocols/`, `docs/procedures/`, `docs/lessons/`,
  and unified history in [docs/UPDATES.md](UPDATES.md) + `docs/updates/`.

## In-flight and proposed work (Synthesized Desktop Companion Architecture, RFC #198 & Streams #205–#210)

Wave 2B/2C and feature streams (#193–#197, #205–#210):

- **P0–P6 execution plan (#425, #426)**: the design is in
  `docs/plans/2026-12-01-p0-p6/`; P0 decisions were recorded 2026-12-01. P1 (#427–#429:
  `plan_request`, streaming `open_agent`, retire `explicit_ask`) and P2 (#430–#432: bounded
  `AgentRun`, provider tool use, UI pump) are merged as of 2026-12-02. P3 (#440–#444) is merged
  as of 2026-12-02, except #443 remains open pending the first macOS nightly pass of the
  ask-modes case; the panel's per-conversation answer modes, capability gating and cost display
  are in. Its user-facing labels are "直接回答 / 分步作答" (Answer directly / Work step by step):
  the mode selects the execution shape (one call vs the bounded multi-round tool loop) and never
  grants permission — which tools exist and what each may do is decided by the tool set and
  policy, with P6's `act` behind its own Guard. The old "先查再答" label is rejected because the
  loop will later carry writes. **P4 (Job lane) was deferred on 2026-12-02**: a single-attention
  chat does not need a parallel background-question queue; its design is retained as reference
  and its runtime pieces return only when a real long task or background exclusive CUA exists.
  P5 (read-only CUA: node identity, `desktop.snapshot` / `desktop.read`, staleness rules) is
  merged as of 2026-12-02 (#451 + PR #454 identity; #452 + PR #455 tools). Its gate is met:
  stale/ambiguous identity is covered by unit tests and one live Windows snapshot + read ran;
  macOS runtime evidence comes from the Mac CI job. ADR-0004 was accepted on 2026-12-02 with a
  backend-neutral reading: URL + API-key providers are the primary path and receive Tweakie's
  tool definitions natively; the Claude Code provider stays read-only, and its MCP bridge is
  deferred. P6 `act` is next; its first slice, the tool-dispatch prep (one `ToolName` catalog,
  `ToolHost` routing per-tool handlers, and the driver's `SnapshotResolver` over a
  `SnapshotStore`), is merged as of 2026-12-02 (#460). The second slice, Guard, is merged as of
  2026-12-03 (#462): `contracts::ActionPolicy` and a working `guard::Guard` with grants,
  session/hour budgets, single-use 60-second confirmation tickets bound to the action, the
  e-stop from either the runtime flag or the persisted policy, and a fail-closed audit. The third
  slice, the quiet node engine, is merged as of 2026-12-03 (#464): `ActionTarget::Node` names a
  P5 snapshot reference, `ActionReceipt`/`ActionReport` keep `dispatched` and `verified` separate,
  and `OsDriver::act_on_node` uses UI Automation Invoke/Value patterns on Windows and `AXPress`
  / `AXValue` on macOS, locating the node by the identity the snapshot emitted within a bounded
  walk (never by position). `engine::QuietNodeEngine` resolves the reference first, so an expired
  or ambiguous one is refused before dispatch, and `set-value` is verified by one bounded re-read.
  The fourth slice, the `act` tool and its confirmation card, is merged as of 2026-12-03 (#466):
  `ActTools` resolves the reference, re-runs the capture gate, then invokes the ladder; an
  irreversible verb returns a single-use ticket to the panel only, the model sees a ticket-free
  `ActionSummary`, and one run acts at most once. The fifth slice, the e-stop with persisted
  policy and append-only audit, is merged as of 2026-12-04 (#468, PR #469): `PolicyStore` reads a
  hand-editable `guard/policy.json` and applies a hand edit live without a restart (one stat per
  gate call, a re-read only when the file changed), fails closed to default-deny when the file is
  missing or unreadable, and writes the e-stop through a temporary file and a rename;
  `AuditLog` appends one `TraceEvent` per JSON line; the fixed Ctrl+Alt+Esc shortcut, the tray
  item and the panel button share one switch, and `SwitchOutcome` names which part of a
  stop/resume failed. The acceptance use cases are merged as of 2026-12-04 (#470, PR #471): the
  `cua-act` scenario, and a runner `act` step that drives the same dispatcher, Guard and ladder
  with a default-deny policy and a store holding no snapshot, so the stale-ref refusal runs
  weekly without a test app. A live verified quiet action ran on 2026-12-04 against a real
  WinForms text field in front of the user, through the production `ToolHost` and its foreground
  gate: the receipt reported rung `uia`, dispatched and verified, with every quiet effect false
  except `text_changed`; a fresh snapshot showed the written value, the pointer stayed put and
  the audit held two lines. P6's implementation is complete and its engine acceptance row now
  has live evidence. The authorization card arrives as of 2026-12-07 (#488): with no covering
  grant, Guard answers `NeedsAuthorization` instead of a flat denial, and the panel grants the
  app and verb for this conversation or always, each carrying a bounded default budget of three
  actions per conversation and fifteen per hour. A card for an irreversible verb also carries
  that action's confirmation, so the user sees one card rather than an authorization followed by
  a second confirmation card; session grants and pending tickets die with the e-stop or a new
  conversation; re-authorizing refills the grant's session count but not its hour; an always
  grant is written through `PolicyStore`, so a zero policy-wide budget never refuses the grant it
  was given for. What remains is #443's first macOS nightly pass and editing an existing grant's
  verbs or budget in Settings, which stays deferred — a new grant comes from the card, and the
  policy file remains hand-editable. A mode is still not a
  permission: `act` stays behind Guard.

- **Proactive look host** (#403, #405): `ambient-rt::look_host` composes the schedule, interval
  digest, ledger and bubble gate behind a `Judge` port. `poll` is the cheap local check
  (pause/exclusion, gate, `[proactive]` hourly caps, due interval); the blocking one-shot call
  runs on a `ui` worker and `settle` charges only the proactive bucket and releases a line only
  if the bubble window actually showed it and the gate still allows the topic. The worker
  re-checks the ring's policy revision, a live pause probe and the frontmost allowlist under
  `policy_change` before the call, and all three again before showing, so a lock, revocation or
  switch during the blocking call is silence. The companion loop checks every 5 s with at most
  one look in flight, resolves `Proactive + SingleTurn` through `ModelRouter::resolve_mode`, and
  re-reads the rules on save. The judge takes the one-shot agent the connected provider exposes
  (`AgentProvider::structured`), so ask and look share one endpoint, key, model and proxy (#415);
  Settings names the actual reason when no look can run (no agent, or a Claude Code subscription
  login with no structured endpoint) instead of a generic "not running" note. `Recorder::look_ring` reports the events, bodies and
  real coverage without copying frames, and an Expand/Dismiss/Snooze/expiry on a proactive bubble
  records Engaged/Ignored in the gate; a proactive bubble whose surface could not be shown is
  withdrawn, so it cannot reappear after the silent settle or expire as an ignore. #405 adds
  process-lifetime wake-up and OS-query counters
  (`common::counters`) and a one-minute count-only log, the measurement recipe for #332. Not yet
  accepted as an ADR; the host is wired, and `usecases/proactive/` (#480) drives it through the
  production schedule, gate and ledger with a real structured judge. A live look was recorded on
  2026-12-07 (Windows, a local OpenAI-compatible gateway): the case passed, the judge chose
  silence, and the call took 1.5 s (#482). The app's own live run is still unrecorded. R1
  diagnostics (#484) add a metadata-only 24 h timeline under the host: each check records the
  caller's outer gate, the schedule's `NotDue` reason, the judge's answer and the bubble's
  delivery, without changing any trigger, gate or budget decision.
- **Static model modes and call origins** (#391, [ADR-0011](adr/0011-static-model-modes-and-call-origins.md), `Proposed`):
  `contracts` carries `ModelCallOrigin` (`Explicit` / `Proactive`) and `ModelMode` (`SingleTurn` /
  `AgentLoop`) as two separate axes. `ModelRouter::resolve_mode` is the one pure decision table:
  the explicit ask resolves `Explicit + SingleTurn` and is behaviorally unchanged, an `AgentLoop`
  request degrades to one turn with an `Unsupported` note, and the proactive side is single-turn
  only. The mode is a static caller input, never inferred; the proactive caller resolves
  `Proactive + SingleTurn` at its call site (#403).
- **Stream 1 (#205)**: Multimodal `protocols` readers (`pdf_reader`, `webpage_reader`, `video_watcher`,
  `audio_analyzer`, document family). The shared evidence-text boundary and the 46-entry opener
  capability manifest are implemented (#224), together with the read-only `ReaderContext`,
  `ReaderRegistry` and the Probe capture seam (#225), and the freshness/live-handle rules (#226):
  dirty title markers, opener saved flags and live handles validated for process exit, PID
  reuse and window loss (the report keeps these machine-side fields; the model-visible block
  renders only high-signal fields, #589). The generic accessible-text fallback
  (`screen_text_reader`, kind `screen-text`) is implemented for Windows UIA and macOS AX trees
  (#240); it runs only when no specific reader produced evidence. The controlled Chromium CDP
  channel is implemented (#227): a private headless browser, explicit loopback target discovery,
  bounded read-only snapshots for URL/DOM/selection/scroll/viewport, media state and the PDF
  viewer's page/total, with hard deadlines, cancellation and `MutatesShadowView`; Linux returns
  `Unsupported`, and macOS compiles the same mechanism without a live run. The read-only
  media-session sensor is implemented (#228): Windows SMTC app/title/artist/album, playback
  state, timeline and a position labelled `smtc` or `smtc-extrapolated` with its estimate
  detail; macOS and Linux return `Unsupported` rather than scraping player UI. The PDF reader
  is implemented (#229): it returns file or remote-URL locators, parses a local file for page
  count, metadata, outline count and a bounded current-page window, never downloads a remote
  PDF, refuses encrypted files, and accepts an injected `PageProvider` for the current page.
  The web page reader is implemented (#230): it returns a URL locator, reads a public page with
  a bounded anonymous fetch or a local HTML file, extracts clean article text and links, and
  accepts an injected `LivePageProvider` for selection, scroll and viewport text; a login or
  anti-bot wall degrades to a locator plus an issue. The video reader is implemented (#231):
  locator, explicit CDP/SMTC/file position with a seek-reset guard, bounded caption windows and
  an optional injected keyframe provider. The audio reader is implemented (#232): locator,
  explicit position, an injected `TranscriptionPort` (no bundled engine), a bounded transcript
  window and an optional ffmpeg audio-track extractor; remote streams stay metadata-only. The
  document-family reader is implemented (#233): TXT/Markdown text with an encoding/line count
  and Markdown outline, and DOCX/XLSX/PPTX structure (headings and paragraphs, sheet dimensions
  and a bounded grid preview, slide text and notes) parsed from the bounded ZIP package without
  running macros or evaluating formulas, with an injected live-position provider for save
  state and page/sheet/slide/line. The Office COM live-position adapter is implemented (#234):
  it attaches only to an already-running Word/Excel/PowerPoint, selects the focused, active or
  first open document, and reports path or unsaved display name, `Saved`, page/count,
  sheet/count/selection/used range, slide/count/selection size under an STA thread with the
  caller's deadline and cancellation; it never starts, saves, closes, activates or reads
  document text. A separate read-only `WordSelectionReader` (#486) is the channel the Word
  write gate builds on: it reads the current selection's text, the document id and a stable
  SHA-1 hash through the same ROT/COM rules, distinguishes an empty selection from no document
  and a non-Word app, and never activates Word, moves the selection or writes. The WPS adapter
  (#235) reads the same Writer/Spreadsheet/Presentation
  metadata through the `KWPS`/`KET`/`KWPP` ProgIDs (with `Path` empty never leaked as a path) and
  adds a PDF page seam: the path comes from the WPS process command line and the current/total
  from the PDF window's UIA label, with an issue instead of a guessed page for a different tree.
  The PDF reader is now registered with that provider. The Notepad adapter (#236) reads the
  focused document's caret line, column and a 300-character line window through a read-only UI
  Automation `text_caret` driver seam (TextPattern2 `GetCaretRange`, or a collapsed selection as
  the insertion point), reports a missing caret, a provider failure or a bounded read as an
  issue, refuses unbound reads and dialog fields, and never focuses, scrolls or changes the
  selection. Windows is the only platform with live reader evidence; macOS
  shares the same seam and is expected through AX, Office COM and WPS report `Unsupported` there
  pending separate adapters, and Linux is compile/test only.
- **Stream 2 (#206, #195)**: Implemented `ambient-rt` `AttentionWorkingSet` (model-free spatial +
  temporal multi-window attention scoring), upgraded `BehaviorEngine` (split-screen seam avoidance &
  ping-pong hold hysteresis) and `PresentationArbiter` (working-set highlight retention & cognitive
  flow bubble deferral), and built the Desktop Companion UI Shell in `src/ui` (`avatar` with 60fps
  2.5D/Live2D rigged cat & velocity-profiled locomotion, `bubble`, `highlight`, and pre-UI context
  freeze transition to `panel`).
- **Stream 3 (#207, #193) — closed 2026-11-13**: `media-manager` unified storage — SQLite WAL
  history and metadata landed and accepted ([ADR-0007](adr/0007-media-manager-sqlite-store.md), owner-accepted
  2026-11-13) with FTS5 search, verified legacy import, and erasure; memory ring (`LeaseId`/TTL)
  and blob files landed in #193.
  The content-addressed artifact store landed: SHA-256 objects with atomic writes and dedup,
  a `media.sqlite3` v2 artifact index, and `gc` reconciliation/legacy import (#220). An opt-in
  ephemeral budget eviction landed (`put_ephemeral_with`: expired, inactive-display frames,
  other unleased frames, then oldest; live leases and each display's newest frame protected;
  the default `put_ephemeral` still refuses without evicting), and the cross-process frame
  transport — additive chunked fetch over the existing loopback IPC — is accepted in
  [ADR-0008](adr/0008-loopback-media-fetch.md) and implemented (#242): `FetchMedia`/`MediaChunk`
  carry base64 byte ranges in bounded chunks, the daemon advertises the capability and serves it
  only for the per-launch bearer token while leasing the item, and `ambient-rt`'s `fetch_into`
  reassembles the bytes and re-homes them in the consumer's own in-memory `MediaManager`; no
  path writes pixels to disk.
  The policy now reaches production writers (#243): `probe::MediaPort::put_ephemeral_with`
  carries the frame's display and priority (the cursor display is `Normal`, other displays
  `InactiveDisplay`; with no cursor crop no display is marked inactive) and the extraction
  clock, the legacy `put_ephemeral` keeps the refuse-only default, the Probe daemon writes
  through a `MediaManager`-backed port with a 256 MiB budget, and the desktop app constructs
  its own `MediaManager`. Concurrent evicting puts, `gc_ephemeral` sweeps and lease churn are
  stress-tested: the byte counter, order index and leases stay consistent and no file appears
  (#245). The privacy gate now reaches every media write entry point (#250): `put_ephemeral`,
  `put_ephemeral_with` and `put_artifact` require the caller's `CapturePolicy` and refuse with
  `PermissionDenied` before any budget check, sweep, database open, directory creation or object
  write while capture is paused or the frontmost app is denied; an unidentified frontmost app is
  denied whenever a deny list exists. The Probe port and the `fetch_into` re-home path forward
  the same policy, and the extractor derives it from the request's deny list and the latest focus
  event. Both SQLite stores now bound WAL growth (#252): after a successful write they run
  `PRAGMA wal_checkpoint(PASSIVE)` once the `-wal` sidecar has grown 4 MiB since the last check,
  and `checkpoint()` lets a periodic caller tick the same check; an incomplete checkpoint (a
  reader holding a snapshot) is reported and retried, and erasure keeps its `TRUNCATE` + `VACUUM`.
  Large ephemeral frames (#251) now reuse a bounded pool of released buffers (256 KiB minimum,
  16 buffers / 16 MiB default): a released buffer is zeroed across its whole capacity, only
  large puts draw from the pool, a reused buffer is at most twice the frame's size so uncounted
  checked-out capacity stays bounded, and refusals or expired items store nothing; the
  zero-disk guarantees are unchanged. RFC #207 is closed (2026-11-13). `ThemeSessionId` queries,
  artifact app-scoping and shared-memory zero-copy are not in #207 (owner decisions, 2026-11-13);
  chunked base64 over loopback is the accepted transport. Artifacts stay un-scoped by app
  (#253): `MediaErase::App` removes metadata only and saved artifact objects remain, and an
  app-scoped erasure surface must state that before it runs.
- **Stream 4 (#208)**: `rules` hot-reload/validation and `guard` enforcement (grants, budgets,
  confirmation tickets, audit log; [ADR-0004](adr/0004-agents-act-only-through-tweakie.md)
  accepted 2026-12-02).
- **Stream 5 (#209, #194)**: Isolated `probe` subsystem over loopback TCP (length-prefixed JSON)
  and `Harness` Context Engine.
- **Stream 6 (#210, #196, #197)**: `ThemeRouter`, `WorkerRouter`, `TweakieCore`, `ModelRouter`, and DAG
  `WorkflowEngine` with `tweaker` verification/rollback.

## Open questions (ask, do not guess)

- **Spec open questions**: see `docs/specs/2026-10-22-layered-architecture.md` §10.
- **Label taxonomy**: `area/*` label manifest values (#27).
- **Storage economics**: retention and compression thresholds for blob storage and attention ring buffers.
