# Documentation

[Documentation updates](UPDATES.md)

Read [protocols](protocols/README.md) first. Select other areas below as needed.

| Document / area | When to read |
|---|---|
| [Current status](current-status.md) | Every task: current scope, accepted decisions, what is built on `main` and active work streams. |
| [Contributing](CONTRIBUTING.md) | How to take part: ways to contribute, one-platform scope, the issue-to-merge flow and review. |
| [protocols](protocols/README.md) | Required baseline, core invariants, L0–L5 crate rules and architectural constraints. |
| [procedures](procedures/README.md) | Development, verification (`make check`), CI/merge-gate, PR hygiene, labeling and documentation workflow. |
| [lessons](lessons/README.md) | Empirical evidence, prior attempts, outcomes and pitfalls. |
| [adr](adr/README.md) | Architecture decision records (ADRs 0001–0006) and acceptance status. |
| [Architecture (as built)](../ARCHITECTURE.md) | Component and crate inventory as built on `main` today. |
| [Product idea](idea.md) | Product thesis, principles and roadmap ("why"). |
| [specs](specs/README.md) | Target design specifications (layered architecture, context item schema, use cases). |
| [plans](plans/README.md) | Milestones and ordered implementation plans. |
| [ops](ops/README.md) | Runbooks, nightly use-case runner and privacy ship gate. |
| [Windows driver guide](windows-driver.md) | How to implement and verify an `OsDriver` on Windows and macOS. |
| [i18n](i18n/README.md) | Interface keys, the Simplified Chinese catalog, translation style and the `make i18n` gate. |
| [updates](updates/README.md) | Pending documentation-history fragments (plus [status](status/README.md) feature status fragments). |

## Workspace crate map (src/)

See [ARCHITECTURE.md](../ARCHITECTURE.md) and [protocols/packages-and-processes.md](protocols/packages-and-processes.md) for details on crates across L0–L5:

- **L0 shared**: `common` (domain-free utilities), `contracts` (boundary serde schemas), `rules` (declarative routing and policy tables)
- **L1 foundation**: `driver` / `driver-macos` / `driver-windows` (OS abstractions), `guard` (action safety policies), `media-manager` (conversation storage, blob and lease cache)
- **L2 capabilities**: `recorder` (rolling attention buffer), `protocols` (sensor and context capture tools), `inference` (one-shot model calls), `engines` (automation execution)
- **L3 components**: `probe` (context gathering and inspection), `model-call` (streaming agent provider backends), `tweaker` (orchestrated on-screen actions behind Guard)
- **L4 runtime**: `ambient-rt` (session orchestration and port injection)
- **L5 edges**: `ui` (Tauri desktop tray app), `probe-cli` (driver verification CLI), `usecase` (end-to-end use case harness)
