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

## Amendment (2026-11-30, #415)

The proactive caller exists now, and it did not follow the last rule closely enough: it built a
second `inference` client from Settings instead of using the connection the user configured for
the explicit ask. Two clients meant two ways to fail, and the extra client carried a scheme rule
the ask path did not, so the same Settings worked for one mode and not the other.

- **One connection, two lanes.** The lane (`AgentSession` vs `OneShotModel`) is budget and
  accounting, not transport. `model-call` is the Agent Bridge and owns the connection; the
  proactive look asks the same provider for a one-shot structured agent
  (`AgentProvider::structured`), so endpoint, key, model and proxy are configured once.
- **A one-shot call is a provider capability.** `inference` remains the L2 implementation of the
  API backends (Anthropic Messages, OpenAI-compatible chat completions); `model-call` implements
  the capability on top of it. The dependency `model-call → inference` is downward (L3 → L2).
- **No transport policy by mode.** A user-configured endpoint is used as given. The client still
  refuses redirects and rejects an invalid header key; it no longer rejects a plaintext scheme
  that the ask path accepts. A connection that works for ask works for the look.
- **Visible degradation.** When the provider has no one-shot endpoint (a Claude Code subscription
  login), Settings says why next to the proactive switch instead of a generic "saved, not
  running" note.

Not in this amendment: the agent tool loop, `context.expand`/`hunt`/`act`, MCP, and a Claude
Code CLI structured judge. They change the execution shape in the table above, not the
connection.

## Amendment (2026-12-01, #425/#426)

This amendment records the execution seam chosen by the P0–P6 plan. It does not change the
decision table and does not make `AgentLoop` user-available.

- The explicit `SingleTurn` lane is planned and opened by `ModelRouter`:
  `plan_request` owns the request by value, and `open_agent` opens the `AnswerStream` through
  `AgentSessionPort`. The UI still owns `Session` and consumes the stream; `Session` remains the
  only usage accountant.
- `WorkflowManagement::explicit_ask` is removed in P1c; `ambient_analysis` remains as the P4
  seed. `ContextEngine` / `plan_ambient` are legacy and are replaced by `probe::assembler` in P4.
- `Explicit + AgentLoop` remains unsupported in P1/P2. P2 builds a bounded `AgentRun` and pumps it
  in the UI with `ASK_MODE = SingleTurn`; it is user-invisible, with additional internal and
  use-case validation. P3 is the first user-visible mode surface. The table row changes only when
  the loop ships; `resolve_mode` stays pure and never reads provider state. The caller performs
  the capability gate and requests `AgentLoop` only for `ToolSupport::TweakieTools`; otherwise it
  stays single-turn with a visible note.
- #210 Flow C uses `AgentRun`; Flow B remains `look_host` / `Judge`; Flow D is P4.
  `context.hunt` is deferred to a P2-hunt follow-up and is not a P2 gate.
- Still rejected: model-inferred mode, silent upgrade, a second event type for tool calls, and a
  user toggle that always degrades.

The amendment is proposed with this ADR and takes effect when the ADR is accepted. Its first
consumer is P1; the status is not evidence that the seam is built.

## Amendment (2026-12-02, #441)

The bounded agent loop is built (P2), and P3 gives the user the mode surface. This amendment
records the one table row the earlier amendment reserved for that moment.

- **`Explicit + AgentLoop` is supported.** `resolve_mode` returns lane `AgentSession`, effective
  `AgentLoop`, and no issue. `Proactive + AgentLoop` is still refused.
- **Capability is the caller's check.** The router stays pure and never reads provider state;
  before requesting `AgentLoop` the caller checks `AgentProvider::tool_support() ==
  ToolSupport::TweakieTools`. A provider that cannot run Tweakie's tools stays single-turn with
  a visible note. This is a backend capability, not a permission.
- **Mode still decides execution shape only.** Selecting `AgentLoop` grants no operation
  permission and does not change capture or privacy policy. Which tools exist and what each may
  do is decided by the tool set and policy; P6's `act` stays behind its own `Guard`.
- **A conversation remembers its mode.** `Session` resolves `None` (a legacy row or JSON) as
  `SingleTurn` and never upgrades it. A stored mode is a static user choice, not an inference.
