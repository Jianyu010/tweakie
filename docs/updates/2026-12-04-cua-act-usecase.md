- 2026-12-04 — **P6 acceptance use cases (#470)**. `usecases/cua-act/` covers the one action
  tool end to end: default-deny grants, the confirmation card, the quiet engine's receipt, a
  stale reference, and the e-stop with its audit. The runner gains an `act` step, so a case can
  drive the same dispatcher, `Guard` and engine ladder a model's tool call takes: a
  default-deny `PolicyStore`, an append-only `AuditLog` and a snapshot store under the run's
  temp directory, no binding to the user's real app or grants. The step passes only when the
  tool result carries exactly one issue, of the named kebab-case `IssueKind`, and reports
  nothing dispatched, so a wrong or extra refusal fails the step instead of passing it.
  `ref-stale` becomes the scenario's first runnable case (`probation`, weekly, macOS): with no
  snapshot in the store the reference expires before a rung runs, which proves the refusal path
  on any machine without a test app; the other three cases stay documented with notes naming
  what blocks them (a snapshot over a test app, a policy fixture, a confirm/dismiss step, a
  stop step). `scripts/ci_usecases.py` validates the step's keys and issue kinds, and the
  use-case spec (§5.1) documents the step and its present limits.
  - Part of [#425](https://github.com/Jianyu010/tweakie/issues/425), #210; refs #466, #468.
