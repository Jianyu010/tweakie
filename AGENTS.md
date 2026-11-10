# Tweakie — essential instructions

## MUST READ

Read [docs/protocols/README.md](docs/protocols/README.md) before working. Follow its mandatory
baseline ([docs/current-status.md](docs/current-status.md) and
[docs/procedures/working-baseline.md](docs/procedures/working-baseline.md)) and task-specific
reading map. It carries current status, accepted constraints and proposed changes; do not infer
authority from a folder or stub module.
Use [docs/README.md](docs/README.md) for full navigation ([ARCHITECTURE.md](ARCHITECTURE.md),
[LABELING.md](LABELING.md), specs, plans, ops) and consult relevant
[lessons](docs/lessons/README.md) before repeating an approach.

## Architectural principles

- Respect crate and component boundaries (`src/*`, L0–L5). Use explicitly published facades
  (`pub mod api;`); never access another owner's private modules, tables or writable state.
- Keep dependency graphs acyclic and downward-only (`make layers`). Give each authoritative state
  domain and invariant one owner and enforce it at that boundary: Tweakie owns context and hands
  (behind `Guard`); agent providers own thinking; secrets live only in the OS secret store;
  screenshots are never written to history; capture stays on device under default-deny policy
  and excludes Tweakie's windows; attention up to the hotkey is captured before any Tweakie UI
  appears; missing permissions or unbuilt capabilities degrade via `contracts::Issue` notes,
  never panic or fail hard.
- Keep modules cohesive and coupling explicit. Isolate domain rules (`contracts`, `rules`) from OS
  I/O (`driver*`), IPC transport, and provider mechanics. Inject L2 capabilities into L3 components
  via `ports` traits; avoid hidden mutable state.
- Share stable concepts deliberately. A cross-crate value goes in `contracts` (plain serde data,
  no logic); a domain-free utility goes in `common` only once two crates need it.
- Replacement requires behavioral contract compatibility, not merely matching signatures. Verify
  boundaries and outcomes (`make check`, `make check-mac`, `probe-cli`, `usecase`); do not equate
  green layer checks with complete correctness.

## Changes and evidence

Follow [the change procedure](docs/procedures/change-control.md) and
[verification workflow](docs/procedures/verification.md) before changing accepted constraints or
opening a PR. Keep proposed, accepted, implemented and verified claims separate. Do not bypass a
boundary to make a check pass. Report what was tested and what remains unknown.

This file (`AGENTS.md`, with `CLAUDE.md` as its byte-identical copy) is deliberately concise and
mostly static. **Any edit requires explicit maintainer approval of the proposed change.** Agent
self-approval is insufficient. Keep changing status, crate lists, detailed rules and history in
`docs/`. Routine work uses the documented change procedure without editing this file.
