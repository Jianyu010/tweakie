# Ambient presentation: BehaviorEngine & arbiter (#195)

- 2026-11-10 — **The Persistence mechanics and the Presentation Arbiter land (#195)**:
  `ambient-rt` gains `api::BehaviorEngine` (the `behavior_engine` module): pure geometry driving
  the avatar's roaming, window-edge docking (nearest-edge pick with a sticky edge per app) and
  obstacle avoidance around the cursor, text body rects and selection/caret rects, debounced per
  `rules::DebounceRules` and fed by an injected `GeometrySource` — zero model calls and no
  blocking on Probe. `api::PresentationArbiter` (the `presentation` module) renders an
  `AnalysisResult` at most at its `OutputGrade` (escalation only when the caller asks), enforces
  the `PersonaRules` bubble quota (downgrade with an `Issue` once spent; persona text is
  template-only), drops stale results whose scene identity no longer matches, and owns the
  read-only highlight lifecycle (follow across frames, `ClearHighlight` on scene change or TTL).
  Both take injected `now_ms`; the output is pure `PresentationCommand` data for the UI layer.
  Refs #198.
