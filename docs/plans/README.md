# Implementation plans

[Documentation updates](../UPDATES.md)

One file per plan: `YYYY-MM-DD-<slug>.md`. A plan turns a spec in `docs/specs/` into ordered,
checkable steps. Mark steps done as they land; link the PRs.

| Plan | Spec | Summary |
|---|---|---|
| [2026-10-26-milestones.md](2026-10-26-milestones.md) | [2026-10-22-layered-architecture.md](../specs/2026-10-22-layered-architecture.md) | Weekly milestones M1–M5: Observer (Attention, Grabber, Assembler) and Commander (Dispatch, Engines). |
| [2026-11-11-desktop-companion-ui-shell.md](2026-11-11-desktop-companion-ui-shell.md) | [2026-11-11-desktop-companion-ui-shell.md](../specs/2026-11-11-desktop-companion-ui-shell.md) | Three-slice implementation plan for Stream 2 (#206): multi-window `AttentionWorkingSet` runtime and non-activating UI shell. |
| [2026-11-19-context-supply-steps.md](2026-11-19-context-supply-steps.md) | [2026-11-18-context-supply.md](../specs/2026-11-18-context-supply.md) | Ordered build-out of the #297 spec: S0 freeze, S1 contracts alongside S2 wakeup work, S3 text in the payload, the S4 A/B/C/D gate, S5 text ring and frame removal, S6 the proactive judge; S7/S8 deferred. |
| [2026-12-01-p0-p6/README.md](2026-12-01-p0-p6/README.md) | [#210](https://github.com/Jianyu010/tweakie/issues/210) (RFC) | P0–P6 execution plan: router seam, bounded `AgentRun`, per-conversation mode, Job lane (deferred 2026-12-02), read-only CUA and guarded `act`; P0 decisions recorded, P1–P3 merged, P5 next. |
