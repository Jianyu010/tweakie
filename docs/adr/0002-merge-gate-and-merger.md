# ADR-0002: A merge gate and an automatic merger

- Status: Accepted; amended by ADR-0005 (the AI review gates the automatic merge) and by the external PR governance policy (#642: narrow public-docs external auto-merge after internal PRs)
- Date: 2026-10-21
- Amends: ADR-0001 ("CI runs `make check` and nothing else")

## Context

This repository is private on GitHub's Free plan, which has no branch protection, no rulesets and
no auto-merge. ADR-0001 made CI one layer: `make check` (the Python helper-script tests) on a PR
and on pushes to `main`. Nothing stops a PR with a red check from being merged, and nothing
merges a green one without a person. Two workflows in
`ci.yml` and `rust.yml` even share the job name `check`, and a merge gate must not confuse them.

## Decision

Port PPMA's merge gate and merger, without its AI review, Codex, `ready` label, relevance and
release pieces. An accepted, non-draft PR merges itself once its tier-1 checks pass.

- `scripts/ci_gate.py` runs from `main` on `pull_request_target` (`.github/workflows/gate.yml`) and
  posts the `merge-gate` commit status: pending when a PR opens, on new commits and on a base
  change (CI does not re-run on `edited`); failure after a tier-1 run ends without success
  (`revoke`); success by the automatic route when **every** required tier-1 check
  (`REQUIRED_CHECKS = check,hygiene`) passed on the head, the PR is not a draft, has no `pr/hold`,
  does not conflict, and no other open PR shares its head.
- A required name must be completed and successful in **every** run on the head, not only the
  latest one: `check` comes from both `ci.yml` and `rust.yml`, so keeping only the latest run
  would let a passing CI `check` hide a failing Rust `check`.
- The automatic route runs on a completed tier-1 run, on a `pr/hold` change or a draft conversion
  (both through `gate.yml`'s `guard`), on a dispatch from `main`, and on a 15-minute sweep
  (`auto --all`), under a time budget with rotation so no PR is always the one left over.
  (Amended 2026-10-23, #92: GitHub fired the `*/15` schedule only every 3-5 hours, so
  `gate-tick.yml` dispatches the sweep every 15 minutes from its own trusted runner,
  `tweakie-tick`; a dispatch from `main` without `pr` is the sweep.)
- `scripts/ci_merge.py` runs as the `merge` job of `.github/workflows/gate-queue.yml`, one run at a
  time: every eligible PR (not a draft, no `pr/hold`, no conflict) whose head has a green
  `merge-gate` is merged with a merge commit, oldest first, pinned to its head. `main` moving does
  not make a gate stale and a branch is never updated. A conflict gets one comment per head.
- The merger merges with `secrets.TWEAKIE_MERGE_TOKEN` when set, else the workflow token. The
  repository variable `MERGER=dry-run` makes it only print its steps.
- Both workflows fetch `ci_gate.py` (and `ci_merge.py`) from `main` through the contents API, not
  git; no PR code runs in either.

## Consequences

- A non-draft PR merges automatically once `check` and `hygiene` pass; drafts and `pr/hold` never
  merge; Dependabot PRs fail hygiene (no linked issue) so they never auto-merge.
- Without `TWEAKIE_MERGE_TOKEN` the merger's merges start no push workflows, so `main` gets no CI
  run for them (after the bot merged #46 and #42, CI and Rust did not run on `main`; after a hand
  merge they did). Workflow changes are a reason for the token too: the workflow token did merge
  #42, which changes `ci.yml`, `hygiene.yml` and `rust.yml` (a 2026-10-21 correction, #48, said
  so), but on 2026-10-23 GitHub refused its merge of #66, which changes `rust.yml`, for want of the
  `workflows` permission. Such a PR needs `TWEAKIE_MERGE_TOKEN` set to a token with the
  `workflows` permission, or a hand merge (#98).
- The gate jobs hold write tokens, so like PPMA's `ppma-gate` runners they run on their own
  trusted runners, `tweakie-merge` (`hp-laptop-tweakie-merge-1` and `-2`), which never run PR code.
  PR code runs only on `tweakie-gate` (`ci.yml`, `rust.yml`, `hygiene.yml`). Each runner is its own
  bwrap sandbox with its own home on hp-laptop (`runner-ctl`), so a PR job cannot leave files
  behind for a gate job. `scripts/tests/test_workflow_gate.py` keeps the labels apart.
  (Amended 2026-10-23, #89: the label bots, `auto-label.yml` and `label-lint.yml`, also hold a
  write token, so they run on `tweakie-merge` too. A `tweakie-gate` runner keeps its home between
  jobs, so a PR job could leave files behind for a later job on the same runner.)
  (Amended 2026-12-21, #622: the repository is public, and GitHub refuses `pull_request_target`
  workflows on self-hosted runners there, failing the run at startup. `gate.yml`'s single guard
  job — no PR code, main's script fetched through the contents API — runs on GitHub-hosted
  `ubuntu-24.04`; the queue jobs stay on `tweakie-merge`.)
- `make check` stays CI's one job (ADR-0001); the gate and merger are a second layer on top.
- A semantic conflict (each PR passes alone, the two together break `main`) is caught by the next
  CI run on `main`, not before the merge.
