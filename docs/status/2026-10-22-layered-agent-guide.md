- 2026-10-22 — **Agents get the Rust layout and its rules; `make check` enforces the facade
  (#69)**: AGENTS.md §6.2 says where Rust code goes, the downward-only and one-`api` rules, ports,
  "errors are notes" and how to add a crate; `ARCHITECTURE.md` §7 shows the layers and the Rust
  ask flow. `scripts/ci_layers.py` now also fails when an L1–L4 component crate's `lib.rs` has a
  public item other than `pub mod api;`, and `make check-mac` runs the new `make rust` (fmt,
  clippy, tests).
