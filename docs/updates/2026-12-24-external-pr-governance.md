- 2026-12-24 — **External PR governance (#642)**: external PRs (authors outside
  `OWNER`/`MEMBER`/`COLLABORATOR`) now stay within 2 open PRs per author (drafts included; extras
  are commented and closed with the branch kept), distrust CI-definition edits (`.github/`,
  root `GNUmakefile`/`makefile`/`Makefile`, `scripts/ci_*.py`, `scripts/tests/`, `scripts/__init__.py`, `conftest.py`, or pytest config at the root or under `scripts/`) and mismatched `.github` workflow trees
  (`needs maintainer review`), and get budgeted automatic approval of exact-head tier-1 workflow
  runs (8 heads per PR and per author in 7 days, 40 global) plus automatic strict-JSON fork review
  (1–25 files, ≤1000 changed lines, <45KB request; 8 review runs per PR and per author in 7 days,
  20 global, one external slot) posting a digest-bound `Fork review #<pr>` status. Narrow public
  docs (`README.md`, `docs/README.md`, `docs/CONTRIBUTING.md`, `docs/CONTRIBUTING.zh-Hans.md`;
  ≤6 files and ≤200 changed lines; add/modify regular files only; linked issue) merge
  automatically after internal PRs only with a collaborator's `pr/docs-approved` scope label,
  clean fork review, passing CI and pre-merge recheck of the merge tree and current `main`. Other
  external PRs are merged by a person; manual `ai-review` can force the internal review outside
  the author quota. Internal PR flow, gate wording and merge order are unchanged.
  - Closes [#642](https://github.com/Jianyu010/tweakie/issues/642).
