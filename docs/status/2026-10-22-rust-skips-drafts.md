- 2026-10-22 — **The Rust workflow skips draft PRs (#84)**: `rust.yml` now runs on
  `ready_for_review` and skips drafts like `ci.yml`, so a draft takes no CI runner; the other
  workflows already skipped drafts and the AI review is never dispatched for one.
