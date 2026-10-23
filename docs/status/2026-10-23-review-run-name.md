- 2026-10-23 — **The review gate counts reviews again (#94)**: `opencode-review.yml`'s run-name
  was cut at its ` #` (a YAML comment), so the gate never matched a review run to its PR head and
  every member PR stayed pending. The run-name is quoted, and a `wake-gate` job on the trusted
  runners re-judges the PR as soon as its review ends.
