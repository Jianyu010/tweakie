- 2026-12-23 — **CI moves from hp-laptop runners to GitHub-hosted runners (#640)**. Hosted
  probes confirmed `ubuntu-24.04` (checkout, `make check`, Rust) and `windows-2025` (native MSVC
  build and test link) work. Migrated: `gate-queue.yml` (revoke, auto, merge), `gate-tick.yml`,
  `label-lint.yml`, `protect-issues.yml`, `opencode-review.yml`'s `wake-gate`, `hygiene.yml`,
  `ci.yml`, and `rust.yml`. `rust.yml` now runs parallel jobs (`linux`, `macos`, `windows`) and a
  `check` job that is green only when all three succeeded, so the required check name still covers
  every Rust job; the Windows target links natively on `windows-2025` without cargo-xwin or the
  SDK download. The hosted Rust probe took 9m39s cold as one job; the parallel layout took about
  6m50s, dominated by the Windows link job. `opencode-review.yml`'s `review` job and
  `auto-label.yml` stay on hp-laptop, which run the local model gateway. The temporary
  `probe-prt.yml` workflow is removed.

  `scripts/tests/test_workflow_gate.py` keeps the gate jobs, bots, tick and review wake on hosted
  runners, auto-label on `tweakie-merge`, and the Rust `check` job's `needs` and failure guard.
  The runner descriptions in `docs/procedures/verification.md`, `ARCHITECTURE.md`,
  `docs/current-status.md` and `README.md` were updated; the workflow tests pass with
  `PYTHONUTF8=1 py -3.12 -m pytest scripts/tests -q`.
  - Closes [#640](https://github.com/Jianyu010/tweakie/issues/640).
