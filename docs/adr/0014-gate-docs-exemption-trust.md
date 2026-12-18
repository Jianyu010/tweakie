# ADR-0014: The docs-only review exemption covers record docs and trusted authors only

- Status: Proposed; amended by [ADR-0015](0015-collaborator-ai-review-label.md) (proposed: an
  outsider's PR is reviewed once a collaborator adds `ai-review` and is merged by a person)
- Date: 2026-12-17
- Amends: [ADR-0005](0005-ai-review-gate.md) decision 4 (the docs-only review exemption)
- Refs: #609

## Context

ADR-0005 decision 4 exempted docs-only PRs from the AI review: a PR that changes only files under
`docs/` outside `docs/adr/` needs no review (`review_exempt` in `scripts/ci_gate.py`). The
exemption was written while the repository was private, so every author was a member.

The repository is now public. An outside contributor's PR that changes only files under `docs/`
passes `check` and `hygiene` (a docs edit breaks neither), gets a green `merge-gate` and is
merged automatically with no human or AI review. The covered files are not all harmless:
`docs/protocols/`, `docs/procedures/` and `docs/current-status.md` are the documents `AGENTS.md`
requires agents to read and follow as authority, so a merged edit to them changes what later
contributors and agents treat as the rules.

## Decision

1. The exemption applies only to trusted authors: `OWNER`, `MEMBER` or `COLLABORATOR`. An
   outsider's docs-only PR is not reviewed automatically; it is reviewed once a collaborator adds
   `ai-review` (ADR-0015) and is merged by a person, like every other outsider PR.
2. The exemption covers only record-type docs: `docs/updates/`, `docs/status/`, `docs/lessons/`
   and `docs/research/`. Changes to any other `docs/` file (protocols, procedures, specs, plans,
   ops, i18n, ADRs, `docs/current-status.md`, guides) are reviewed.

## Consequences

- A member's PR that changes only updates, status, lesson or research records still merges
  without a review round; a member's PR that changes normative docs now waits for one OpenCode
  review, as code PRs do.
- An outsider's PR, docs-only included, is not exempt: it needs a collaborator's `ai-review`
  label, an AI review and a person's merge (ADR-0015).
- `review_exempt` and its tests in `scripts/tests/test_ci_gate.py` enforce the rule;
  `docs/procedures/verification.md` describes it.
