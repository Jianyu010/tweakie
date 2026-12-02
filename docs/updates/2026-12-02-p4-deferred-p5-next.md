- 2026-12-02 — **P4 Job lane deferred; P5 read-only CUA is next (#425)**. The user-facing
  background-answer queue is out of the current sequence: a single-attention chat does not need a
  parallel Job list, and the Job lane's runtime pieces (cancel, progress, notification, artifacts,
  accounting) return only when a real long task or background exclusive CUA exists. The P4 design
  is kept as reference; D4.1–D4.7 are not active decisions, and P4 is no longer a gate for P5.
  P5 starts next from its identity/snapshot scope: `desktop.snapshot` / `desktop.read` reuse the
  driver and reader read path but add the node identity and staleness rules that P6 needs.
  `docs/plans/2026-12-01-p0-p6/` (P4 detail, overview, README, roadmap, P5 precondition) and
  [current status](../current-status.md) are updated. Documentation only; no production behavior
  changes. Refs #210, #425.
