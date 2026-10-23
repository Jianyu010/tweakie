- 2026-10-23 — **A re-run on the same head replaces its failed run (#88)**: the merge gate keeps
  the latest check run of each (workflow, name) on a head, read from the check suite's workflow
  run, so a `hygiene` re-run after a PR-body fix clears its earlier failure without a new push;
  `check` from `ci.yml` and `rust.yml` must still both pass, and runs whose workflow cannot be
  read all count.
