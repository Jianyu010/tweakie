- 2026-10-22 — **The ask panel's session lives in `tweakie-runtime` (#53)**: `Session`,
  `PanelState` and `TurnView` moved unchanged from `tweakie-app` to the new L4 crate
  `tweakie-runtime` (`session`, behind its `api` facade); `lanes`, `budget`, `router` and
  `wiring` are empty modules.
