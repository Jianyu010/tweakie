# ADR-0011: Static model-call modes and separate call origins

- Status: Proposed
- Date: 2026-11-27
- Refs: #391, RFC #198, #210

## Context

The only production model calls today are the explicit ask (`src/ui/src/commands.rs`) and the
evaluation harness (`src/usecase/src/run.rs`). Both call `AgentProvider::ask` directly; there is
no decision point between a caller and the provider. `ModelRouter` and `WorkflowManagement` have
no production callers, `inference` has no dependent crates, and the router's ports are implemented
only by test fakes.

`ModelTask` records the origin (`Ambient` / `Explicit`) but not the execution shape:
`plan_explicit` always returns `ModelRouteKind::AgentSession`. There is no value that says "one
model call" versus "an agent multi-round loop", and no guard that keeps a cat-initiated proactive
call from acquiring the dialogue budget, cancel token or ledger bucket.

Two forces shape the decision:

1. A routing layer without a real caller and an observable outcome is dead abstraction. The
   explicit ask is a real caller, so the execution shape can be decided there today.
2. The proactive model call does not exist in production yet. When it lands, it must not inherit
   the dialogue mode or accounting by accident.

## Decision

Represent the call with two **orthogonal axes**. Neither is inferred.

| Axis | Values | Decides | Does not decide |
|---|---|---|---|
| **Origin** | `Explicit` (user), `Proactive` (cat) | who initiates; budget/policy side; ledger bucket; UI surface | execution shape |
| **Mode** | `SingleTurn`, `AgentLoop` | one model call vs a bounded multi-round tool loop | who initiates |

The mode is a **static choice by the caller**, never inferred by the router and never decided by a
model. `ModelRouter::resolve_mode(origin, requested)` is a pure, stateless, I/O-free function and
is the single place that states the lane and the degradation rules:

| Origin + Mode | Lane | Effective today | Behavior |
|---|---|---|---|
| `Explicit` + `SingleTurn` | `AgentSession` | supported | today's streamed `provider.ask`, one call |
| `Explicit` + `AgentLoop` | `AgentSession` | **unsupported** | degrades to `SingleTurn` + an `Unsupported` issue; reserved for the harness loop |
| `Proactive` + `SingleTurn` | `OneShotModel` | supported | ambient one-shot; the future cat caller |
| `Proactive` + `AgentLoop` | `OneShotModel` | **refused** | degrades to `Proactive + SingleTurn` + an `Unsupported` issue |

Further rules:

- **Degrade, never upgrade.** There is no model-based classifier and no runtime escalation. When
  the bounded agent loop lands, only the `Explicit + AgentLoop` row changes; callers do not.
- **Mode is not lane.** `SingleTurn` for an explicit ask is one call through `model-call`; the
  ambient one-shot lane stays `inference`. `AgentLoop` is a different execution inside the
  `AgentSession` lane, not a third `ModelRouteKind`.
- **Origin is not `UsageMode`.** `Session` stays `UsageMode::Dialogue`; the proactive side stays
  `UsageMode::Proactive`. The two are not unified here.
- **Every degradation is visible.** An explicit caller appends the resolution's issues to its
  existing per-run notes; no request is silently downgraded.
- **No new port yet.** The interface preserved for later work is the mode contract plus the lane
  decision. An `AgentLoopPort` with no implementation would be dead abstraction; the harness
  follow-up owns that seam.
- **Proactive stays contract-only** until a real caller exists. That caller must use
  `resolve_mode(Proactive, SingleTurn)`, take `ModelRouteKind::OneShotModel`, and charge the
  proactive ledger bucket.

## Consequences

Easier:

- Every caller receives the same honest degradation, and the table has one owner.
- The proactive path is structurally unable to inherit the dialogue mode, budget side or ledger
  bucket, even before it is wired.
- Adding the agent loop later is a decision-table change, not a caller API change.

Harder / constrained:

- Callers must name a mode; there is no default by inference.
- No user-visible mode control and no persistence until the loop exists — a toggle that always
  degrades is worse than no toggle.
- The explicit UI path still calls the streaming provider directly; the router is a decision, not
  the executor, until the UI prepares through the Harness (#210 H7).

Compatibility and rollback:

- Every existing ask is `Explicit + SingleTurn`; behavior is unchanged, with no schema and no
  persisted state.
- Reverting the change restores the previous call sites; the default stays `SingleTurn`.
