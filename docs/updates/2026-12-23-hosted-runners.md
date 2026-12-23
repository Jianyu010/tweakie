- 2026-12-23 — **CI moves from hp-laptop runners to GitHub-hosted runners (#640)**. Hosted
  probes confirmed `ubuntu-24.04` (checkout, `make check`, Rust) and `windows-2025` (native MSVC
  build and test link) work. Migrated: `gate-queue.yml` (revoke, auto, merge), `gate-tick.yml`,
  `label-lint.yml`, `protect-issues.yml`, `opencode-review.yml`'s `wake-gate`, `hygiene.yml`,
  `ci.yml`, and `rust.yml`. `rust.yml` now runs parallel jobs (`linux`, `macos`,
  `windows-target`, `windows`) and a `check` job that is green only when all four succeeded, so
  the required check name still covers every Rust job; the Windows target links natively on
  `windows-2025` without cargo-xwin or the SDK download. The `windows` job builds every binary
  and test harness in one `cargo build --all-targets` invocation (a separate
  `cargo test --no-run` resolved different dev-dependency features and recompiled the whole
  dependency graph), without debug info, and caches `target` and the cargo registry: the longest
  job takes about 1m40s (`linux`) with a warm cache, and the first cold run takes about 4m on
  Windows. GitHub-hosted runner queue time is separate and varies. `scripts/ci_gate.py`'s
  automatic route now also reads the tier-1 workflow runs on the head
  (`tier1_workflow_problems`): one queued, running, or
  completed without success (e.g. `startup_failure` before its check runs exist) counts as
  pending, only for the workflows in `gate-queue.yml`'s `workflow_run` list (CI, PR hygiene,
  Rust), and `scripts/ci_merge.py` re-checks the same way before merging. `ci.yml` installs
  pytest from the default PyPI index (the China mirror was for hp-laptop), and the Rust checkouts
  use `persist-credentials: false`.
  `opencode-review.yml`'s `review` job and `auto-label.yml` stay on hp-laptop, which run the
  local model gateway. The temporary `probe-prt.yml` workflow is removed.

  `scripts/tests/test_workflow_gate.py` keeps the gate jobs, bots, tick and review wake on hosted
  runners, auto-label on `tweakie-merge`, and the Rust `check` job's `needs` and failure guard.
  The runner descriptions in `docs/procedures/verification.md`, `ARCHITECTURE.md`,
  `docs/current-status.md` and `README.md` were updated; the workflow tests pass with
  `PYTHONUTF8=1 py -3.12 -m pytest scripts/tests -q`.
  - Closes [#640](https://github.com/Jianyu010/tweakie/issues/640).
