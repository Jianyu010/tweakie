- 2026-10-21 — **CI fetches no git from github.com (#41)**: `ci.yml`, `rust.yml` and
  `hygiene.yml` download the tree as the API tarball at `github.sha` (as PPMA does), and
  `scripts/ci_hygiene.py --pr N` reads the changed files from `pulls/N/files` instead of
  `git diff`; hp-laptop's runners often reach api.github.com while github.com times out.
