# AGENTS.md — Tweakie

Canonical guide for every agent (Claude Code, Codex, opencode, …) and human working in this repo.
`CLAUDE.md` is a byte-identical copy of this file (`cp AGENTS.md CLAUDE.md`). Keep this file short
and current; put depth in `docs/`.

## 1. What this repo is

**Tweakie** — a macOS menu-bar app that turns anything on your screen into context for your agent.
Press a global hotkey anywhere and ask a question; Tweakie captures what you were looking at (the
frontmost app, window title, browser URL, selected text, cursor position and a screenshot) and
streams an answer from the connected agent in a floating panel. Tweakie owns context; agent
providers own the thinking (`Sources/TweakieCore/Agent/AgentProvider.swift`).

The product idea and roadmap are `docs/idea.md`. Two codebases live here:

- **The Swift app** (`Sources/`, macOS only): the v0 that users run today. One agent at a time,
  chosen in Settings, and screenshots plus basic metadata for context.
- **The Rust workspace** (`crates/`, macOS and Windows): the cross-platform core and a Tauri app
  (`tweakie-app`) that replaces the Swift app once it reaches parity. It follows the layered
  architecture of `docs/specs/2026-10-22-layered-architecture.md` (§6.2 below): the ask flow works
  end to end, and the Hunter, Tweaker, Guard, Recorder, inference and engines exist as facades
  that are not built yet.

The YouTube and PDF adapters, the ambient timeline and async jobs described in `docs/idea.md` are
planned, not built.

This repo also carries the CI and labeling helper scripts under `scripts/`, adapted from the PPMA
repo.

## 2. Status (keep updated)

Every change worth knowing gets a status entry: a new file `docs/status/YYYY-MM-DD-<slug>.md`
holding one bullet, `- YYYY-MM-DD — **What is now true (#n)**: …` (how:
`docs/status/README.md`).
Never edit this list by hand: one file per entry means parallel PRs never edit the same lines.
There is no nightly bot yet, so entries are folded into the list below and moved to
`docs/status-log.md` by hand. Each entry describes what was true on its date; `ARCHITECTURE.md`,
the ADRs and the specs say what is true now.

