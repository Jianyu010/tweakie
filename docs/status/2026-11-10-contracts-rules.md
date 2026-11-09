# Contracts schema & Rules (Data) (#192)

- 2026-11-10 — **L0 contracts schema and the new L0 rules crate land (#192)**: `contracts` now
  carries the strict cross-subsystem schema — Probe IPC messages (`ProbeMessage`, `ObserveRequest`,
  `ObservationEvent`, `Heartbeat`, … with fixed wire field names), MediaManager values
  (`MediaRef`, `LeaseId`, `TtlPolicy`, descriptors, `MetadataRecord`), router values
  (`ThemeSessionId`, `RoutingEvidence`, `RouteDecision`, `ModelRouteKind`) and presentation
  values (`OutputGrade`, `PresentationCommand`). `src/rules` (new L0 crate) holds the
  declarative `RuleSet` (activation, debounce, budgets, persona, privacy) loadable from TOML/JSON
  with defaults and validation. Refs #198.
