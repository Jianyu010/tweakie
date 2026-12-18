- 2026-12-18 — **The `ready` override is replaced by a collaborator `ai-review` label; external
  PRs are merged by a person (#615)**: with the repository public and the AI review the only
  review, `ready` both bypassed the review and required `admin` or `maintain`, so a `write`
  collaborator could not move an outsider's PR past `merge-gate pending`. `ready` is removed: no
  label turns the gate green without the review. An outsider's PR (`author_association` not
  `OWNER`, `MEMBER` or `COLLABORATOR`) stays pending with a message telling maintainers that a
  collaborator can add `ai-review`; the label persists across commits, dispatches
  `opencode-review.yml` for each head, and removing it returns the PR to pending. A label added
  by anyone outside repository role `write`, `maintain` or `admin` is removed with a comment.
  `scripts/ci_merge.py` merges only trusted authors' PRs; an outsider's green PR is merged by a
  person. Trusted authors' PRs are unchanged. [ADR-0015](adr/0015-collaborator-ai-review-label.md)
  (proposed) amends ADR-0005 and ADR-0014; [LABELING.md](../LABELING.md) and
  [verification.md](procedures/verification.md) describe the rule; `scripts/tests/test_ci_gate.py`
  and `scripts/tests/test_ci_merge.py` cover it.
