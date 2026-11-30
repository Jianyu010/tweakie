- 2026-11-30 — **The context-quality gate fixtures live under `usecases/` (#407, from #388)**.
  The 25 scenarios move from `docs/research/fixtures/context-quality/` to
  `usecases/context-quality/fixtures/`, and `usecase eval` now loads that path by default;
  `--tree usecases/context-quality/fixtures` is the only CLI change. A new
  `usecases/context-quality/scenario.toml` declares the `context-quality` eval family: the same
  header as a runner scenario, no `cases/`, and its `fixtures/<id>/scenario.json` manifests in
  the generated index instead of a cases table. `scripts/ci_usecases.py` validates every manifest
  against the fields `usecase eval` requires (id equals its directory, source/app/question labels,
  judge facts, compiled items and tiers, history frames, follow-up), the manifest itself and every
  screenshot must resolve to a plain name under the fixture directory that exists, as the eval's
  own path rule reads it; an
  eval family needs no runnable case, so the fixtures are covered by the use-case tree's validity
  and index gate. No scenario content, arm or output
  changed; `usecase eval`'s loader needs only the new root.
