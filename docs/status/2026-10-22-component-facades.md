- 2026-10-22 — **Facade crates `tweakie-hunter` and `tweakie-tweaker` (#53)**: the L3
  components of #50 exist as `api` facades with their `ports` traits and the module tree as empty
  submodules. `hunt`, `expand`, `act` and `confirm` return an `Unsupported` issue; nothing is
  hunted or changed, and the Hunter does not depend on the engines.
