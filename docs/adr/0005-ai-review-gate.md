# ADR-0005: The AI review gates the automatic merge

- Status: Accepted; amended by ADR-0006 (the macOS evidence paths are now
  `crates/tweakie-driver-macos` and `crates/tweakie-app`); amended by
  [ADR-0014](0014-gate-docs-exemption-trust.md) (proposed: the docs-only exemption covers only
  trusted authors and record docs); amended by
  [ADR-0015](0015-collaborator-ai-review-label.md) (proposed: `ready` is removed, a collaborator's
  `ai-review` label starts the review of an outsider's PR, and the merger leaves outsider PRs to a
  person); amended by the external PR governance policy (#642: automatic strict-JSON fork review
  for eligible external PRs and a narrow public-docs auto-merge route)
- Date: 2026-10-22
- Amends: ADR-0002 ("A merge gate and an automatic merger"): its port left out PPMA's AI review

## Context

ADR-0002 ported PPMA's merge gate without its AI review, so a non-draft PR whose `check` and
`hygiene` passed merged with no review at all. PR #63 (the Windows hotkey) merged that way with
zero reviews or comments (#64).

PPMA's OpenCode reviewer runs on hp-laptop and works for any repository, one runner per repo. Its
LLM gateway key has 10 parallel requests before 17:00, which PPMA already mostly uses. A host-wide
slot pool per install keeps the reviews under that limit; each install queues when its pool is
full. Reviews from Tweakie must not crowd out PPMA's.

Tweakie also builds for macOS and Windows, but its CI runner is Linux. Swift and the macOS driver
can only be built on a Mac (`make check-mac`), and Windows runtime behaviour only on Windows
(`tweakie-probe`, `docs/windows-driver.md`). Contributors rarely have both.

## Decision

1. **Merging needs a clean review of the head.** The automatic route (`scripts/ci_gate.py auto`)
   posts `merge-gate` success only when, beyond ADR-0002's conditions, the OpenCode review of the
   PR's head commit reports no blocking findings and every finding it left open was answered (a
   resolved thread, a thread reply, or a conversation comment `F2: <fix or reason>` from the PR's
   author or the repository owner). A review counts only when `github-actions[bot]` posted it
   with the head's marker while the successful `review` job of main's `opencode-review.yml` for
   that head was running.
   A missing, failed, timed-out or unreadable review keeps the gate **pending** (fail closed).
2. **The gate starts the review, after tier 1.** `opencode-review.yml` has no PR trigger. When tier
   1 passed and only the review is missing, `auto` dispatches it on `main`. The run-name
   `OpenCode review of #<pr> at <sha>` ties the run to the head. So drafts, red PRs and pushes
   that a newer push replaces spend no gateway slots. When a review run ends with no review (the
   gateway was busy), the 15-minute sweep re-runs it after 10 minutes, at most 3 attempts in all.
   When a review run ends, its `wake-gate` job dispatches `gate-queue.yml` for the PR (a run the
   gate dispatched starts no `workflow_run`, #94); the sweep is the fallback.
3. **Only members' PRs are reviewed automatically.** A PR whose author is not `OWNER`, `MEMBER` or
   `COLLABORATOR` is not dispatched until a collaborator adds the `ai-review` label; it is merged
   by a person, never by the automatic merger.
   *Amended by [ADR-0015](0015-collaborator-ai-review-label.md): this replaces waiting for a
   maintainer's review and `ready`; the label persists across commits.*
4. **Docs-only PRs skip the review.** A PR that changes only files under `docs/` outside
   `docs/adr/` needs no review (`review_exempt`). An ADR is a decision, so it is reviewed.
   *Amended by [ADR-0014](0014-gate-docs-exemption-trust.md): only a trusted author's PR that
   changes only record docs (`docs/updates/`, `docs/status/`, `docs/lessons/`,
   `docs/research/`) is exempt; other docs are reviewed, and outsider PRs need a collaborator's
   `ai-review` label (ADR-0015).*
5. **`ready` is the deliberate maintainer override, never the default.** A `ready` label added by
   a maintainer (repository role `admin` or `maintain`) turns `merge-gate` green without the
   review, only when the PR is not a draft, merges cleanly, its head is not shared with another
   open PR, and every tier-1 check passed. Otherwise the gate removes the label and says why. Any
   new commit or title, body or base edit removes it again. Use it when the reviewer is down or
   starved, or for a PR the reviewer cannot judge (an outsider's PR, or one with no textual
   changes). `pr/hold` still stops the merger.
   *Amended by [ADR-0015](0015-collaborator-ai-review-label.md): the `ready` override is removed;
   no label turns the gate green without the review.*
6. **Tweakie has its own reviewer slot pool on hp-laptop.** It gets a separate install
   (`~/opencode-review-tweakie`, as `novel_to_rpg` has) with 2 slots, and PPMA's pool shrinks so
   the total gateway use stays the same. Slots may later widen after 17:00, when the key allows
   more; that is a change to the reviewer on hp-laptop, not to this repository.
7. **Platform evidence follows the files a PR touches. CI enforces none of it; the author
   attests in the PR template.**
   - A PR that touches `Sources/`, `Tests/`, `Package.swift` or `crates/tweakie-driver-macos`
     needs `make check-mac` on a Mac before it is marked ready. *Amended by ADR-0006: the Swift
     paths are gone; the rule now covers `crates/tweakie-driver-macos` and `crates/tweakie-app`.*
   - A PR that touches `crates/tweakie-driver-windows` needs the `tweakie-probe` output from a
     Windows machine in the PR body (`docs/windows-driver.md`).
   - Any other PR (Rust outside the platform drivers, scripts, CI, docs) needs neither: the
     Linux CI and the review cover it.
   - A contributor without the platform marks the box "not run" and asks a maintainer, who runs it
     or accepts the PR without the evidence. A Windows-only contributor is never blocked on a
     Mac, nor the reverse. *Amended by ADR-0015: `ready` is removed; there is no override label.*

PR relevance checks and Codex review conditions (PPMA's other gate inputs) stay out until Tweakie
needs them.

## Consequences

- A green `check,hygiene` alone no longer merges a PR; #63's path is closed.
- Merges wait for the review. That is about two minutes at quiet times. When the gateway is busy,
  a PR waits pending until a re-run gets a slot or a maintainer adds `ready`. *Amended by
  ADR-0015: `ready` is gone; the sweep re-runs a review run that ended with no review, and an
  outsider's PR waits until a collaborator adds `ai-review`.*
- The gate jobs that dispatch or re-run the review (`gate.yml`'s `guard`, `gate-queue.yml`'s
  `auto`) hold `actions: write`; they still run only main's code on the trusted `tweakie-merge`
  runners. `guard` also holds `issues: write` and `pull-requests: write`, to remove an
  unaccepted `ai-review` and comment (ADR-0015).
- The review needs a runner with label `opencode-review` registered for this repository. Without
  one, dispatched reviews queue and every member PR stays pending. *Amended by ADR-0015: the
  `ready` override that unblocked them is removed; a review run that ended with no review is
  re-run by the sweep (up to 3 attempts), and a new commit gets a fresh head.*
- The `ai-review` label must exist (`LABELING.md` manifest, `scripts/sync-labels.sh`; ADR-0015
  replaces `ready` with it).
- Enforced in `scripts/ci_gate.py`, `.github/workflows/{opencode-review,gate,gate-queue}.yml` and
  their tests (`scripts/tests/test_ci_gate.py`, `scripts/tests/test_workflow_gate.py`).
