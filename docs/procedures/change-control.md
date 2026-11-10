# Change control

## Routine work

Work within accepted crate boundaries and protocols needs no ADR or `AGENTS.md` edit.
Use ordinary review and the checks appropriate to the change. Bug fixes start with a failing test.
Documentation clarifications may update topic files and navigation menus without changing
constitutional rules.

## Architectural and boundary changes

Propose an ADR in [docs/adr/](../adr/README.md) (using `docs/adr/template.md`) when changing an
invariant ([invariants-and-privacy.md](../protocols/invariants-and-privacy.md)), a crate layer or
dependency rule (`scripts/ci_layers.py`), a component facade signature or `contracts` boundary type,
a security/privacy guarantee, or the stack. Include the context, considered options, decision,
compatibility or migration consequences, verification, and rollback considerations.

Keep status `Proposed` until an authorized maintainer accepts it; agents never self-accept ADRs
(e.g., ADR-0004).

Upon acceptance or boundary change, update the canonical protocol in `docs/protocols/`,
`ARCHITECTURE.md`, and the relevant spec in the **same PR** so readers never have to replay all ADRs
to know current rules. Reference the ADR as rationale and identify superseded rules. Minor API
additions within an existing facade may proceed without an ADR, but changes to boundary signatures,
layer edges, or contract types always require the decision process.

An urgent exception requires explicit maintainer authorization, bounded scope, expiry/removal
conditions, and verification. Do not conceal exceptions in test ignores, dynamic workarounds, or
undocumented flags.

## AGENTS.md and CLAUDE.md protection

`AGENTS.md` is a concise, static constitution; `CLAUDE.md` is a byte-identical copy
(`cp AGENTS.md CLAUDE.md`).

Any edit to `AGENTS.md` (and consequently `CLAUDE.md`), including wording or link changes, requires
explicit maintainer approval of the proposed change. A request merely to implement an unrelated
feature is not approval to edit `AGENTS.md`. Approval must be recorded in the eventual PR or in an
explicit maintainer instruction covering the change.

Keep mutable status in `docs/current-status.md`, crate details in `docs/protocols/` and
`ARCHITECTURE.md`, and history in `docs/UPDATES.md` / `docs/updates/` (and `docs/status/`) so normal
repo evolution does not require constitutional edits. Do not add nested `AGENTS.md` files across
crates to evade this requirement.
