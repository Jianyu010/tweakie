- 2026-11-10 — **TweakieCore lands (#197)**: `ambient-rt` (L4) has the `core` module — `Core` gates
  every `ObservationEvent` against `rules::RuleSet` (ambient triggers ignored while
  `privacy.ambient-capture-enabled` is off, mechanical noise and typing never reach the lanes,
  strong triggers deduplicated by content fingerprint within
  `debounce.strong-trigger-cooldown-ms`, analysis budget capped by the session's
  `budgets.session-token-budget` spend, over-budget sessions degrading with an `OverBudget` note,
  never failing) — the `model_router` module — `ModelRouter` routes admitted tasks by
  `contracts::ModelRouteKind`, ambient observations to a one-shot `OneShotModelPort` (`inference`
  seam) and explicit Raised-Chatbox questions to an `AgentSessionPort` (`model-call` seam), each
  lane's budget fitted from `rules::BudgetRules` — and the `harness` modules (#197, RFC #198):
  `context_engine` ranks, dedupes, untrusted-fences (`<untrusted-data>`, sanitised content) and
  token-fits context on the probe assembler's quarter-token convention, and `workflow_management`
  orchestrates the proactive ambient analysis (Core gate → ThemeRouter → WorkerRouter → one-shot
  lane → Presentation Arbiter, `MetadataRecord::Observation` through `media-manager`) and the
  explicit ask (scene frozen before UI focus, agent session, history through `media-manager`) over
  `ScenePort`/`FocusPort`/`MetadataPort`/`HistoryPort` ports, all errors as notes. Refs #198.
