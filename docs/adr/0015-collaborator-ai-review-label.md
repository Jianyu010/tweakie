# ADR-0015: The `ai-review` label replaces the `ready` override; external PRs are merged by a person

- Status: Proposed; amended by the external PR governance policy (#642: automatic fork review within scope and the narrow public-docs auto-merge route; manual `ai-review` remains the collaborator override)
- Date: 2026-12-18
- Amends: [ADR-0005](0005-ai-review-gate.md) decisions 3 and 5;
  [ADR-0014](0014-gate-docs-exemption-trust.md) (outsider wording)
- Refs: #615

## Context

ADR-0005 decision 3 made an outsider's PR wait for a maintainer's review and `ready`, and decision
5 made `ready` (repository role `admin` or `maintain`) a gate override that skipped the AI review.
Once the repository was public, that left two gaps from an outsider's seat:

1. A collaborator with the `write` role — the role every writer has — could not add `ready`; an
   outsider's PR stopped at `merge-gate pending` with no way for a writer to move it.
2. `ready` bypassed the AI review. The review is the only review, so skipping it is the wrong
   lever: what an outsider's PR needs is for the AI review to start, and for a person to decide
   the merge at the end.

Only two roles are in use: the owner and writers. The repository has no branch protection or
rulesets by design: writers merge PRs.

## Decision

1. **Two roles.** Owner (repository admin) and writers (`write`); no separate maintainer tier.
2. **`ready` is removed.** No label turns the gate green without the AI review. `merge-gate` goes
   green only through the automatic route: tier-1 checks pass, a clean OpenCode review of the head
   with every finding answered (only a trusted author's record-docs-only PR is exempt, ADR-0014).
3. **`ai-review` starts the review of an outsider's PR.** A PR whose author is not `OWNER`,
   `MEMBER` or `COLLABORATOR` is not reviewed until a collaborator (repository role `write`,
   `maintain`, or `admin`) adds the `ai-review` label. The gate then dispatches
   `opencode-review.yml` for a head that has no review run yet, as it does for a trusted author's
   PR; a review run that ended with no review is re-run by the sweep (ADR-0005 decision 2). A
   label added by anyone else is removed with a comment saying why.
   - The label persists across commits: each head is reviewed for itself (the review is bound to
     the head's marker and run-name), so a multi-round review needs no re-labelling. Removing the
     label returns the PR to its unreviewed pending state.
   - The docs-only exemption (ADR-0014) does not apply to outsiders: with `ai-review`, an
     outsider's docs-only PR is reviewed.
4. **An outsider's PR is merged by a person.** The automatic merger (`scripts/ci_merge.py`) merges
   only PRs whose author is trusted (`OWNER`, `MEMBER`, `COLLABORATOR`). A green gate on an
   outsider's PR leaves it for a collaborator to merge. Trusted authors' PRs keep the automatic
   route unchanged.
5. **Trusted authors' PRs are unchanged.** A trusted author's PR is reviewed and merged
   automatically as before; adding `ai-review` or any other event re-evaluates it through the same
   automatic route.

## Consequences

- An outsider's PR has two guards: a collaborator adds `ai-review` to start the AI review, and a
  person merges at the end.
- A collaborator with `write` can move an outsider's PR; no admin-only label is needed.
- No branch protection or ruleset is added: the merge step for outsiders is the merger's trust
  check, not a GitHub rule.
- A green that the old `ready` override posted is not merged; the sweep re-judges it under the
  new rule.
- `scripts/ci_gate.py` (`REVIEW_LABEL`, `COLLABORATOR_ROLES`, `review_requested`, `UNTRUSTED`)
  and `scripts/ci_merge.py` (`Pull.trusted`) enforce the rule; `LABELING.md`,
  `.github/workflows/{gate,gate-queue}.yml`, `docs/procedures/verification.md` and the scripts
  tests describe it. `ready` is removed from the label manifest.
