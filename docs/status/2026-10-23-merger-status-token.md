- 2026-10-23 — **The merger reads the gate status with the workflow token (#112)**: `ci_merge.py`
  reads `merge-gate` through `CHECKS_TOKEN`, like the check runs, so a `TWEAKIE_MERGE_TOKEN`
  without the Commit statuses permission no longer fails every run that has a green PR (403).
