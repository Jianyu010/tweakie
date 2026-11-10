- 2026-11-10 — **The ambient routers exist (#196)**: `ambient-rt` (L4) has the `theme_router`
  module — `ThemeRouter` matches an `ObservationEvent` or a bare `RoutingEvidence` to a
  `RouteDecision` with a deterministic matcher ladder (URL identity, document/project identity,
  focus-chain continuity as an identity-only bonus, content-reference overlap, explicit click the
  strongest), returns `Pending` for an ambiguous top pair and consults the pluggable
  `AmbiguityResolver` (the embedding/small-model slot, implemented by `inference` in a later wave),
  keeps a clock-injected session registry retired by `reap` past
  `rules::BudgetRules::session_quiet_after_secs` — and the `worker_router` module — `WorkerRouter`
  runs per-theme analysis as a serial mailbox on a std thread pool bounded by
  `WorkerConfig::max_concurrency` (default 2), cancels a superseded in-flight `(theme,
  fingerprint)` task through `Cancel` (latest-wins, its result discarded), surfaces completions
  tagged with theme and `TaskId`, and joins every worker on `shutdown`/`Drop`.
