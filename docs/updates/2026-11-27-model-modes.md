- 2026-11-27 — **Static model-call modes and separate call origins (#391, ADR-0011 `Proposed`)**:
  the router now represents the execution shape without inferring it.
  - **Two axes, not one**: `ModelCallOrigin` (`Explicit` / `Proactive`) says who initiates and
    therefore which budget side, ledger bucket and UI surface apply; `ModelMode` (`SingleTurn` /
    `AgentLoop`) says how many turns. Origin no longer implies a lane by itself, and mode is not a
    lane (`AgentLoop` is a different execution inside `AgentSession`, not a third
    `ModelRouteKind`). Both are plain boundary values in `contracts::router`, kebab-case on the
    wire, with `ModelMode::ALL` for callers that enumerate them.
  - **One decision table**: `ModelRouter::resolve_mode(origin, requested)` is pure — no `self`, no
    I/O, no provider or rules dependency — and is the single place that states the four rows.
    `Explicit + SingleTurn` takes `AgentSession`; `Explicit + AgentLoop` keeps `AgentSession` but
    degrades to one turn with an `Unsupported` note; `Proactive + SingleTurn` takes
    `OneShotModel`; `Proactive + AgentLoop` is refused, degrades to `Proactive + SingleTurn` and
    says "proactive calls are single-turn only". Degradation never upgrades and is never silent.
  - **Lane plans are observable**: `LanePlan` now carries `origin`, `requested_mode` and
    `effective_mode`; `ModelTask::Explicit` carries the caller's `mode`. Ambient planning goes
    through `resolve_mode(Proactive, SingleTurn)`, so the cat path cannot acquire the dialogue
    mode, budget side or ledger bucket by construction.
  - **The explicit ask resolves its own shape**: `ui::commands` names a static `ASK_MODE`
    (`SingleTurn`) and calls the resolver next to the provider call. Equal modes change nothing;
    a degrading request appends the resolver's note to the run's existing notes through a small
    `push_run_notes` helper that never overwrites a newer run's notes. The UI still streams
    directly; the router is a decision, not the executor, until the UI prepares through the
    Harness. `usecase` stays a direct evaluation caller (not a product caller).
  - **Not in this change**: no agent loop or tool calling, no mode control, no persistence, no
    proactive wiring and no `AgentLoopPort` (an empty port with no implementation would be dead
    abstraction). Those are separate follow-ups. No usecase: behavior is unchanged and the mode
    control does not exist yet; the harness follow-up must add `usecases/ask-modes/agent-loop`
    when the loop becomes runnable.
  - **Docs**: `docs/adr/0011-static-model-modes-and-call-origins.md` is `Proposed` (agents do not
    self-accept), the ADR index lists it, and `docs/current-status.md` records the addition.
