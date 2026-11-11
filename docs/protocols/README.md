# Architectural protocols

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

## Required for every task

1. [Current status](../current-status.md): what is agreed, proposed and implemented.
2. [Working baseline](../procedures/working-baseline.md): authority, scope and evidence.

Read the relevant topics below before changing an affected area. These are
normative architectural constraints for Tweakie: stable principles in AGENTS.md,
accepted ADRs 0001–0006, the L0–L5 crate layers and `make check` verification are
accepted and enforced on `main` today. The broader Synthesized Desktop Companion
architecture (RFC #198, Streams #205–#210) is proposed and in-flight; where rules
distinguish between the working baseline and the target decomposition, both are explicitly
stated so readers know what applies today and what is targeted.

| Topic | Read when |
|---|---|
| [Invariants and privacy](invariants-and-privacy.md) | Non-negotiable architectural invariants, privacy boundaries, permissions and default-deny policies |
| [Context item schema](../specs/2026-10-30-context-item-schema.md) | Accepted evidence tiers, items, provenance, trust tagging and drill-down handles |
| [Packages and processes](packages-and-processes.md) | Crate responsibilities, component facades, process boundaries and transport |
| [Package dependencies](package-dependencies.md) | Adding an import, shared contract, layer DAG rules or cross-crate edge |
| [Internal boundaries](internal-boundaries.md) | Facade discipline (`pub mod api;`), ports, adapters, events and composition |
| [Data ownership](data-ownership.md) | Reading/writing history, evidence cache, frame rings, grants, audit or secrets |
| [Events and authority](events-and-authority.md) | Pre-UI capture, tails, default-deny policy, action gates and error semantics |
| [Code placement](code-placement.md) | Deciding where a new responsibility, sensor, engine, router or type belongs |
| [Code quality](code-quality.md) | Rust 2024 edition, contract discipline, unbuilt facades and replacement guarantees |
| [Multimedia readers](multimedia-readers.md) | Stream 1 evidence block, freshness vocabulary and the 43-entry opener capability manifest |
| [Layered architecture spec](../specs/2026-10-22-layered-architecture.md) | Target component design, workflows and Hunter/Tweaker/Runtime interactions |
| [Desktop Companion UI Shell spec](../specs/2026-11-11-desktop-companion-ui-shell.md) | Non-activating companion surfaces (`avatar`, `bubble`, `highlight`, `panel`) and model-free multi-window `AttentionWorkingSet` |

[Procedures](../procedures/README.md) describe how to work, propose changes and maintain hygiene.
[ADRs](../adr/README.md) retain decision rationale; accepted decisions must also
be reflected in the current protocol, so readers need not reconstruct it from history.
[Lessons](../lessons/README.md) supply evidence and limits, not overriding authority.
