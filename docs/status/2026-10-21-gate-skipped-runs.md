- 2026-10-21 — **The merge gate ignores skipped check runs (#45)**: a PR that was a draft keeps the
  skipped `check`/`hygiene` runs from then; `tier1_problems` now leaves them out, so they no longer
  keep `merge-gate` from going green. Each required name still needs one successful run.
