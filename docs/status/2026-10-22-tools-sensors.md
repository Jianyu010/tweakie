- 2026-10-22 — **Context capture lives in `tweakie-tools::sensors` (#53)**: `tweakie-core` is
  gone; `capture_context` moved unchanged to the new L2 crate `tweakie-tools`, whose `api` module
  is its only public surface. `tweakie-app` and `tweakie-probe` call
  `tweakie_tools::api::capture_context`.
