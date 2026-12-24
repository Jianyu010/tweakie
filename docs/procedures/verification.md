# Verification, CI and PR workflow

This document details Tweakie's local verification commands, testing tiers, CI runner architecture,
automated merge gate, and PR hygiene standards.

## 1. Local development commands (`Makefile`)

All verification starts locally before opening or updating a pull request. The repository `Makefile`
provides standard targets matching CI execution:

```bash
make check        # Full Linux gate: scripts-test, layers, usecases (exactly what CI runs)
make scripts-test # Pytest for helper scripts under scripts/tests/
make layers       # Enforce downward crate dependencies and component api facades
make usecases     # Validate use-case directory tree and index integrity
make rust         # Format check, clippy (-D warnings), and cargo test across workspace
make check-mac    # Full gate + full Rust build with ui crate (macOS only; run before opening PR)
make bundle       # Build Tweakie.app via ./scripts/bundle-app.sh (requires Tauri CLI)
make hygiene      # Verify PR rules for the current branch's PR against GitHub
```

### Building and bundling
- **Application bundle**: Privacy permissions (Screen Recording, Accessibility) are tied by macOS
  to an application bundle and its code signature. Always run the bundled app rather than a bare
  binary when testing capture: `./scripts/bundle-app.sh --install` builds `Tweakie.app` with the
  Tauri CLI and installs it to `/Applications`.
- **Code signing**: Create a self-signed code-signing certificate named `Tweakie Dev` to maintain
  OS permission grants across rebuilds; `bundle-app.sh` detects it and falls back to ad-hoc signing
  if absent.

## 2. Testing tiers

1. **Unit tests**: Located beside code in `#[cfg(test)] mod tests`. Fast, hermetic, and executed via
   `cargo test --workspace` (or `make rust`).
2. **Fake ports in L3**: Layer 3 components (`probe`, `model-call`, `tweaker`) interact with lower
   layers strictly through abstract traits in their `ports` modules. Unit tests inject fake ports to
   simulate OS context or model responses without live calls or platform drivers.
3. **Live provider tests**: Provider integration tests that query live agent endpoints are skipped
   by default and require explicit authorization:
   ```bash
   TWEAKIE_LIVE=1 cargo test -p model-call live
   ```
4. **End-to-end use cases**: End-to-end scenarios under `usecases/` validate the real ask flow.
   Tree validity is checked by `make usecases` (`scripts/ci_usecases.py`). Scenarios run on macOS:
   ```bash
   cargo run -p usecase -- run --tier nightly
   ```
   Issue #81 is the pinned pointer to the use-case tree and never closes.
5. **Bug reproduction**: Every bug fix must start with a failing test demonstrating the defect.

## 3. CI architecture and runner separation

