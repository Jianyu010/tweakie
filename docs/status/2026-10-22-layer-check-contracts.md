- 2026-10-22 — **Rust layer check; `tweakie-contracts` and `tweakie-common` (#53)**:
  `scripts/ci_layers.py` (in `make check`) reads each crate's `Cargo.toml` and fails on a
  dependency that is not downward in the L0–L5 table of #50. `ContextPacket` moved from
  `tweakie-core` to `tweakie-contracts` and the clock helper to `tweakie-common`; no behavior
  changed.
