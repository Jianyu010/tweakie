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

The product idea and roadmap are `docs/idea.md`. The code on `main` is a v0 scaffold: one agent at
a time, chosen in Settings, and screenshots plus basic metadata for context. The YouTube and PDF
adapters, the ambient timeline and async jobs described in `docs/idea.md` are planned, not built.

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
   `Agent/AnthropicProvider.swift`, `README.md`.)
4. **Screenshots are never saved in history.** Only the question, the answer and a text description
   of the context are kept. (`Agent/Conversation.swift`, `README.md`.)
5. **Capture stays on the device**, and a screenshot never includes Tweakie's own windows.
   (`docs/idea.md` principle 4; `Sources/TweakieCore/Context/ContextCapture.swift`.)
6. **Capture on demand, before any Tweakie UI appears**, so the frontmost app is still the one the
   user was looking at. (`Sources/TweakieCore/Context/ContextCapture.swift`.)
7. **The Claude Code provider is read-only**: only `WebSearch`/`WebFetch`, no file or command
   tools, no user settings, no session persistence. (`Agent/ClaudeCodeProvider.swift`.)
8. **A missing permission degrades, never fails.** Capture records the reason in
   `ContextPacket.captureIssues` and continues. (`Support/Permissions.swift`,
   `Context/ContextCapture.swift`.)
9. **macOS 14+ and full Xcode.** SwiftUI macros need full Xcode, not just the Command Line Tools.
   (`Package.swift`; `README.md`; `scripts/bundle.sh`.)

## 5. Repo map

```
AGENTS.md            this file (CLAUDE.md is a byte-identical copy)
ARCHITECTURE.md      the components and the ask flow, as built today
Makefile             make check = exactly what CI runs
Package.swift        Swift package: TweakieCore, Tweakie, TweakieCoreTests (macOS 14+)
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
docs/
  idea.md            product idea and roadmap
  adr/               decision records — index in adr/README.md
  specs/ plans/      design specs and implementation plans
  status/            one-file status entries; status-log.md is the folded history
  ops/               runbooks and operational notes
scripts/             bundle.sh; ci_autolabel.py, ci_hygiene.py, sync-labels.sh and their tests
.github/             workflows/ (ci, hygiene, label-lint, auto-label), PR template, dependabot
```

## 6. Working on the app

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

## 7. Tests

- `swift test` on a Mac (Swift Testing: `@Test`, `#expect`). The live tests need `TWEAKIE_LIVE=1`
  and a logged-in Claude Code CLI: `TWEAKIE_LIVE=1 swift test --filter ClaudeCodeLiveTests`
  (`README.md`).
- `python3 -m pytest -q scripts/tests` for the CI helper scripts (Linux, no Swift).
- A bug fix starts with a failing test.

## 8. Dev workflow

```bash
make check        # the full gate, exactly what CI runs (Linux; the scripts tests, layer check)
make scripts-test # pytest for scripts/
make layers       # Rust crates depend only downward (scripts/ci_layers.py, #53)
make swift        # swift build && swift test (Mac only)
make check-mac    # check + swift (Mac only; run before opening a PR)
make bundle       # ./scripts/bundle.sh -> build/Tweakie.app
make hygiene      # PR rules for the current branch's PR (needs gh)
```

`make check` passes on the Linux runner; Swift is checked by `make check-mac` on a Mac (ADR-0001).

## 9. CI — what runs and how to fix a failure

Workflows run on self-hosted runners on hp-laptop (GitHub hosted runners are billing-blocked):
`tweakie-gate` runs PR code (`ci.yml`, `rust.yml`, `hygiene.yml`, the label bots), and the trusted
`tweakie-merge` runners run only the gate and merger (`gate.yml`, `gate-queue.yml`), which hold
write tokens and never run PR code (ADR-0002), and the `opencode-review` runner runs PPMA's
tool-less OpenCode reviewer on a PR's diff (ADR-0005). None has a Swift toolchain or Windows, so
platform evidence comes from the author (§10, ADR-0005).

