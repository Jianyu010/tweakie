- 2026-10-23 — **The label bots run on the trusted runners (#89)**: `auto-label.yml` and
  `label-lint.yml` hold `issues: write`, so they moved from `tweakie-gate` (PR code, now
  `hp-laptop-tweakie-gate-1`..`-4`) to `tweakie-merge`, and `test_workflow_gate.py` keeps them
  there.
