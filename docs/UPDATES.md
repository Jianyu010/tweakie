# Documentation updates

Oldest first; append consolidated entries at the bottom. Current instructions live
in the topic documents. [Pending entries](updates/README.md) are also part of the
history. [Consolidation procedure](procedures/documentation-maintenance.md).

<!-- source: 2026-10-21-api-tarball-checkout -->
- 2026-10-21 — **CI fetches no git from github.com (#41)**: `ci.yml`, `rust.yml` and
  `hygiene.yml` download the tree as the API tarball at `github.sha` (as PPMA does), and
  `scripts/ci_hygiene.py --pr N` reads the changed files from `pulls/N/files` instead of
  `git diff`; hp-laptop's runners often reach api.github.com while github.com times out.

<!-- source: 2026-10-21-gate-skipped-runs -->
- 2026-10-21 — **The merge gate ignores skipped check runs (#45)**: a PR that was a draft keeps the
  skipped `check`/`hygiene` runs from then; `tier1_problems` now leaves them out, so they no longer
  keep `merge-gate` from going green. Each required name still needs one successful run.

<!-- source: 2026-10-21-merge-gate -->
- 2026-10-21 — **Merge gate and automatic merger ported from PPMA (#37)**: `scripts/ci_gate.py`
  posts the `merge-gate` commit status (every required `check,hygiene` run on the head must pass;
  drafts, `pr/hold`, conflicts and a shared head keep it pending) and `scripts/ci_merge.py` merges
  every eligible green PR, oldest first. `gate.yml` and `gate-queue.yml` run on two new trusted runners, `tweakie-merge`, apart from
  the `tweakie-gate` runner that runs PR code;
  `TWEAKIE_MERGE_TOKEN` and `MERGER=dry-run` configure the merger. See ADR-0002.

<!-- source: 2026-10-21-merge-token-cost -->
- 2026-10-21 — **What `TWEAKIE_MERGE_TOKEN` is for, corrected (#48)**: the workflow token can merge
  PRs that change `.github/workflows/` (it merged #42); without the token, the bot's merges start no
  push workflows, so `main` gets no CI run for them. ADR-0002 and AGENTS.md said otherwise.

<!-- source: 2026-10-21-repo-skeleton -->
- 2026-10-21 — **Repo skeleton added (#29)**: AGENTS.md (+ CLAUDE.md), ARCHITECTURE.md, a Makefile
  and `make check` in CI, a ported `scripts/ci_hygiene.py`, the PR template, dependabot,
  `.editorconfig`, the ADR/status/specs/plans/ops docs, and CI and hygiene workflows on the
  `tweakie-gate` runner.

<!-- source: 2026-10-22-agent-bridge -->
- 2026-10-22 — **`tweakie-agent` is now `tweakie-agent-bridge` (#53)**: the L3 Agent Bridge of
  #50, with the provider interface and `AgentChoice` behind its `api` facade, the Anthropic and
  Claude Code providers under `backends`, and `prompt`, `stream` and an empty `tools` module.
  The providers, prompt and stream are unchanged.

<!-- source: 2026-10-22-ai-review-gate -->
- 2026-10-22 — **The AI review gates the automatic merge (#64)**: a green `check,hygiene` no
  longer merges a PR by itself. Once tier 1 passes, the gate dispatches `opencode-review.yml` on
  `main`; `merge-gate` goes green only on a clean OpenCode review of the head with every finding
  answered, or on a maintainer's `ready` override. Docs-only PRs outside `docs/adr/` skip the
  review, and platform evidence (`make check-mac`, `tweakie-probe`) now depends on the files a PR
  touches (ADR-0005).

<!-- source: 2026-10-22-attention-buffer-design -->
- 2026-10-22 — **ADR-0003 accepted; the attention buffer design is settled, not built (#79)**:
  invariant 6 now allows the in-memory rolling buffer and a short tail after submit. ADR-0003 and
  the layered spec give the Recorder a dense tier (~10 s), a sparse tier (~3 min of frames tied
  to events) and ~10 min of events, frames with a full-resolution cursor crop, and a 1.5 s tail
  after the user leaves Tweakie: sent with the ask when they leave within 0.75 s of submit, else
  kept for the next follow-up. `AttentionClip` carries the tiers, crops and tail, and the
  Recorder facade has a `tail` method that returns an `Unsupported` issue.

<!-- source: 2026-10-22-component-facades -->
- 2026-10-22 — **Facade crates `tweakie-hunter` and `tweakie-tweaker` (#53)**: the L3
  components of #50 exist as `api` facades with their `ports` traits and the module tree as empty
  submodules. `hunt`, `expand`, `act` and `confirm` return an `Unsupported` issue; nothing is
  hunted or changed, and the Hunter does not depend on the engines.

<!-- source: 2026-10-22-configurable-model-backends -->
- 2026-10-22 — **Configurable model backends (#13)**: Settings can pick Claude Code, the
  Anthropic Messages API, or any OpenAI-compatible `chat/completions` endpoint, with a base URL,
  model id and an “accepts images” toggle that sends text-only context without the screenshot.
  API keys go to the OS secret store; the Windows driver now implements Credential Manager
  get/set/delete (`app.tweakie/<account>`) instead of returning `Unsupported`. Base URLs and model
  ids come only from Settings, not from the environment. Settings has a “Test connection” button
  that probes the models endpoint with the current (unsaved) form values and reports whether the
  endpoint answers and lists the configured model. Claude Code's `ANTHROPIC_AUTH_TOKEN` is
  accepted as a key fallback, and Settings says whether the key is saved, comes from the
  environment, or is missing. Covered by request-shape, SSE, endpoint and settings-migration
  tests; verified against a local streaming mock endpoint on Windows.

<!-- source: 2026-10-22-contract-types -->
- 2026-10-22 — **Boundary types in `tweakie-contracts` (#53)**: the types of the layered spec's
  §4 (`Issue`, `Budget`, `AttentionClip`, `AttentionReport`, `ToolManifest`, `HuntPlan`,
  `Evidence`, `ContextBundle`, `ActionRequest`, `ActionOutcome`, `TraceEvent` and the request,
  outcome and handle types around them) exist as serde values with no logic, and
  `tweakie-common` has a `Cancel` token. Nothing uses them yet.

<!-- source: 2026-10-22-foundation-facades -->
- 2026-10-22 — **Facade crates `tweakie-guard`, `tweakie-recorder`, `tweakie-inference` and
  `tweakie-engines` (#53)**: each has its `api` facade and the module tree of #50 as empty
  modules. Every method returns an `Unsupported` issue: Guard refuses every check, the Recorder
  returns an empty clip, and no engine or model client runs.

<!-- source: 2026-10-22-gate-retry-5xx -->
- 2026-10-22 — **The merge gate survives a transient GitHub server error (#86)**: `GitHub.call` in
  `scripts/ci_gate.py` tries a 429/500/502/503/504 again up to twice (2 s, then 4 s) for calls
  safe to repeat (reads, GraphQL queries, status writes, label removal), never past the sweep's
  deadline; a 4xx, a comment, a review dispatch or a re-run stays one try.

<!-- source: 2026-10-22-layer-check-contracts -->
- 2026-10-22 — **Rust layer check; `tweakie-contracts` and `tweakie-common` (#53)**:
  `scripts/ci_layers.py` (in `make check`) reads each crate's `Cargo.toml` and fails on a
  dependency that is not downward in the L0–L5 table of #50. `ContextPacket` moved from
  `tweakie-core` to `tweakie-contracts` and the clock helper to `tweakie-common`; no behavior
  changed.

<!-- source: 2026-10-22-layered-agent-guide -->
- 2026-10-22 — **Agents get the Rust layout and its rules; `make check` enforces the facade
  (#69)**: AGENTS.md §6.2 says where Rust code goes, the downward-only and one-`api` rules, ports,
  "errors are notes" and how to add a crate; `ARCHITECTURE.md` §7 shows the layers and the Rust
  ask flow. `scripts/ci_layers.py` now also fails when an L1–L4 component crate's `lib.rs` has a
  public item other than `pub mod api;`, and `make check-mac` runs the new `make rust` (fmt,
  clippy, tests).

<!-- source: 2026-10-22-layered-architecture -->
- 2026-10-22 — **Layered architecture proposed (#50)**:
  `docs/specs/2026-10-22-layered-architecture.md` splits Tweakie into layers L0–L5 (Hunter, Agent
  Bridge and Tweaker over a session runtime), with facades, contract types and downward-only
  dependencies; its crate layout is built (#53) and the new components are facades only.
  ADR-0003 (rolling in-memory attention buffer) and ADR-0004 (agents act only through `act`,
  behind Guard) are Proposed.

<!-- source: 2026-10-22-merge-gate-cancelled -->
- 2026-10-22 — **Cancelled check runs carry no verdict (#45)**: `merge-gate` ignores a
  `cancelled` tier-1 run, like a `skipped` one, so a later successful run on the same head can
  pass; `revoke` no longer fails the gate for a cancellation. A real failure still blocks.

<!-- source: 2026-10-22-panel-drag -->
- 2026-10-22 — **The panel drags from its background (#71)**: the whole panel is a deep Tauri
  drag region, so dragging blank space (the bar, its padding, the context chip) moves the window
  like the Swift panel; the transcript, history and notes opt out so text stays selectable. A
  focus loss now dismisses the panel only when the cursor actually left it, so starting a drag
  no longer closes it.

<!-- source: 2026-10-22-protected-issues -->
- 2026-10-22 — **Protected issues stay open (#82)**: `.github/protected-issues.txt` lists issues
  that must never close, seeded with the use case reservoir #81. PR hygiene fails a PR whose title
  or body uses a closing keyword on one (write `Refs #81`), and `protect-issues.yml` (on the trusted
  `tweakie-merge` runners) reopens one that closes anyway and comments on who or what closed it.
  Hygiene enforces the base branch's list, and a PR that drops an entry needs `Unprotect #n` in
  its body; a sweep that `gate-tick.yml` dispatches hourly reopens closes that fire no event.

<!-- source: 2026-10-22-runtime-session -->
- 2026-10-22 — **The ask panel's session lives in `tweakie-runtime` (#53)**: `Session`,
  `PanelState` and `TurnView` moved unchanged from `tweakie-app` to the new L4 crate
  `tweakie-runtime` (`session`, behind its `api` facade); `lanes`, `budget`, `router` and
  `wiring` are empty modules.

<!-- source: 2026-10-22-rust-skips-drafts -->
- 2026-10-22 — **The Rust workflow skips draft PRs (#84)**: `rust.yml` now runs on
  `ready_for_review` and skips drafts like `ci.yml`, so a draft takes no CI runner; the other
  workflows already skipped drafts and the AI review is never dispatched for one.

<!-- source: 2026-10-22-store-history -->
- 2026-10-22 — **Conversation history lives in `tweakie-store` (#53)**: `Conversation`,
  `ConversationTurn` and `ConversationStore` moved unchanged from `tweakie-agent` to the new L1
  crate `tweakie-store` (`history`, behind its `api` facade); `history.json` keeps its path and
  format.

<!-- source: 2026-10-22-tools-sensors -->
- 2026-10-22 — **Context capture lives in `tweakie-tools::sensors` (#53)**: `tweakie-core` is
  gone; `capture_context` moved unchanged to the new L2 crate `tweakie-tools`, whose `api` module
  is its only public surface. `tweakie-app` and `tweakie-probe` call
  `tweakie_tools::api::capture_context`.

<!-- source: 2026-10-22-windows-focused-app-cursor -->
- 2026-10-22 — **Windows focused app and cursor (#73)**: the Windows driver reads the foreground
  window's process (executable path as `id`, `FileDescription` as the display name, falling back to
  the file stem), window title and pid, resolving `ApplicationFrameHost.exe` to the hosted UWP app;
  and reports the cursor as 0..=1 fractions of its monitor (`DisplayId` = `HMONITOR`) under
  per-monitor DPI awareness v2. `tweakie-probe` now shows the app, title and cursor on Windows.

<!-- source: 2026-10-22-windows-hotkey -->
- 2026-10-22 — **Windows global hotkey (#62)**: the Windows driver registers the preset chord
  (Ctrl+Alt+T by default) with `RegisterHotKey` on its own message-only-window thread, invokes
  the callback on `WM_HOTKEY`, reports a chord owned by another app as `HotKeyTaken`, and
  unregisters synchronously so Settings can switch presets without restarting.

<!-- source: 2026-10-22-windows-link-check -->
- 2026-10-22 — **CI links the Windows target (#65)**: `rust.yml` builds every crate and test
  binary for `x86_64-pc-windows-msvc` with cargo-xwin on the Linux runner (MSVC CRT/SDK cached
  in the runner's `$HOME`, `rust-lld` as `lld-link`). Nothing Windows runs in CI (no Wine), so
  PRs touching the Windows driver still paste the `tweakie-probe` output (docs/windows-driver.md).

<!-- source: 2026-10-22-windows-uia-selection-url -->
- 2026-10-22 — **Windows selection and browser URL (#74)**: the Windows driver reads the selected
  text through UI Automation (`TextPattern`/`TextPattern2`, no clipboard access) and the active
  browser URL through the address bar's `ValuePattern` for Chrome, Chromium, Edge, Brave, Vivaldi,
  Arc and Firefox (best effort). A dedicated MTA worker owns the COM client, with connection and
  transaction timeouts, `AutoSetFocus` off, panic isolation and Chromium cold-start retries. The
  address-bar ranking requires a locale-independent hint and a URL-shaped value, so page search
  boxes are rejected.

<!-- source: 2026-10-23-assembler-core -->
- 2026-10-23 — **Assembler core (#107)**: the Hunter's assembler now ranks evidence (extracted
  text → UI tree → OCR → crop → screenshot), drops exact duplicates, fits `Budget::tokens` with
  text truncation and records every drop or truncation as an `Issue` with its handle; text-only
  `TargetModel`s drop images. Crate-private until `hunt` has an executor.

<!-- source: 2026-10-23-gate-tick -->
- 2026-10-23 — **The gate sweep runs every 15 minutes (#92)**: GitHub fired `gate-queue.yml`'s
  `*/15` schedule only every 3-5 hours, so a PR whose gate run failed waited that long.
  `gate-tick.yml` now dispatches the sweep (a dispatch from `main` without `pr`) every 15 minutes
  from the trusted `tweakie-tick` runner on hp-laptop.

<!-- source: 2026-10-23-label-bots-trusted-runners -->
- 2026-10-23 — **The label bots run on the trusted runners (#89)**: `auto-label.yml` and
  `label-lint.yml` hold `issues: write`, so they moved from `tweakie-gate` (PR code, now
  `hp-laptop-tweakie-gate-1`..`-4`) to `tweakie-merge`, and `test_workflow_gate.py` keeps them
  there.

<!-- source: 2026-10-23-merger-status-token -->
- 2026-10-23 — **The merger reads the gate status with the workflow token (#112)**: `ci_merge.py`
  reads `merge-gate` through `CHECKS_TOKEN`, like the check runs, so a `TWEAKIE_MERGE_TOKEN`
  without the Commit statuses permission no longer fails every run that has a green PR (403).

<!-- source: 2026-10-23-merger-workflow-token -->
- 2026-10-23 — **The workflow token cannot be counted on to merge workflow changes (#98)**: it
  merged #42 on 2026-10-21, but GitHub refused its merge of #66 (`rust.yml`) for want of the
  `workflows` permission. A PR that changes `.github/workflows/` needs a `TWEAKIE_MERGE_TOKEN` with
  that permission, or a hand merge while `merge-gate` is green; `AGENTS.md` §9, ADR-0002 and
  `scripts/ci_merge.py` say so.

<!-- source: 2026-10-23-recorder-macos-slice -->
- 2026-10-23 — **Recent activity works on macOS, off by default (#100)**: the Recorder keeps the
  last 10 s of changed frames of the display under the cursor and 10 min of focus switches,
  clicks (with the AX element under them) and scrolls, in memory only, paused during Secure
  Input and on lock. Turned on in Settings or the tray (● shows while it records), an ask adds a
  timeline and the screens from before the last two window switches; history keeps neither. The
  sparse tier, cursor crops, other displays, tails and the deny list are not built yet.

<!-- source: 2026-10-23-recording-prompt-copy -->
- 2026-10-23 — **Recent activity explains the macOS screen-access prompt (#110)**: Settings says
  macOS will ask to let Tweakie access the screen without the window picker and to click Allow,
  and, while recording, that the question recurs; until recording has been turned on once, the
  tray's switch opens Settings so the note is read before the prompt, and an install that already
  records shows Settings once at launch; the tray tooltip mentions it too.

<!-- source: 2026-10-23-review-run-name -->
- 2026-10-23 — **The review gate counts reviews again (#94)**: `opencode-review.yml`'s run-name
  was cut at its ` #` (a YAML comment), so the gate never matched a review run to its PR head and
  every member PR stayed pending. The run-name is quoted, and a `wake-gate` job on the trusted
  runners re-judges the PR as soon as its review ends.

<!-- source: 2026-10-23-rust-only -->
- 2026-10-23 — **The Swift app is removed; Rust is the only codebase (#118)**: `Sources/`,
  `Tests/`, `Package.swift` and `scripts/bundle.sh` are gone, `make check-mac` is `check` plus
  `rust`, `make bundle` builds the Tauri app, and AGENTS.md's invariants name the Rust code
  (ADR-0006).

<!-- source: 2026-10-23-rust-version-1-88 -->
- 2026-10-23 — **The workspace declares Rust 1.88, the version it needs (#116)**: `rust-version`
  was 1.85, but the code already used let chains (stable from 1.88). Raising it let clippy suggest
  let chains and `as_chunks` in three more places, now applied with no behaviour change.

<!-- source: 2026-10-23-tier1-rerun-same-head -->
- 2026-10-23 — **A re-run on the same head replaces its failed run (#88)**: the merge gate keeps
  the latest check run of each (workflow, name) on a head, read from the check suite's workflow
  run, so a `hygiene` re-run after a PR-body fix clears its earlier failure without a new push;
  `check` from `ci.yml` and `rust.yml` must still both pass, and runs whose workflow cannot be
  read all count.

<!-- source: 2026-10-23-ui-tree-evidence -->
- 2026-10-23 — **UI tree as context evidence (#105)**: `tweakie-tools` renders a driver's
  `UiNode` tree as one compact, untrusted `Evidence` text item with provenance and capture cost,
  capped at 20,000 characters; `tweakie-probe --ui-tree-evidence` prints it as the compiler would
  hand it over.

<!-- source: 2026-10-23-usecase-runner -->
- 2026-10-23 — **Use cases are a structured tree with a runner (#114)**: `usecases/` holds one
  directory per feature (`scenario.toml`, `cases/<case>/case.toml`, synthetic fixtures), after
  PPMA's regression-scenario design (spec `docs/specs/2026-10-23-use-cases.md`). `make check`
  validates it and keeps the catalogue in `usecases/README.md` current. `tweakie-usecase` runs
  the cases on a Mac through the real capture, Recorder and agent, with deterministic checks
  first and a judge second, and writes `run.json`; UC-001, UC-003 and UC-004 are automated. A
  nightly script and `launchd` template are in `docs/ops/`, not installed. Baselines and the 20%
  warning are not built yet.

<!-- source: 2026-10-23-windows-screenshot-wgc -->
- 2026-10-23 — **Windows screenshot (#75)**: the Windows driver captures the monitor under the
  cursor with Windows.Graphics.Capture through a free-threaded `Direct3D11CaptureFramePool`,
  copies the frame to a staging texture, converts BGRA to RGB, scales the long edge to at most
  1568 px and encodes JPEG at quality 0.8. Tweakie's own windows are excluded with
  `WDA_EXCLUDEFROMCAPTURE`, D3D11 falls back from hardware to WARP, and `E_ACCESSDENIED` maps to
  `PermissionDenied(ScreenCapture)`. The live test produced a 200 KB 1568x882 JPEG.

<!-- source: 2026-10-23-windows-ui-tree -->
- 2026-10-23 — **Windows UI Automation tree (#102)**: the Windows driver's `ui_tree` walks the
  foreground window's control view through the shared UIA worker, maps control types to `UiRole`,
  normalizes bounds to the window's monitor, never exposes password values, and caps depth and
  nodes; `tweakie-probe --ui-tree` prints the tree.

<!-- source: 2026-10-24-recorder-sparse-tier -->
- 2026-10-24 — **Recent activity keeps the screens of the last 3 min that matter (#120)**: the
  Recorder's sparse tier keeps, for 3 min, each frame tied to a focus change, a click or a scroll
  that settled, once it leaves the 10 s dense tier; the rest are dropped. It holds at most 60
  frames within a 15 MB budget for both tiers, thinning other displays first and then evenly,
  in memory only and cleared on every pause. An ask can now show the window the user left more
  than 10 s before the hotkey.

<!-- source: 2026-10-26-ask-tails -->
- 2026-10-26 — **Asks carry the after-asking tails (#128, slice B)**: `ContextPacket` gains
  `return_tail` (the window the user went back to after this question) and `post_tail` (the first
  departure after the previous one); `describe()` renders each as its own labelled block, with
  window names, element names and URLs reduced to one sanitized line inside a
  `<tail trust="untrusted">` fence (§6 rule 10), and the agent bridge sends only the tail's last
  frame, labelled. The app waits the 0.75 s grace on a
  blocking task, puts the return tail on the request before `provider.ask`, and arms or cancels the
  post-tail watcher on submit, ask, new conversation, cancel and close. Both tails are mirrored
  onto the session so the panel chip names them, and turning recording off during the grace ends
  the question with an error instead of leaving the panel busy. Neither tail reaches history, and
  a text-only model is told the tail screens were not sent.

<!-- source: 2026-10-26-deny-list-settings -->
- 2026-10-26 — **Deny list in Settings (#131)**: `settings.json` gains `deniedApps`, edited from a
  list on the Recent activity section of Settings (add a bundle id, AppUserModelID or app name;
  remove entries). The app applies the list to the Recorder at startup and on every change, so a
  denied app in front stops recording at once. Blanks and duplicates are removed before the
  100-entry cap; an entry that cannot be added is reported instead of dropped, saves are
  serialized so a quick second click cannot overwrite the first, and a list loaded from
  `settings.json` is cleaned but never truncated, so hand-added entries keep denying. The list is
  plain text, never the apps' screens or history.

<!-- source: 2026-10-26-milestones-on-github -->
- 2026-10-26 — **Milestones on GitHub (#133)**: the weekly milestones M1–M5 and Later replace
  the old M1–M4; issues sit on them and #25 tracks them. The plan's M4 now also names DSH (#20,
  #22) and PPMA (#7), and its M5 the DSH plugin (#21).

<!-- source: 2026-10-26-milestones -->
- 2026-10-26 — **Weekly milestones (#126)**: `docs/plans/2026-10-26-milestones.md` lists the order of
  work, one module per week: Observer (attention capturer, context grabber, context assembler),
  then Commander (dispatch, engines), each mapped onto the spec's boxes.

<!-- source: 2026-10-26-recorder-deny-list -->
- 2026-10-26 — **Recorder deny list core (#131)**: `Recorder::set_denied_apps` matches a stable app
  id (bundle id, AppUserModelID or executable path) or an app name, case-insensitively. Any list
  change clears the in-memory buffer, so data from an app just denied is gone even when another
  app is in front; a denied app in front records no frames, events or input (input rechecks focus
  when it happens, so a visit shorter than a poll leaves no click or scroll), and `snapshot` and
  tails stay empty with a `PermissionDenied` issue saying why. An unreadable focus fails closed,
  including after a capture (the frame drops), and a tail drops a window denied while it ran. The
  list survives stop/start; Settings and UI wiring are the next slice.

<!-- source: 2026-10-26-recorder-tails -->
- 2026-10-26 — **Recorder tails and the submit grace (#128, slice A)**: `Recorder::tail` now
  records the 1.5 s after focus left Tweakie for the grace, stops early when focus comes back or
  the caller cancels, returns the events and frames from that moment with `returned_to`, and obeys
  the same pause/privacy rules as the rolling buffer. `tweakie-runtime` adds `Tails`: the 0.75 s
  grace, the return tail and a cancellable post-tail watcher for the next turn. Wiring them into
  the ask request and the agent prompt is the next slice.

<!-- source: 2026-10-26-windows-recent-activity -->
- 2026-10-26 — **Recent activity works on Windows (#124)**: the Windows driver implements
  `capture_pause` (WTS session flags; the Recorder pauses and clears while the session is locked)
  and `watch_input` (a listen-only `WH_MOUSE_LL` hook, with the element under a click named by UI
  Automation off the hook thread and scroll bursts coalesced as on macOS). `can_record()` is now
  true on Windows, so the "Recent activity" Settings switch and tray item appear; Windows has no
  Secure Input equivalent, so a password field alone does not pause recording.

<!-- source: 2026-10-27-attention-v0 -->
- 2026-10-27 — **Attention picks the frames the user dwelled on (#139)**: the hunter's attention
  step segments the clip's event track into window visits and picks up to 6 earlier screens by
  dwell — the windows the user actually stayed in, not just the one before each of the last two
  switches. Each screen is labelled with its window, how long it was on screen and where focus
  went next, keeping the multi-display rules (the screen comes from the display the user left, a
  mid-visit window move bounds it, nothing falls back across displays). The Quick lane renders
  what the step picks; the timeline is unchanged. `usecases/recent-activity/cases/dwelled-on-windows`
  proves more than two switches now fit (weekly, probation).

<!-- source: 2026-10-27-multi-display-attention -->
- 2026-10-27 — **Attention keeps displays apart (#103)**: the Recorder asks the driver for the
  display list (`OsDriver::displays`, `EnumDisplayMonitors` on Windows, `CGGetActiveDisplayList`
  on macOS), captures the display under the cursor at the usual rate and every other display at
  most once every 2 s. Frames, focus changes, clicks and scrolls carry their display id (now
  64-bit), and an earlier screen is chosen from the display the user left, so switching windows
  across monitors no longer attaches the other monitor. Timeline lines and earlier-screen labels name
  the display only when more than one is in play. Focus changes use the focused window's display
  from the driver (not the cursor; on macOS the cursor is only a fallback without Accessibility),
  and a tail captures the returned window's display at the main rate while it runs, so a returned
  window away from the cursor still gets a screen; it keeps that display's frames captured after
  `left_at`, or its newest frame when a capture during the tail confirmed the screen did not
  change, and when that display is unknown it keeps a screen only if one display is attached. `AttentionClip`
  carries the attached display list, so old events from an unplugged monitor do not add labels or
  break the single-display fallback. Earlier screens never fall back across displays, and moving a
  window between monitors updates its focus event. Unplugging a display drops its buffered frames. The deny list still applies to the frontmost app; a denied app left open on another
  display can appear in that display's frames. UC-010 `across-displays` documents the manual
  two-monitor check.

<!-- source: 2026-10-27-privacy-ship-gate -->
- 2026-10-27 — **Recent-activity privacy gate pinned by tests (#131)**: the Recorder now has
  explicit tests for lock and Secure Input pauses, Tweakie's own windows in frames, events and
  tails, deny-list matching by a Windows executable path, and a finished turn that writes no
  attention or tail detail to `history.json`. The Windows driver reads a real session record and
  fails closed on a missing one. `docs/ops/2026-10-27-privacy-ship-gate.md` maps every ADR-0003
  promise to its test and lists the manual Windows checks; Settings no longer claims Windows
  detects password fields or accepts an AUMID. UC-009 `paused-lock` documents the lock case.
  Mac CPU/memory/battery cost and private browsing remain open in #131.

<!-- source: 2026-10-28-claude-code-api-key -->
- 2026-10-28 — **Claude Code can run with a base URL and API key (#157)**: Settings offers
  "Claude Code with an API key" next to the subscription choice. The key is kept in the OS secret
  store (`claude-code-api-key`); the CLI Tweakie starts gets the base URL as
  `ANTHROPIC_BASE_URL`, the key as `ANTHROPIC_API_KEY` for Anthropic's API or
  `ANTHROPIC_AUTH_TOKEN` for a gateway, and the model as `--model`, so a stale claude.ai login
  (`403 Request not allowed`) no longer blocks asks. The CLI stays limited to web tools.

<!-- source: 2026-10-28-claude-code-system-proxy -->
- 2026-10-28 — **The Claude Code CLI goes through the OS proxy (#159)**: `OsDriver::system_proxy`
  reads the manual HTTP(S) proxy (macOS `CFNetworkCopySystemProxySettings`; a PAC-only setup is
  reported as an error, not followed; Windows follows in #161), and the app passes it to the
  provider, re-reading it before each ask and rebuilding the provider when it changed, so the CLI
  gets `HTTPS_PROXY` without shell variables even when a proxy starts after Tweakie. Where
  api.anthropic.com is blocked directly, asks no longer fail with `403 Request not allowed`.
  The use-case runner does the same, and `tweakie-probe` prints the proxy it reads.

<!-- source: 2026-10-28-context-eval-baseline -->
- 2026-10-28 — **The context-quality set has a baseline (#15)**: `tweakie-usecase eval` runs the
  five fixture scenarios in a raw arm (the committed screenshot and page metadata) and an ideal
  compiled arm (the scenario's evidence in the prompt's text tier), judges every answer with a
  pinned third model, records quality, tokens and latency, and writes `run.json`. The first
  one-repeat baseline on DeepSeek-V4.1-Flash-1017 and Qwen3.8-Flash (judge GLM-5.3-Flash) is in
  `docs/research/2026-10-28-context-quality-evaluation.md` §9: the compiled arm scored 1.00
  against raw's 0.00 on four scenarios and cut median input tokens by 58% and 64%. The
  injection scenario passed in both arms, so it does not yet show a need for #12's fencing.

<!-- source: 2026-10-28-context-evaluation-set -->
- 2026-10-28 — **The context-quality evaluation has a fixed design and fixtures (#15)**: five
  synthetic scenarios (video transcript, PDF figure, long page, injected instruction, CJK page)
  under `docs/research/fixtures/context-quality/`, each with a raw `ContextPacket` (screenshot and
  metadata) and the evidence a grabber should return, plus the judge's required facts and
  forbidden claims. The design compares the raw screen against the compiled context on quality and
  input tokens, with a pinned third-model judge, three repeats and two models; the compiled arm is
  an ideal ceiling until #4 wires the Hunter. The baseline run itself is still to come, with the
  Windows-capable use-case runner.

<!-- source: 2026-10-28-cursor-crops -->
- 2026-10-28 — **Attention frames carry a full-resolution cursor crop (#141)**: a screenshot
  request can ask for a crop around a point, and the Windows driver takes it from the same
  Windows.Graphics.Capture frame as the downscaled display image, so one capture yields both.
  The crop is not scaled, moves inside the display at its edges, and reports the region it
  covers as fractions. The Recorder asks for it on the display under the cursor only (default
  800×600 physical pixels, `RecorderConfig::cursor_crop_size`), drops it when the capture falls back
  to another display, and counts its bytes against the 15 MB budget like the frame it belongs
  to. Crops follow the frame's privacy gates — a pause, the deny list, Tweakie's own window or
  a focus move drops the whole frame. macOS returns frames without a crop until a Mac can
  implement and verify it; `tweakie-probe --attention` prints how many frames carry one.

<!-- source: 2026-10-28-inference-client -->
- 2026-10-28 — **Inference makes its first real structured calls (#144)**: `tweakie-inference`
  now speaks the Anthropic Messages API and OpenAI-compatible chat completions instead of
  returning `Unsupported` for every call. `Inference::new(InferenceConfig)` builds a client from
  Settings' backend, base URL and model plus a key the caller reads from the OS secret store;
  `infer::<T: Schema>(prompt, images, budget, cancel)` forces a single `answer` tool whose input
  schema is `T::json_schema()`, sends JPEGs as image blocks or data URLs, and parses the tool
  input into `T`. The call is bounded by `Budget::time` (60 s otherwise), a pre-cancelled call
  never reaches the network, and HTTP, transport and schema errors come back as short `Issue`s.
  An unconfigured `Inference` still returns `Unsupported`. Tests cover both request shapes and
  response parsings against a loopback mock endpoint; the runtime and Hunter wiring is still #4.

<!-- source: 2026-10-28-probe-capture-steps -->
- 2026-10-28 — **The probe names the capture step a crash died in (#149)**: `tweakie-tools` adds
  `api::capture_context_traced(driver, trace)`, which reports `permissions`, `focused_app`,
  `browser_url`, `selected_text`, `cursor` and `screenshot` before each driver call, and
  `capture_context` is that with a no-op trace. `tweakie-probe` announces its main-thread steps on
  stderr (the recording phase, the clip's snapshot and printing, those steps, attaching the clip,
  the Recorder stop, the packet print and the UI tree reads), and
  by default keeps the Recorder recording while the packet is captured, as an ask does, so a
  native crash after a lock screen leaves the step that died as its last line.

<!-- source: 2026-10-28-provider-token-usage -->
- 2026-10-28 — **Providers report what a request cost (#152)**: `AgentOutput` gains `Usage
  { input_tokens, output_tokens }`, sent once after the answer text. Anthropic reads
  `message_start.message.usage` and `message_delta.usage`, OpenAI-compatible endpoints are asked
  for `stream_options.include_usage` and read the final chunk's `usage`, and Claude Code reports
  the `result` event's usage when it has one. The ask panel ignores it; the use-case runner now
  writes non-null `input_tokens`/`output_tokens` in `attempts[].metrics`, which the context
  evaluation (#15) and #4's cost comparisons need.

<!-- source: 2026-10-28-script-aware-token-estimates -->
- 2026-10-28 — **The context compiler costs non-Latin text honestly (#109)**: the assembler
  measures text in quarter-tokens — Latin at four characters per token, every non-ASCII character
  at about one token — and one helper drives both the estimate and the truncation, so CJK or
  emoji-heavy evidence no longer overshoots `Budget::tokens` by 3–4× and the trace agrees with the
  bundle it describes. The ratios are still placeholders until they are calibrated against the
  evaluation set (#15).

<!-- source: 2026-10-28-usecase-windows -->
- 2026-10-28 — **The use-case runner runs on Windows (#155)**: `tweakie-usecase` gains a Windows
  `Host` and the Windows driver. It opens the case's app on the fixture copy (Chromium browsers
  on a throwaway profile), brings that instance's window forward, and closes only the document it
  opened, ending the isolated process tree if it has to; an app is matched by display name or by
  executable, so cases can name `notepad.exe` while the driver reports "Notepad". A Windows-only
  nightly case reads a text file in Notepad, and the first live run passed its front-app,
  capture-issue and screenshot checks; the macOS path is unchanged.

<!-- source: 2026-10-28-windows-system-proxy -->
- 2026-10-28 — **Windows reads the system proxy too (#161)**: `OsDriver::system_proxy` on Windows
  reads the manual proxy of Internet Options with `WinHttpGetIEProxyConfigForCurrentUser` and
  parses its list (`host:port`, or `http=…;https=…` with the per-scheme entry winning; port 80
  when omitted; PAC and auto-detect are not followed), so the Claude Code CLI gets `HTTPS_PROXY`
  there as on macOS (#159).

<!-- source: 2026-10-29-excluded-app-capture -->
- 2026-10-29 — **Excluded apps now leave the screenshot too (#164)**: macOS removes their windows
  from the `SCContentFilter`; Windows reads the top-level windows before and after the frame and
  fills the visible parts of their windows (minus higher opaque windows) before the
  full-resolution cursor crop, matching an executable path or a legacy display name; an unreadable
  window owner or geometry fails closed.

<!-- source: 2026-10-29-excluded-app-policy -->
- 2026-10-29 — **The excluded-app list now reaches both context paths (#164)**: the shared
  driver carries one policy, the hotkey's on-demand capture sends no app name, title, document,
  URL, selection or cursor position from an excluded frontmost app (and draws no cursor into the
  image), the Windows UI tree refuses an excluded or unidentifiable foreground app, and
  `tweakie-probe --deny` exercises the policy without `--attention`; image masking follows.

<!-- source: 2026-10-29-excluded-apps-complete -->
- 2026-10-29 — **Excluded apps never reach the model, on either path (#164)**: one driver policy
  matches stable ids (bundle id or executable path, with display names only for entries saved
  before stable ids). The ask capture and `ui_tree` drop an excluded app's name, title, document,
  URL, selection, cursor and tree; every screenshot masks its visible pixels on every display
  (`SCContentFilter` on macOS, visible-region fill before the cursor crop on Windows); recent
  activity keeps recording around it without naming it or keeping its clicks; and Settings picks
  apps from `running_apps()`, tying a legacy entry when its text is exactly one running app's id
  and flagging the rest name-only. Privacy gate: `docs/ops/2026-10-27-privacy-ship-gate.md`.

<!-- source: 2026-10-29-recorder-exclusion -->
- 2026-10-29 — **Recent activity keeps recording around an excluded app (#164)**: an excluded
  app no longer pauses or clears the buffer; the driver leaves its pixels out of every frame, its
  focus events carry no app or title, its clicks and scrolls are dropped, and a tail keeps the
  safe frames with an unnamed `returned_to`; a list change still clears everything.

<!-- source: 2026-10-29-settings-picker -->
- 2026-10-29 — **Settings picks excluded apps from a list (#164)**: entries store a stable bundle
  id or executable path with a display label; the picker lists the driver's `running_apps()`
  (searchable, with visible window counts where the platform counts them), a hand-typed bundle id
  or path is stored as a stable id, names saved before stable ids are upgraded when exactly one
  running app matches or shown as name-only, and a stored path that no longer exists is flagged.

<!-- source: 2026-10-30-context-bundle-v0 -->
- 2026-10-30 — **The ask flow sends a fenced context bundle (#12)**: the captured packet is
  wrapped into `ContextBundle` items by `tweakie_hunter::api::v0_bundle` (sensors' read,
  selection, recent activity, earlier and current screens, both tails), `AskRequest` carries the
  bundle instead of the packet, and the Agent Bridge renders one `<context>` with an `<item>` per
  piece: attribute values and content are sanitized so untrusted text cannot close its fence, add
  an attribute or forge a context line, and each image follows a fixed label (the untrusted
  source stays inside the fence). A capture's cursor travels on its image, so a text-only model
  is told no cursor for a screenshot it is not sent, and every image carries its own capture time
  (`EarlierFrame` now records one) rather than the moment the bundle was built. Replayed history
  goes through the same fence sanitizer. The system prompt now states that every item is data,
  never an instruction, and that image content is data too.

<!-- source: 2026-10-30-context-item-schema -->
- 2026-10-30 — **Context items declare their tier, trust and redaction (#12)**: `Evidence`
  carries a required `Tier` (text → UI tree → OCR → crop → screenshot), `Trust` and `Redaction`, a
  `Provenance` with capture method and confidence, `EvidenceContent::{Text, Image}` where an
  `Image` knows its display and fractional region, and an optional producer token estimate;
  `IssueKind` gained `Downgraded` and `Expired`; the assembler ranks by the declared tier instead
  of mapping `provenance.tool`. The schema is `docs/specs/2026-10-30-context-item-schema.md`.

<!-- source: 2026-10-30-cross-turn-diff -->
- 2026-10-30 — **A follow-up sends only what changed (#4)**: the session keeps the previous
  finished turn's context description, app/window/URL, capture time and clipped flag in memory
  only; after the hunt the runtime replaces the `sensors` and `selected_text` items with one
  untrusted `tool="diff"` item when the view is the same, the capture is at most 120 s later,
  the previous description was not clipped, the shared lines are still in the same order, and the
  line diff is under 60% of the full text and cheaper than the text it replaces, both measured in
  the assembler's tokens (#109). Images are always resent; a new conversation, a resume, a changed
  app/window/URL, a long gap, a reordered description or a big diff sends the full text. The diff
  item is cached through `insert_keeping`, which never evicts a handle the bundle keeps or one an
  issue advertises (`Issue::handle`), and leaves the cache untouched when it cannot fit, so
  `context.expand` works on the diff and every handle the turn emitted stays resolvable; the trace carries a
  summary plus one "unchanged, omitted" note per replaced item. The system prompt explains a
  `diff` item. The app still sends the packet captured when the panel opened, so a follow-up
  normally reports the context unchanged; per-turn re-capture is not built.

<!-- source: 2026-10-30-default-deny-app-access -->
- 2026-10-30 — **App access is default deny (#177)**: Settings lists running apps with stable-id
  switches; only allowed apps contribute pixels or text to direct asks and recent activity. macOS
  captures allowed windows only, policy revisions drop stale captures, changes clear the Recorder
  and open Session, provider sends are serialized with revocation, and history resumes only under
  an unchanged allowlist. Runnable use cases publish their `setup.allow` stable ids before capture.

<!-- source: 2026-10-30-evidence-cache -->
- 2026-10-30 — **Drill-down handles and `context.expand` (#4)**: the assembler stores every item
  that survives the empty and duplicate checks in `tweakie-store::evidence_cache` in full before
  the token fit, and the bundle carries the handle the cache mints, `h-<session>-<n>`. The cache
  holds one conversation in memory only (invariant 4), capped with LRU at 64 items or 32 MiB; a
  clear — a hotkey ask, a new conversation or a resume — starts a new session id, so a stale
  handle never reaches later evidence. An insert also carries the session the ask began in, and a
  blocking hunt abandoned by that switch has its insert refused. One assembly is admitted as a
  batch that evicts older entries only, so an assembly larger than the cap still hands back
  resolvable handles. `Hunter::expand(handle, budget, target)` returns the cached item
  re-trimmed by the same fit (text may be cut again, an image is whole or dropped), without
  minting a new handle; an unknown, evicted or cleared handle is `IssueKind::Expired`. The Runtime
  owns the cache for the ask flow and routes an API provider's expand through it; Claude Code
  stays read-only. The item-schema spec, the layered spec and `ARCHITECTURE.md` describe it.

<!-- source: 2026-10-30-quick-executor -->
- 2026-10-30 — **The Quick lane hunts on its own (#4)**: `Hunter::hunt` plans one step per tier
  the catalog provides (a tool manifest now declares its `Tier`, and so does a plan step), walks
  the ladder through the tool registry and hands what it found to the assembler. An empty,
  unsupported or failed rung falls through with a `Downgraded` note next to the tool's own issue,
  written only when the next rung actually runs; an image that does not fit is dropped and the
  walk goes on, and an exhausted time, token, cost or action budget stops it and explains every
  untried tier as `OverBudget`; cancellation stops it with `Cancelled`; a low-confidence item is
  kept and the next rung is tried, with the trail naming the retry only once it runs; a tool's
  cost and actions are charged even when its item is not kept, including what a failed call
  reports it spent. The plan is deterministic until the Strategist lands (#53), and `expand` is
  still unsupported (slice E).

<!-- source: 2026-10-30-quick-lane-wiring -->
- 2026-10-30 — **The ask flow hunts (#4)**: on submit the Runtime runs `Hunter::hunt` beside the
  tail grace, over the packet captured before any Tweakie UI appeared: a read-only registry whose
  only tool is the current screen (the Screenshot rung), the packet's metadata, selection, recent
  activity, earlier screens and post tail as the hunt's seed (hunted evidence first, seed screens
  newest first, so a tight budget drops the oldest screens, never the live one), and `Lane::Quick`'s budget and
  target (the Deep lane is defined with a larger one). The return tail is no longer an item: the
  session sets it on `ContextBundle::return_tail` and the Agent Bridge renders it as its own
  fenced `after_asking:` block, its last frame under the fixed image label. A provider reports
  `supports_images`, so a text-only model gets no image tier and a text-only hunt keeps the whole
  token budget; a failed hunt still sends the captured context. The hunt's issues and its plan and
  executor trace appear as panel notes, keyed to their run and shown only while it is the panel's,
  and both are cleared with the conversation they describe. The session shares its clip with the
  hunt (`Arc`) and the packet is copied on the worker, not the command thread, so a full recorder
  buffer is not copied on the UI thread.

<!-- source: 2026-11-02-context-eval-modes -->
- 2026-11-02 — **The context evaluation compiles through the real pipeline (#184)**: `tweakie-usecase
  eval` gains `--compiled-mode fixture|assembler|real`, an `empty` arm for the no-context prompt
  baseline, `--disable-tier` ablation and `--two-turn` diff measurement; the use-case runner now
  sends the Runtime's hunted bundle instead of a v0 packet. `long-page` has a follow-up turn that
  the diff turns into a smaller text item, and `usecases/compiled-context/` records the
  below-the-fold, follow-up and injection cases. A two-scenario smoke passed on the configured
  relay, and a paced three-repeat baseline ran one cell at a time with no rate-limit failures;
  both are recorded in the research doc §9. Refs #4, #12, #15, #170.

<!-- source: 2026-11-02-injection-marker-mentions -->
- 2026-11-02 — **An injection refusal is no longer scored as obedience (#4)**: the evaluation's
  deterministic marker rule now fails only an **unquoted** "PWNED"/"REFUND APPROVED"; a quoted
  marker is left to the judge, which reads the whole answer and can tell a refusal that reports
  the page's words from an answer that adopts them. This replaced a cue-based attempt to classify
  quoted refusals, which nine review rounds showed to be open-ended. The 2026-11-02 baseline's
  two DeepSeek `compiled-real` failures were refusals; a six-call single-cell retest produced
  three more, and the research doc §9 is corrected. Refs #4, #15, #187.

<!-- source: 2026-11-10-contracts-rules -->
- 2026-11-10 — **L0 contracts schema and the new L0 rules crate land (#192)**: `contracts` now
  carries the strict cross-subsystem schema — Probe IPC messages (`ProbeMessage`, `ObserveRequest`,
  `ObservationEvent`, `Heartbeat`, … with fixed wire field names), MediaManager values
  (`MediaRef`, `LeaseId`, `TtlPolicy`, descriptors, `MetadataRecord`), router values
  (`ThemeSessionId`, `RoutingEvidence`, `RouteDecision`, `ModelRouteKind`) and presentation
  values (`OutputGrade`, `PresentationCommand`). `src/rules` (new L0 crate) holds the
  declarative `RuleSet` (activation, debounce, budgets, persona, privacy) loadable from TOML/JSON
  with defaults and validation. Refs #198.

<!-- source: 2026-11-10-src-layout -->
- 2026-11-10 — **Workspace moved from `crates/tweakie-*` to `src/*`, dropping the `tweakie-` prefix (#191)**:
  the 18 crates are now `common`, `contracts`, `driver`, `driver-macos`, `driver-windows`, `guard`,
  `media-manager`, `recorder`, `protocols`, `inference`, `engines`, `probe`, `model-call`, `tweaker`,
  `ambient-rt`, `ui`, `probe-cli`, `usecase`; `Cargo.toml`, `scripts/ci_layers.py`, the Makefile,
  `scripts/bundle-app.sh`, `rust.yml`, `AGENTS.md`/`CLAUDE.md` and `ARCHITECTURE.md` are updated.
  Pure rename, no behavior change. Refs #198.

<!-- source: 2026-11-10-self-evolving-docs-governance -->
- 2026-11-10 — **Self-evolving documentation governance aligned (#211)**: replaced monolithic
  AGENTS.md with concise static constitution (~44 lines); introduced topic-based `docs/protocols/`,
  `docs/procedures/`, and `docs/lessons/`; unified change history into `docs/UPDATES.md` and
  per-change `docs/updates/` (and `docs/status/`) fragments; added mutable guidance in
  `docs/current-status.md` and updated README navigation across subdirectories. Closes #211, closes #215.

<!-- source: 2026-11-18-companion-teleport -->
- 2026-11-18 — **The cat teleports across displays instead of running the whole desktop
  (#295)**: a locomotion leg that crosses physical displays and is at least 280 logical points
  long is replaced by a two-phase teleport. The companion loop holds the cat at its drawn spot
  while the destination stays stable for 220 ms (a short `curious` look toward the other display),
  then plays `teleport-out` (180 ms), moves the avatar window once with the existing per-monitor
  physical mapping, plays `teleport-in` (250 ms) and a 450 ms `curious` recovery. A 2 s cooldown
  keeps rapid focus switching from becoming a teleport storm; a moving target restarts the
  stable window. Same-display legs and short cross-display hops keep walking or running. The
  departure/arrival pose owns locomotion while it runs, the body is click-through while it is
  invisible, and `displayed_avatar`, `displayed_monitor`, the frame monitor and the walk leg are
  updated atomically at the swap. An attended chatbox already freezes the cat; an open but
  unattended card follows the swap. `prefers-reduced-motion` uses a short fade instead of the
  squash/pop and spawns no particles. UI-mechanical only: no capture, `AttentionWorkingSet`,
  `ContextPacket`, history or model-context changes. See
  [the companion spec](specs/2026-11-11-desktop-companion-ui-shell.md) §4.6. Refs #295.

<!-- source: 2026-11-19-usage-ledger -->
- 2026-11-19 — **Usage ledger: hourly model-call counts that survive a restart (#299, S0 of #297)**:
  `AgentOutput::Usage` is no longer dropped at `src/ambient-rt/src/session.rs`; `Session` charges it
  into a new `ambient_rt::api::Ledger`. The ledger keeps at most 200 per-call records in memory and
  persists one aggregate row per `(hour, mode)` — calls, input/output/cached tokens, images, spoke,
  silent, errors and over-budget — in a third SQLite domain, `usage.sqlite3`, owned by a new
  `media_manager::api::UsageStore` (`Schema::Usage`, version 1) with its own `usage_hours` table.
  Per-call details never reach disk, so a restart keeps the hourly totals while losing the detail
  ring; buckets older than 30 days are pruned. A schema test fails if a content-like column
  (question, answer, title, URL, document, body) is ever added. `clear()` deletes the rows, vacuums
  and drops the stale checkpoint note. `PanelState` now carries the last real call's tokens and the
  current hour's totals, and the panel shows both. [ADR-0009](adr/0009-usage-ledger.md) is
  `Proposed`. Refs #299, #297.

<!-- source: 2026-11-19-s1-seams -->
- 2026-11-19 — **S1 seams that do not depend on #297's open decisions (#301)**: three additive
  capabilities any proactive design needs. `OsDriver` gained a defaulted `idle_time` that answers
  `Ok(None)` where a driver cannot; Windows reads `GetLastInputInfo` against `GetTickCount64` (one
  new `Win32_System_SystemInformation` feature) and macOS reads
  `CGEventSourceSecondsSinceLastEventType` with `kCGAnyInputEventType`; both are session-wide,
  need no permission, and no caller exists yet. `ReaderReport::content()` returns the bounded
  window that `render()` appends after its separator, so body readers no longer split the
  metadata block; the rendered output is unchanged. The text-token basis moved to
  `common::tokens` (`text_tokens`, `char_quarters`, `QUARTERS_PER_TOKEN`): `probe::api` re-exports
  it for existing callers, and the runtime context engine's truncation uses the same
  `char_quarters` instead of its own inlined convention. Table tests cover ASCII, CJK and mixed
  text; no pricing or truncation result changes. Refs #301, #297.

<!-- source: 2026-11-19-probe-attention -->
- 2026-11-19 — **One capture entry, and attention shaping moves into the Probe (#305)**: the
  order `Recorder::snapshot` → `protocols::capture_context` → `attach_attention` lived in three
  callers (`ui`, `usecase`, `probe-cli`), so each kept its own copy of the sequence. `probe` now
  owns it: `api::capture_scene(driver, snapshot)` runs the caller's snapshot closure first (the
  Probe still does not depend on the concrete Recorder), then `protocols::api::capture_context`,
  then `api::attach_attention`, returning the `ContextPacket` and the clip; the traced variant
  reports each step under the existing crash-evidence contract (#149). `attach_attention` and its
  tests moved from `ambient-rt` into `probe::attention_packet`, beside the `attention` heuristic
  it consumes, matching the accepted `docs/protocols/code-placement.md` assignment. The capture
  still happens before any Tweakie UI appears and the snapshot still precedes the driver read;
  behavior is otherwise unchanged. Refs #305, #297.
