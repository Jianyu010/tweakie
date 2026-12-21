- 2026-12-21 — **Merge gate: guard on GitHub-hosted runner, review wake verifies its dispatch
  (#622)**. Since the repository went public, the `Gate` workflow ended in `startup_failure` with
  no jobs on every PR event, and a dispatched `gate-queue.yml` run could stay queued with no jobs,
  so PRs waited for the 15-minute sweep. `gate.yml`'s single guard job now runs on GitHub-hosted
  `ubuntu-24.04` (GitHub refuses `pull_request_target` workflows on self-hosted runners in a
  public repository); it still fetches `ci_gate.py` from `main` and checks out no PR code.
  `opencode-review.yml`'s `wake-gate` job still dispatches `gate-queue.yml` for the PR on
  `tweakie-merge`, and now checks that the new run has jobs, dispatching again (up to three
  attempts) when GitHub leaves it empty.

  `scripts/tests/test_workflow_gate.py` keeps the guard on `ubuntu-24.04`, the queue jobs on
  `tweakie-merge`, and the wake job's re-dispatch check. The CI runner descriptions in
  `docs/procedures/verification.md`, `ARCHITECTURE.md`, ADR-0002 and the CI lessons note were
  updated; the workflow tests pass with `PYTHONUTF8=1 py -3.12 -m pytest scripts/tests -q`.
  - Closes [#622](https://github.com/Jianyu010/tweakie/issues/622).