- `ci.yml` — on PRs (drafts skipped) and pushes to `main`, one `check` job running `make check`.
- `hygiene.yml` — PR rules (`scripts/ci_hygiene.py`): a linked issue and a Conventional Commit
  title. Reproduce locally with `make hygiene`.
- `label-lint.yml` — issue labels must meet `LABELING.md` (>=1 `type/*` and `source/*`, exactly
  one `priority/*`); a violation adds `status/triage`.
- `auto-label.yml` — labels a new issue with the model gateway; repository variable
  `AUTOLABEL_MODE=off` disables it.
- `gate.yml` — `pull_request_target`, one `guard` job running `main`'s `scripts/ci_gate.py`: it
  posts the `merge-gate` commit status pending on a new PR, on new commits and on a base change,
  and re-judges the automatic route on a draft conversion, a ready-for-review or a `pr/hold`
  change. A maintainer's `ready` label turns the gate green without the AI review when tier 1
  passed; any new push or edit removes it (ADR-0005). No PR code runs here (ADR-0002).
- `opencode-review.yml` — the AI review of one PR head, dispatched on `main` by the gate once tier
  1 passed on a member's PR (never on drafts, red PRs, or PRs changing only `docs/` outside
  `docs/adr/`). It posts a COMMENT review with a verdict and numbered findings (ADR-0005).
- `gate-queue.yml` — the `revoke`, `auto` and `merge` jobs that follow a tier-1 run, plus a
  15-minute sweep and a dispatch from `main`. `revoke` fails `merge-gate` after a tier-1 run ends
  without success; `auto` posts success when every required tier-1 check (`check,hygiene`) passed
  on the head, the OpenCode review of the head is clean and each finding it left open is
  answered, the PR is not a draft, has no `pr/hold`, does not conflict and no other open PR shares
  its head; when only the review is missing it dispatches it, and the sweep re-runs a review run
  that left none (at most 3 attempts); `merge` (`scripts/ci_merge.py`) merges every eligible green PR, oldest first,
  pinned to its head. It merges with `TWEAKIE_MERGE_TOKEN` when that secret is set, else the
  workflow token. Either merges PRs that change `.github/workflows/` (#42 was merged with the
  workflow token), but a merge with the workflow token starts no push workflows, so without the
  secret `main` gets no CI run for the merges the bot makes (#48). The
  repository variable `MERGER=dry-run` makes it only print its steps.

| Step | Fails when | Fix |
|---|---|---|
| `make check` | `scripts/tests` fails | fix the script or the test |
| `make layers` | a crate depends on one beside or above it, or has no layer | depend downward; place a new crate in `LAYERS` |
| hygiene: issue link | the PR body has no `Closes #n` | edit the PR body |
| hygiene: title | the title is not a Conventional Commit | edit the title |
| label lint | a required label axis is missing | add the label |
| merge-gate pending | a required check has not passed, the PR is a draft, has `pr/hold`, conflicts, or shares its head | fix or wait; a `pr/hold` label stops the merger |
| merge-gate pending: AI review | no review of the head yet, blocking findings, or unanswered findings | wait for the review; push a fix; answer each finding (`F2: <fix or reason>` or resolve its thread); a stuck reviewer → a maintainer adds `ready` |
| merge-gate failure | a tier-1 run on the head ended without success | push a fix; the next run resets it |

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

## 12. Open questions — ask, don't guess

The target architecture and component boundaries (issue #27) · `area/*` label values (none defined
yet, #27) · the YouTube and PDF adapters, the ambient timeline and jobs in `docs/idea.md` · how
much to capture and retain · Windows support · the name check.

## 13. Labels

The labeling standard in [`LABELING.md`](LABELING.md) is binding for every agent and human. It
drives `label-lint.yml` and `auto-label.yml`; the manifest there is the source of truth
(`scripts/sync-labels.sh` syncs it to GitHub). File every issue with `type/*`, `source/*` and
`priority/*`; do not invent labels outside the standard's axes.
