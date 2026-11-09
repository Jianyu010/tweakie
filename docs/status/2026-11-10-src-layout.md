# src/* workspace layout (#191)

- 2026-11-10 — **Workspace moved from `crates/tweakie-*` to `src/*`, dropping the `tweakie-` prefix (#191)**:
  the 18 crates are now `common`, `contracts`, `driver`, `driver-macos`, `driver-windows`, `guard`,
  `media-manager`, `recorder`, `protocols`, `inference`, `engines`, `probe`, `model-call`, `tweaker`,
  `ambient-rt`, `ui`, `probe-cli`, `usecase`; `Cargo.toml`, `scripts/ci_layers.py`, the Makefile,
  `scripts/bundle-app.sh`, `rust.yml`, `AGENTS.md`/`CLAUDE.md` and `ARCHITECTURE.md` are updated.
  Pure rename, no behavior change. Refs #198.
