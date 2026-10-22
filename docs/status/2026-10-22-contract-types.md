- 2026-10-22 — **Boundary types in `tweakie-contracts` (#53)**: the types of the layered spec's
  §4 (`Issue`, `Budget`, `AttentionClip`, `AttentionReport`, `ToolManifest`, `HuntPlan`,
  `Evidence`, `ContextBundle`, `ActionRequest`, `ActionOutcome`, `TraceEvent` and the request,
  outcome and handle types around them) exist as serde values with no logic, and
  `tweakie-common` has a `Cancel` token. Nothing uses them yet.