Tweakie runs CI workflows on GitHub-hosted runners (#640), except the two jobs that need the local
model gateway on `hp-laptop`. Untrusted PR code and trusted write operations are still strictly
partitioned:

- **GitHub-hosted `ubuntu-24.04`**: `ci.yml`, `hygiene.yml`, the Linux and macOS-target jobs of
  `rust.yml`, the gate jobs (`gate.yml`, `gate-queue.yml`, `gate-tick.yml`), the review's
  `wake-gate` job (`opencode-review.yml`), and the label and issue bots (`label-lint.yml`,
  `protect-issues.yml`). Each job starts on a fresh runner, so nothing is kept between jobs.
  `gate.yml`'s guard must be hosted: a public repository refuses `pull_request_target` workflows
  on self-hosted runners at startup (#622).
- **GitHub-hosted `windows-2025`**: the `windows` job of `rust.yml` links the Windows target
  natively (no cargo-xwin or SDK download).
- **`tweakie-merge` (self-hosted on hp-laptop)**: runs `auto-label.yml`, which calls the local
  model gateway. Never executes PR code.
- **`opencode-review` (self-hosted on hp-laptop)**: Runs PPMA's tool-less OpenCode reviewer for
  internal PRs and the strict-JSON fork review for external PRs (`opencode-review.yml`,
  [ADR-0005](../adr/0005-ai-review-gate.md)). Neither job checks out or executes PR code; the
  fork-review job runs main's `scripts/ci_fork_review.py` with inert JSON from the GitHub API,
  posts a digest-bound `Fork review #<pr>` status for a clean result, and uses its own
  repository-wide concurrency group so external reviews take at most 1 slot.

No runner builds `ui` for Linux or macOS or runs the Windows tests; platform evidence must be
provided by the author before merge.

## 4. CI workflows and merge-gate lifecycle

- **`ci.yml`**: Triggered on PRs (drafts skipped) and pushes to `main`. Executes `make check` (helper
  script tests, layer dependency rules, use-case tree validation).
- **`rust.yml`**: Triggered on PRs (drafts skipped) and pushes touching `Cargo.*` or `src/**`. Runs
  in parallel hosted jobs: `linux` (fmt, clippy and tests on Linux, skipping `ui`), `macos`
  (clippy for the macOS target), `windows-target` (clippy for the Windows target), `windows`
  (one native Windows build and test link, with a cargo cache), and `check` (the required
  check, green only when all four succeeded).
- **`hygiene.yml`**: Validates PR metadata (`scripts/ci_hygiene.py`): ensures a linked issue
  (`Closes #n`), a Conventional Commit title, and no closing keywords targeting protected issues
  (`.github/protected-issues.txt`, such as #81).
- **`label-lint.yml`**: Validates issue labels against [`LABELING.md`](../../LABELING.md).
- **`auto-label.yml`**: Automatically classifies new issues using the model gateway (disabled if
  `AUTOLABEL_MODE=off`).
- **`protect-issues.yml`**: Automatically reopens protected issues that are closed accidentally.
- **`gate.yml`**: Runs on `pull_request_target` via `scripts/ci_gate.py`; its single guard job runs
  on GitHub-hosted `ubuntu-24.04` (#622). Sets the `merge-gate` commit
  status to pending on new PRs, new commits, or base changes. Re-evaluates readiness on draft
  conversion, `pr/hold` changes or an `ai-review` label change. There is no override label: the gate
  turns green only through the automatic route (ADR-0015).
- **`opencode-review.yml`**: Dispatched by the gate once tier-1 checks pass on a trusted author's PR
  (`OWNER`, `MEMBER`, `COLLABORATOR`) (never on drafts, failed PRs, or a trusted author's PR that
  changes only record docs under `docs/updates/`, `docs/status/`, `docs/lessons/` or
  `docs/research/`, ADR-0014). Posts a review with findings. When the run ends, its `wake-gate` job
  dispatches `gate-queue.yml` for the PR on GitHub-hosted `ubuntu-24.04`; if GitHub leaves the
  dispatched run with no jobs, it dispatches again (#94, #622). For an external PR (author not
  `OWNER`/`MEMBER`/`COLLABORATOR`), the gate dispatches the `mode=fork` job automatically when the
  exact current head passes tier 1, is non-draft, has no `pr/hold`, no conflict, a unique head, base
  equal to current `main`, no CI-definition change, not record-docs-only, and a complete diff of
  1-25 files, <=1000 changed lines and a <45KB JSON request. The fork-review job runs main's
  `scripts/ci_fork_review.py`, calls the tool-less local model with that inert text, accepts only
  strict JSON (`{"findings":[...]}`, at most 2 items, each with P0/P1/P2 severity, changed file and
  <=400-character reason), and posts a bot `Fork review #<pr>` commit status whose description binds
  the scope digest, head, base and trusted review run id+attempt, with `target_url` the main review
  run. Only a clean result gets a success status; findings, invalid/truncated/empty output or a
  changed snapshot post a comment and leave the automatic route closed for that head. A
  collaborator (role `write`, `maintain` or `admin`) can add `ai-review` to request or force the
  internal OpenCode review by hand, outside the author quota; a label added by anyone else is
  removed (ADR-0015).
- **`gate-queue.yml`**:
  - `revoke`: Fails `merge-gate` if any tier-1 check fails.
  - `auto`: Marks `merge-gate` successful once all tier-1 checks (`check`, `hygiene`) pass on the head,
    the OpenCode review is clean and each finding is addressed (or the PR is a trusted author's
    record-docs-only change, ADR-0014), an outsider's PR has a valid clean fork review or a clean
    manual `ai-review` review, the PR is not draft, has no `pr/hold`, has no merge conflicts, and no
    other open PR shares its head. External PRs also get an entry check (at most 2 open PRs per
    author, drafts included; extra PRs are commented and closed), a CI-definition/workflow-tree
    check (changed CI paths or a differing `.github` tree comment `needs maintainer review` and keep
    the gate pending), budgeted automatic approval of the exact head's tier-1 workflow runs (8 heads
    per PR and per author in 7 days, 40 globally; never on CI-definition changes), and automatic
    fork-review dispatch (8 review runs per PR and per author in 7 days, 20 globally; one external
    slot). Trusted-author PRs take the unchanged internal path and read none of the external quotas,
    labels or digests.
  - `merge`: Merges eligible green PRs of trusted authors, oldest first, pinned to head
    (`scripts/ci_merge.py`), then eligible external narrow-docs PRs (whitelist `README.md`,
    `docs/README.md`, `docs/CONTRIBUTING.md`, `docs/CONTRIBUTING.zh-Hans.md`; <=6 files and <=200
    changed lines; add/modify regular non-executable files only; linked issue; current collaborator
    `pr/docs-approved` scope digest; clean fork-review status; CI, `.github` tree and merge-tree
    checks; `main` still at the audited base) with every fact rechecked before each merge. Other
    external PRs are merged by a person.
- **`gate-tick.yml`**: Dispatches the queue sweep every 15 minutes from a GitHub-hosted
  `ubuntu-24.04` job to compensate for GitHub Actions cron scheduling jitter.

## 5. Troubleshooting CI failures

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
| merge-gate pending: AI review | no review of the head yet, blocking findings, unanswered findings, or an outsider's PR without a clean fork review | wait for the review; push a fix; answer each finding (`F2: <fix or reason>` or resolve its thread); an outsider's PR → wait for the automatic fork review, fix findings and push, or a collaborator adds `ai-review`; a stuck reviewer → the sweep re-runs the run (up to 3 attempts), or push a new commit for a fresh head |
| external PR closed on open | the author already has 2 open external PRs (drafts included) | close another open external PR and reopen this one; the branch is preserved |
| external PR: `needs maintainer review` | changed `.github/`, a root `GNUmakefile`/`makefile`/`Makefile`, `scripts/ci_*.py`, `scripts/tests/`, `scripts/__init__.py`, a `conftest.py` or root/`scripts/` pytest config, or the merge workflow tree differs from base | a maintainer reviews it by hand and approves workflows manually if continuing |
| external PR: CI head or review budget | 7-day per-PR/per-author/global quota reached, or base is not current `main` | a maintainer approves workflows manually or pushes to refresh the base; a collaborator can add `ai-review` to review by hand |
| external docs scope label does not cover this revision | new push, base change, reopen, label removal, added by a non-collaborator, or digest mismatch | a collaborator reviews the current diff and re-adds `pr/docs-approved` |
| merge-gate failure | a tier-1 run on the head ended without success | push a fix, or fix the PR body for `hygiene`; the workflow's next run on the head replaces the failed one |
| merger: 403, no `workflows` permission | the PR changes `.github/workflows/` and the merger's token (`TWEAKIE_MERGE_TOKEN` if set, else the workflow token) lacks the `workflows` permission | a person merges it while `merge-gate` is green, or set `TWEAKIE_MERGE_TOKEN` to a token with the `workflows` permission |

## 6. Git, PR workflow, platform evidence and labeling

### Branching and commits
- Branch naming: `<type>/<short-desc>` off `main`.
- **Issue first**: Every PR must address an existing issue and state `Closes #n` in its description.
  Never close a protected issue (use `Refs #81` instead).
- **Conventional Commits**: Format commit titles and PR titles as `type(scope): summary`. Allowed
  types: `feat`, `fix`, `docs`, `refactor`, `test`, `ci`, `chore`.
- Open PRs as **draft** while work is in progress. Mark ready for review only when eligible for merge,
  as the auto-merger will merge a trusted author's green PR automatically. An outsider's PR is merged
  by a person once `merge-gate` is green, except narrow whitelisted docs with a collaborator's
  `pr/docs-approved` scope confirmation and a clean fork review, which follow internal PRs. Apply
  `pr/hold` to block automatic merging.

### Platform evidence before ready (ADR-0005)
Because CI runners are headless Linux machines, authors must supply platform verification evidence
in the PR description before marking it ready:
- Touch `src/driver-macos` or `src/ui`: run `make check-mac` on a Mac and include output.
- Touch `src/driver-windows`: run `probe-cli` on Windows and paste output into the PR description.
- Changes touching neither: state "Platform verification: not run" in the PR and ask a maintainer.

### Labeling standard ([`LABELING.md`](../../LABELING.md))
Every issue must have at least one `type/*`, at least one `source/*`, and exactly one `priority/*`.
Agents claiming an issue must assign it to themselves and add `status/claimed`. Agents must never
apply `ai-review`, `pr/docs-approved`, `pr/hold`, `blocker`, `agent/ok`, or `agent/human-only` without explicit maintainer instruction.