- 2026-10-21 — **Repo skeleton added (#29)**: AGENTS.md (+ CLAUDE.md), ARCHITECTURE.md, a Makefile
  and `make check` in CI, a ported `scripts/ci_hygiene.py`, the PR template, dependabot,
  `.editorconfig`, the ADR/status/specs/plans/ops docs, and CI and hygiene workflows on the
  `tweakie-gate` runner.

## 3. Read before working

| Task | Read |
|---|---|
| Anything | this file, `ARCHITECTURE.md` |
| Rust code (`crates/`) | §6.2 below, `ARCHITECTURE.md` §7, `docs/specs/2026-10-22-layered-architecture.md` |
| A platform driver | `docs/windows-driver.md` |
| Product intent ("why") | `docs/idea.md` |
| A decision | `docs/adr/` (index in `adr/README.md`), `docs/adr/template.md` |
| Labels | `LABELING.md`, §13 below |
| CI, tooling | §8–§9 below |

If a path or command in this file does not exist yet, it is **planned**. Do not invent it silently:
create it as specified here, or ask.

## 4. Invariants — never violate

If a task seems to require breaking one, **stop and ask**, or propose a superseding ADR. Each rule
below is visible in the file named with it.

1. **TweakieCore has no UI and is unit-tested.** The app target is the only UI. (`Package.swift`;
   `README.md`.)
2. **Tweakie owns context; providers own the thinking.** A provider answers a question given a
   `ContextPacket`; it never captures context itself (`Agent/AgentProvider.swift`).
3. **API keys live in the Keychain**, never in a file or the repo. (`Support/Keychain.swift`,
   `Agent/AnthropicProvider.swift`, `README.md`; in Rust, the driver's secret storage:
   `OsDriver::secret_get`, `tweakie-driver-macos/src/keychain.rs`.)
4. **Screenshots are never saved in history.** Only the question, the answer and a text description
   of the context are kept. (`Agent/Conversation.swift`, `README.md`;
   `tweakie-store/src/history.rs`.)
5. **Capture stays on the device**, and a screenshot never includes Tweakie's own windows.
   (`docs/idea.md` principle 4; `Sources/TweakieCore/Context/ContextCapture.swift`.)
6. **Attention up to the hotkey is captured before any Tweakie UI appears**, so the frontmost app
   is still the one the user was looking at: from the in-memory rolling buffer when the user has it
   on (ADR-0003), else on demand. A short tail after the question is submitted may be added, never
   including Tweakie's windows. The buffer and its tails are never written to disk.
   (`Sources/TweakieCore/Context/ContextCapture.swift`; `ask` in `tweakie-app/src/main.rs`;
   `tweakie-recorder/src/api.rs`.)
7. **The Claude Code provider is read-only**: only `WebSearch`/`WebFetch`, no file or command
   tools, no user settings, no session persistence. (`Agent/ClaudeCodeProvider.swift`;
   `tweakie-agent-bridge/src/backends/claude_code.rs`.)
8. **A missing permission degrades, never fails.** Capture records the reason in
   `ContextPacket.captureIssues` and continues. (`Support/Permissions.swift`,
   `Context/ContextCapture.swift`; `tweakie-tools/src/sensors.rs`.)
9. **macOS 14+ and full Xcode.** SwiftUI macros need full Xcode, not just the Command Line Tools.
   (`Package.swift`; `README.md`; `scripts/bundle.sh`.)

## 5. Repo map

```
AGENTS.md            this file (CLAUDE.md is a byte-identical copy)
ARCHITECTURE.md      the components and the ask flow, as built today
Makefile             make check = exactly what CI runs
Package.swift        Swift package: TweakieCore, Tweakie, TweakieCoreTests (macOS 14+)
Cargo.toml           Rust workspace: members crates/*, shared versions and lints
LABELING.md          the binding issue/PR label standard
.editorconfig        editor defaults (4 spaces; 2 for yml/json/md/toml)
.gitignore           build output, Xcode derived data, Python caches
Sources/
  TweakieCore/       no UI, unit-testable
    Agent/           AgentProvider protocol; Claude Code and Anthropic providers; conversations
    Context/         ContextPacket + on-demand capture (AX, AppleScript, ScreenCaptureKit)
    Support/         Keychain, permissions
  Tweakie/           menu-bar app: hotkey, ask panel, settings
Tests/TweakieCoreTests/  Swift Testing tests for TweakieCore
crates/              Rust workspace, one crate per box of the layered design (§6.2):
  L0 tweakie-contracts (boundary types), tweakie-common (utilities)
  L1 tweakie-driver (+ -macos, -windows), tweakie-guard, tweakie-store
  L2 tweakie-recorder, tweakie-tools, tweakie-inference, tweakie-engines
  L3 tweakie-hunter, tweakie-agent-bridge, tweakie-tweaker
  L4 tweakie-runtime
  L5 tweakie-app (Tauri tray app, ui/), tweakie-probe (prints what the driver captures),
     tweakie-usecase (runs the use cases under usecases/)
docs/
  idea.md            product idea and roadmap
  adr/               decision records — index in adr/README.md
  specs/ plans/      design specs (the layered design: 2026-10-22-…) and implementation plans
  windows-driver.md  how to implement an OS driver
  status/            one-file status entries; status-log.md is the folded history
  ops/               runbooks and operational notes
usecases/            the end-to-end use cases, one directory per feature; README.md is the catalogue
scripts/             bundle.sh; ci_*.py (labels, hygiene, gate, merger, layers, use cases) and their tests
.github/             workflows/ (ci, rust, hygiene, gate, label bots), PR template, dependabot
```

## 6. Working on the code

### 6.1 The Swift app (`Sources/`)

- Swift 6 tools, language mode v5; macOS 14+; full Xcode required (`README.md`).
- `Sources/TweakieCore` is a plain target with no UI. Add context capture or provider code there
  and unit-test it. AppKit/SwiftUI and the panel live in `Sources/Tweakie`.
- Add a provider by implementing `AgentProvider`, then wire it into `AgentChoice.makeProvider()`
  and the Settings picker (`Sources/TweakieCore/Agent/AgentChoice.swift`,
  `Sources/Tweakie/SettingsView.swift`). Keep new tools read-only until acting is designed
  (`docs/idea.md` principle 5).
- Build and launch the bundle, not `swift run`: macOS ties privacy permissions to an app bundle
  and its signature. `./scripts/bundle.sh && open build/Tweakie.app` (`README.md`).
- Create a self-signed code-signing certificate named `Tweakie Dev` to keep permission grants
  across rebuilds; `bundle.sh` uses it and falls back to ad-hoc signing (`README.md`,
  `scripts/bundle.sh`).
- There is no Swift toolchain on the CI runner. Build and test on a Mac (§9).
- `xcode-select -p` must point at Xcode, not `/Library/Developer/CommandLineTools`: with the CLT,
  `make swift` fails on the SwiftUI macros. Without changing it, run
  `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer make check-mac`.

### 6.2 The Rust workspace (`crates/`)

The layout and its rules come from `docs/specs/2026-10-22-layered-architecture.md` (§2–§6, §9);
`ARCHITECTURE.md` §7 says what each crate holds today. `make check` enforces the first two rules.

- **Downward only.** Layers: L0 `contracts`, `common` · L1 `driver*`, `guard`, `store` · L2
  `recorder`, `tools`, `inference`, `engines` · L3 `hunter`, `agent-bridge`, `tweaker` · L4
  `runtime` · L5 `app`, `probe`, `mcp-server` (all prefixed `tweakie-`). A crate depends only on
  crates in lower layers, never on one beside or above it, in every dependency table (dev and build
  included). The only same-layer edges: `contracts` → `common`, `driver-*` → `driver`, `tool-*` →
  `tools`. `hunter` never depends on `engines`: hunting is read-only by construction.
  (`scripts/ci_layers.py`, `make layers`.)
- **One facade per component.** A crate in L1–L4 other than the driver crates has `pub mod api;`
  as the only public item of `src/lib.rs`; `api` re-exports what other crates may use, and
  everything else is private or `pub(crate)`. Callers import `tweakie_<crate>::api::…`.
  (`make layers`.)
- **Put code where it belongs.** A type that crosses crates goes in `tweakie-contracts`: a plain
  serde value, no logic. A domain-free utility goes in `tweakie-common`, and only once two crates
  need it. OS calls go through `OsDriver` (`tweakie-driver`, one implementation per platform,
  `docs/windows-driver.md`). Read-only context gathering is a hunt tool in `tweakie-tools`;
  anything that changes the user's screen is an engine in `tweakie-engines`, behind Guard
  (ADR-0004), never in `hunter` or `tools`. One-shot model calls go in `tweakie-inference`;
  talking to the agent backend goes in `tweakie-agent-bridge`; orchestration and the wiring of
  concrete types go in `tweakie-runtime`; UI goes only in `tweakie-app`.
- **Ports, not siblings.** An L3 component reaches L2 only through the traits in its `ports` module,
  which the runtime injects; it never names a concrete L2 type. Only `tweakie-runtime` and the app
  binary know concrete types. A component never calls a sibling: it returns a value or emits an
  event, and the runtime routes it.
- **Errors are notes.** Return what you have plus `tweakie_contracts::Issue`s; a hard failure is a
  bug. A method that is not built returns `Issue::unsupported("<crate>.<method>")`, never made-up
  data. Facade calls take a `Budget`, and a `Cancel` when they can run long.
- **Facades waiting to be built**: `guard`, `recorder`, `inference`, `engines`, `hunter`,
  `tweaker`. Build behind the facade. Changing a facade signature or a contract type changes a
  boundary: update the spec in the same PR.
- **A new crate**: `crates/tweakie-<name>`, a row in `[workspace.dependencies]` (`Cargo.toml`),
  its layer in `LAYERS` (`scripts/ci_layers.py`), an `api` facade if it is a component, and a row
  in `ARCHITECTURE.md` §7.
- Edition 2024, workspace lints, `-D warnings` in CI. Run the app with `cargo run -p tweakie-app`
  and check a driver with `cargo run -p tweakie-probe`. CI does not build `tweakie-app` for
  Linux or macOS (§9), so `make check-mac` (which runs `make rust`) on a Mac is the only full
  build.

## 7. Tests

- `swift test` on a Mac (Swift Testing: `@Test`, `#expect`). The live tests need `TWEAKIE_LIVE=1`
  and a logged-in Claude Code CLI: `TWEAKIE_LIVE=1 swift test --filter ClaudeCodeLiveTests`
  (`README.md`).
- `cargo test --workspace` for the Rust crates (in `make rust`); unit tests sit beside the code in
  `#[cfg(test)] mod tests`, and an L3 component is tested through fake ports. The live Claude Code
  test: `TWEAKIE_LIVE=1 cargo test -p tweakie-agent-bridge live`.
- `python3 -m pytest -q scripts/tests` for the CI helper scripts (Linux, no Swift).
- **Use cases** (`usecases/`, spec `docs/specs/2026-10-23-use-cases.md`): end-to-end runs of the
  real flow, nightly to biweekly. `make check` validates the tree (`scripts/ci_usecases.py`); a
  Mac runs them: `cargo run -p tweakie-usecase -- run --tier nightly`. A new feature adds or
  updates a case. #81 is the pinned pointer to the tree and never closes.
- A bug fix starts with a failing test.

## 8. Dev workflow

```bash
make check        # the full gate, exactly what CI runs (Linux; the scripts tests, layer check)
make scripts-test # pytest for scripts/
make layers       # Rust crates depend only downward; components are one `api` facade
make rust         # cargo fmt --check, clippy -D warnings, cargo test --workspace
make swift        # swift build && swift test (Mac only)
make check-mac    # check + rust + swift (Mac only; run before opening a PR)
make bundle       # ./scripts/bundle.sh -> build/Tweakie.app
make hygiene      # PR rules for the current branch's PR (needs gh)
```

`make check` passes on the Linux runner; Swift and the full Rust build are checked by
`make check-mac` on a Mac (ADR-0001).

## 9. CI — what runs and how to fix a failure

Workflows run on self-hosted runners on hp-laptop (GitHub hosted runners are billing-blocked):
`tweakie-gate` (`hp-laptop-tweakie-gate-1`..`-4`) runs PR code (`ci.yml`, `rust.yml`,
`hygiene.yml`), and the trusted `tweakie-merge` runners run only jobs that hold write tokens and
never run PR code: the gate and merger (`gate.yml`, `gate-queue.yml`, ADR-0002), the label
bots (`auto-label.yml`, `label-lint.yml`) and `protect-issues.yml`; the trusted `tweakie-tick`
runner runs only `gate-tick.yml`; and the `opencode-review` runner runs PPMA's tool-less OpenCode
reviewer on a PR's diff (ADR-0005). None has a Swift toolchain or Windows, so platform evidence
comes from the author (§10, ADR-0005).

- `ci.yml` — on PRs (drafts skipped) and pushes to `main`, one `check` job running `make check`
  (the scripts tests and the layer and facade check).
- `rust.yml` — on PRs (drafts skipped) and pushes that touch `Cargo.*` or `crates/**`:
  `cargo fmt --check`, clippy with `-D warnings` and `cargo test` on Linux (without `tweakie-app`,
  which needs GTK there), and clippy for the Windows and macOS targets (type-check only;
  `tweakie-app` only for Windows).
- `hygiene.yml` — PR rules (`scripts/ci_hygiene.py`): a linked issue, a Conventional Commit
  title, and no closing keyword on a protected issue (`.github/protected-issues.txt` on the base,
  e.g. #81; a PR's copy can only add to it, and a missing or broken list fails).
  Reproduce locally with `make hygiene`.
- `label-lint.yml` — issue labels must meet `LABELING.md` (>=1 `type/*` and `source/*`, exactly
  one `priority/*`); a violation adds `status/triage`.
- `auto-label.yml` — labels a new issue with the model gateway; repository variable
  `AUTOLABEL_MODE=off` disables it.
- `protect-issues.yml` — reopens a protected issue (`.github/protected-issues.txt` on `main`)
  that closes anyway, and comments on who or what closed it; a sweep, dispatched hourly by
  `gate-tick.yml`, catches closes that fire no event (one made with the workflow token).
- `gate.yml` — `pull_request_target`, one `guard` job running `main`'s `scripts/ci_gate.py`: it
  posts the `merge-gate` commit status pending on a new PR, on new commits and on a base change,
  and re-judges the automatic route on a draft conversion, a ready-for-review or a `pr/hold`
  change. A maintainer's `ready` label turns the gate green without the AI review when tier 1
  passed; any new push or edit removes it (ADR-0005). No PR code runs here (ADR-0002).
- `opencode-review.yml` — the AI review of one PR head, dispatched on `main` by the gate once tier
  1 passed on a member's PR (never on drafts, red PRs, or PRs changing only `docs/` outside
  `docs/adr/`). It posts a COMMENT review with a verdict and numbered findings (ADR-0005).
- `gate-queue.yml` — the `revoke`, `auto` and `merge` jobs that follow a tier-1 run, plus a
  15-minute sweep and a dispatch from `main` (with `pr`: that PR; without: the sweep). `revoke`
  fails `merge-gate` after a tier-1 run ends without success, unless a newer passing run of that
  workflow on the head replaced it; `auto` posts success when the latest run of each workflow of every
  required tier-1 check (`check,hygiene`) passed on the head, the OpenCode review of the head is
  clean and each finding it left open is
  answered, the PR is not a draft, has no `pr/hold`, does not conflict and no other open PR shares
  its head; when only the review is missing it dispatches it, and the sweep re-runs a review run
  that left none (at most 3 attempts); `merge` (`scripts/ci_merge.py`) merges every eligible
  green PR, oldest first, pinned to its head. It merges with `TWEAKIE_MERGE_TOKEN` when that
  secret is set, else the workflow token; it reads the `merge-gate` status and the check runs
  with the workflow token (`CHECKS_TOKEN`), so the merge token needs neither the Commit statuses
  nor the Checks permission (#112). A merge with the workflow token starts no push
  workflows, so without the secret `main` gets no CI run for the merges the bot makes (#48), and
  it cannot be counted on for a PR that changes `.github/workflows/`: it merged #42, but GitHub
  refused #66 (403, no `workflows` permission), so such a PR needs a `TWEAKIE_MERGE_TOKEN` with
  that permission. A refused merge is commented once and a person merges it while `merge-gate` is
  green (#98). The repository variable `MERGER=dry-run` makes it
  only print its steps.
- `gate-tick.yml` — dispatches the sweep (`gate-queue.yml` without `pr`) every 15 minutes from
  the `tweakie-tick` runner, because GitHub fires the `*/15` schedule only every few hours (#92).
  One run ticks for 4 hours, then dispatches its successor; an hourly schedule keeps a run waiting
  to take over a chain that dies. Two failed dispatches in a row turn the run red. Every fourth
  tick it also dispatches `protect-issues.yml`'s sweep (a failure there only warns). If PRs wait
  long for `merge-gate`, check that a `Gate tick` run is in progress and green.

| Step | Fails when | Fix |
|---|---|---|
| `make check` | `scripts/tests` fails | fix the script or the test |
| `make layers` | a crate depends on one beside or above it, or has no layer | depend downward; place a new crate in `LAYERS` |
| `make layers` (facade) | a component crate's `lib.rs` has a public item other than `pub mod api;` | make it private or `pub(crate)`; re-export from `api` |
| rust: fmt | code is not `rustfmt`-formatted | `cargo fmt --all` |
| rust: clippy | a warning on any target | fix it; `make rust` locally, `--target x86_64-pc-windows-msvc` for Windows |
| rust: test | a Rust test fails | fix it; `cargo test --workspace` |
| hygiene: issue link | the PR body has no `Closes #n` | edit the PR body |
| hygiene: title | the title is not a Conventional Commit | edit the title |
| hygiene: protected issue | the title or body says `Closes`/`Fixes`/`Resolves` (any form) on a protected issue such as #81, or links only protected issues, or drops one from the list | write `Refs #81` instead, and add `Closes #n` for the PR's own issue; to drop one on purpose, write `Unprotect #n` in the body |
| label lint | a required label axis is missing | add the label |
| merge-gate pending | a required check has not passed, the PR is a draft, has `pr/hold`, conflicts, or shares its head | fix or wait; a `pr/hold` label stops the merger |
| merge-gate pending: AI review | no review of the head yet, blocking findings, or unanswered findings | wait for the review; push a fix; answer each finding (`F2: <fix or reason>` or resolve its thread); a stuck reviewer → a maintainer adds `ready` |
| merge-gate failure | a tier-1 run on the head ended without success | push a fix, or fix the PR body for `hygiene`; the workflow's next run on the head replaces the failed one |
| merger: 403, no `workflows` permission | the PR changes `.github/workflows/` and the merger's token (`TWEAKIE_MERGE_TOKEN` if set, else the workflow token) lacks the `workflows` permission | a person merges it while `merge-gate` is green, or set `TWEAKIE_MERGE_TOKEN` to a token with the `workflows` permission |

## 10. Git, PRs, decisions

- Branch from `main`: `<type>/<short-desc>`.
- **Issue first, PR next.** New work starts as an issue; every PR links one (`Closes #n`).
- Conventional Commits: `type(scope): summary`, types `feat|fix|docs|refactor|test|ci|chore`.
- Small PRs, one concern each. Open as a draft; mark it ready for review only when it may merge,
  because a non-draft PR merges by itself once tier 1 and the AI review pass (ADR-0002, ADR-0005).
  Add the `pr/hold` label to stop the merger.
- Platform evidence before ready (ADR-0005): `make check-mac` on a Mac when the PR touches
  `Sources/`, `Tests/`, `Package.swift` or `crates/tweakie-driver-macos`; the `tweakie-probe` output
  from Windows in the PR body when it touches `crates/tweakie-driver-windows`; neither otherwise.
  Without the platform, say "not run" in the PR and ask a maintainer, who runs it or adds `ready`.
- `ready` is a maintainer's deliberate override of the AI review, never the default; agents never
  add it.
- A change that changes an invariant, a boundary or the stack gets an ADR in `docs/adr/`.
- A change worth knowing adds a status entry file in `docs/status/` (§2; never edit §2 by hand).

## 11. Glossary

| Term | Meaning |
|---|---|
| context packet | `ContextPacket`: what the user saw — app, title, URL, selection, cursor |
| capture issue | why context is missing (permission off, capture error); shown to the user |
| ask panel | the floating `NSPanel` (⌃⌥T) where the question is typed and the answer streams |
| agent provider | `AgentProvider`: an agent the user asks; Claude Code or the Anthropic API |
| agent output | one streamed item: `.text` (answer text) or `.status` (e.g. "Searching the web…") |
| conversation | the turns in the open panel; follow-ups are sent with the earlier turns |
| conversation turn | one finished exchange: question, answer, context description, time |
| conversation store | `history.json` under Application Support; newest first, capped at 100 |
| hotkey preset | the global shortcut choices; default ⌃⌥T |
| TweakieCore | the no-UI target: context capture, providers, support |
| bundle | `build/Tweakie.app`, built by `scripts/bundle.sh`; required for privacy permissions |
| layer | L0–L5 of the layered design; a crate depends only on lower layers |
| facade | a component crate's `api` module, its only public surface |
| port | a trait in an L3 component's `ports` module, through which the runtime injects L2 pieces |
| contract type | a boundary value in `tweakie-contracts` (`Issue`, `Budget`, `Evidence`, `ActionRequest`, …) |
| issue (Rust) | `tweakie_contracts::Issue`: why part of a result is missing; the Rust capture issue |
| Hunter / Tweaker | the L3 components that gather context (read-only) and act on screen (behind Guard) |

## 12. Open questions — ask, don't guess

Accepting ADR-0004, which changes invariant 7 · the spec's own open questions
(`docs/specs/2026-10-22-layered-architecture.md` §10) · `area/*` label values (none defined yet; #27
can take them from the component split) · the YouTube and PDF adapters, the ambient timeline and
jobs in `docs/idea.md` · how much to capture and retain · Windows support · the name check.

## 13. Labels

The labeling standard in [`LABELING.md`](LABELING.md) is binding for every agent and human. It
drives `label-lint.yml` and `auto-label.yml`; the manifest there is the source of truth
(`scripts/sync-labels.sh` syncs it to GitHub). File every issue with `type/*`, `source/*` and
`priority/*`; do not invent labels outside the standard's axes.
