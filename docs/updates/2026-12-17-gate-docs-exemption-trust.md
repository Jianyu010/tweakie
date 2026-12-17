- 2026-12-17 — **The docs-only review exemption covers record docs and trusted authors only
  (#609)**: with the repository now public, an outsider's PR that changed only files under
  `docs/` skipped the AI review and could merge automatically, including edits to the normative
  `docs/protocols/`, `docs/procedures/` and `docs/current-status.md` that `AGENTS.md` tells
  agents to follow. `review_exempt` in [scripts/ci_gate.py](../scripts/ci_gate.py) now applies
  only to a trusted author's PR (`OWNER`, `MEMBER`, `COLLABORATOR`) that changes only record
  docs under `docs/updates/`, `docs/status/`, `docs/lessons/` or `docs/research/`; every other
  docs change is reviewed, and an outsider's docs-only PR waits for a maintainer's review and
  `ready` like any outsider PR. [ADR-0014](adr/0014-gate-docs-exemption-trust.md) (proposed)
  amends ADR-0005 decision 4; [verification.md](procedures/verification.md) describes the rule
  and `scripts/tests/test_ci_gate.py` covers record docs, normative docs and outsiders.
  Closes #609.
