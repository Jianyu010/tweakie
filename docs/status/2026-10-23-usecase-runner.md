- 2026-10-23 — **Use cases are a structured tree with a runner (#114)**: `usecases/` holds one
  directory per feature (`scenario.toml`, `cases/<case>/case.toml`, synthetic fixtures), after
  PPMA's regression-scenario design (spec `docs/specs/2026-10-23-use-cases.md`). `make check`
  validates it and keeps the catalogue in `usecases/README.md` current. `tweakie-usecase` runs
  the cases on a Mac through the real capture, Recorder and agent, with deterministic checks
  first and a judge second, and writes `run.json`; UC-001, UC-003 and UC-004 are automated. A
  nightly script and `launchd` template are in `docs/ops/`, not installed. Baselines and the 20%
  warning are not built yet.
