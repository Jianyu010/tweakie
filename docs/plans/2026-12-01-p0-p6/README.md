# P0–P6 execution plan

[Documentation updates](../../UPDATES.md)

- Status: Proposed; P0 decisions recorded 2026-12-01; P4 deferred 2026-12-02; P5 complete 2026-12-02; ADR-0004 accepted 2026-12-02; P6 implementation merged 2026-12-04 (#460, #462, #464, #466, #468, #470) and its live verified quiet action recorded 2026-12-04 (#474); #443's nightly and the deferred grant-editing surface remain
- Source RFC: [#210](https://github.com/Jianyu010/tweakie/issues/210) (Stream 6: Workflow Management & Multi-Step Execution)
- Tracking issue: [#425](https://github.com/Jianyu010/tweakie/issues/425)
- First batch: [#426](https://github.com/Jianyu010/tweakie/issues/426) (docs), [#427](https://github.com/Jianyu010/tweakie/issues/427)–[#432](https://github.com/Jianyu010/tweakie/issues/432) (P1–P2)
- Code baseline: `main` at `07d92c6`; the plan changes documentation only.
- 2026-12-02 revision: P4 (Job lane) is Deferred. A single-attention chat does not need a parallel
  background-question queue; its runtime pieces return only when a real long task or background
  exclusive CUA exists. P4 is no longer a gate for P5.

This plan turns RFC #210 into a sequence that keeps each phase independently reviewable and revertible. It deliberately does **not** make the user-facing mode switch, Job lane, CUA or `act` part of P1 or P2.

## Core boundaries

| Axis | Question | Values | Phase |
|---|---|---|---|
| Answer mode | answer directly, or look first | `SingleTurn` / `AgentLoop` | P3 |
| Run location | foreground dialogue, or background work | dialogue / `Job` | P4 |
| Action delivery | observe, or act | read-only CUA / guarded `act` | P5 / P6 |

- A mode is not a permission.
- A background Job is not background CUA.
- The cat bubble is an invitation to continue, not the mode control panel.

## Documents

| Document | Contents |
|---|---|
| [Design roadmap](DESIGN-ROADMAP-2026-12-01.md) | The analysis, decisions and phase rationale behind this plan. |
| [P0–P6 overview](P0-P6-施工清单-2026-12-01.md) | The three axes, Harness disposition, phase table and gates. |
| [P0 — decisions and cleanup](P0-拍板与清账-2026-12-01.md) | D0.1–D0.10, issue tree and P0 exit gate. |
| [P1 — the seam](P1-接缝-2026-12-01.md) | `plan_request`, `open_agent`, streaming port and retirement of `explicit_ask`. |
| [P2 — the bounded loop](P2-多轮回路-2026-12-01.md) | `AgentRun`, `context.expand`, provider tool use and per-round accounting. |
| [P3 — the mode surface](P3-模式面-2026-12-01.md) | Per-conversation mode, capability gating, persistence and proactive handoff. |
| [P4 — the Job lane](P4-Job车道-2026-12-01.md) | **Deferred 2026-12-02**: background answer jobs are out of the current sequence; the design is retained as reference. |
| [P5 — read-only CUA](P5-只读CUA-2026-12-01.md) | Node identity, `desktop.snapshot` / `desktop.read`, staleness rules. |
| [P6 — guarded act](P6-act-2026-12-01.md) | `ActionReceipt`, Guard, engine ladder, confirmation, e-stop and audit. |

## Order

P1 → P2 → P3 → P5 is complete as of 2026-12-02. P4 (the Job lane) is deferred and is not a gate
for P5; its runtime capabilities return only when a real long task or background exclusive CUA
exists. ADR-0004 was accepted on 2026-12-02 with URL + API-key providers as the primary path, so
P6 orders the API tool-definition path first and defers the Claude Code MCP bridge. P6's first
slice, the tool-dispatch prep (#460), is merged as of 2026-12-02, and its second, Guard (#462),
as of 2026-12-03. The quiet node engine (#464), the `act` tool with its confirmation card
(#466), the e-stop with persisted policy and audit (#468) and the acceptance use cases (#470)
followed, so P6's implementation is merged as of 2026-12-04. The engine acceptance row's live
evidence followed the same day: one verified `set-value` on a real WinForms text field in front
of the user, through the production `ToolHost`, with every quiet effect false except
`text_changed` and a fresh snapshot confirming the written value (#474). What remains is #443's
first macOS nightly pass and the grant-editing surface, which stays deferred.

Every child PR states `Part of #210` and `Part of #425`, and passes `make check`; macOS evidence is posted by `make check-mac` CI.
