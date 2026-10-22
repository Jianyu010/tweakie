- 2026-10-22 — **The AI review gates the automatic merge (#64)**: a green `check,hygiene` no
  longer merges a PR by itself. Once tier 1 passes, the gate dispatches `opencode-review.yml` on
  `main`; `merge-gate` goes green only on a clean OpenCode review of the head with every finding
  answered, or on a maintainer's `ready` override. Docs-only PRs outside `docs/adr/` skip the
  review, and platform evidence (`make check-mac`, `tweakie-probe`) now depends on the files a PR
  touches (ADR-0003).
