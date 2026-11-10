# A green layer check proves only the encoded static boundaries

**Observed:** Layer check and workspace architecture across #50, #53, #191, and #192.

**Attempt:** implemented `scripts/ci_layers.py` (`make layers`, part of `make check`) to parse workspace `Cargo.toml` manifests and component `src/lib.rs` files directly with Python's standard library. It enforces that crate dependencies point strictly downward across L0–L5, that allowed same-layer exceptions follow explicit pairs (`contracts` → `common`, `rules` → `contracts`, `driver-*` → `driver`, `protocols-*` → `protocols`), that `probe` never imports `engines`, and that component crates in L1–L4 expose only `pub mod api;` as their public surface.

**Outcome:** static manifest and `lib.rs` scanning successfully caught upward and sideways crate imports and facade leaks in milliseconds without requiring a full Rust build on Linux CI runners. However, green static checks prove only what is encoded in manifests:
- They do not guarantee runtime state isolation; for example, an abandoned hunt could still attempt to insert items into `EvidenceCache` unless rejected by session-epoch checks (#4).
- They cannot prevent untrusted text captured from the screen or accessibility tree from escaping `<context>` prompt fences or forging XML attributes in provider requests (#4, #187).
- They do not verify whether L3 runtime implementations actually respect `contracts::Budget` token/time limits or respond promptly to `contracts::Cancel` signals.

**Lesson:** retain `make layers` as a fast structural gate, but never equate green static layer checks with behavioral boundary isolation. Pair static checks with negative unit tests (exercising fake `ports`, verifying session-epoch rejection in `EvidenceCache`, and testing prompt-injection escaping in `model-call/src/render.rs`) and end-to-end `usecase` runs.

**Evidence and limits:** `scripts/ci_layers.py`, `[package-dependencies.md](../protocols/package-dependencies.md)`, `[internal-boundaries.md](../protocols/internal-boundaries.md)`, and issues #4, #53, #177, and #187. Static analysis prevents dependency rot across workspace crates but cannot verify security, concurrency, or dynamic data sanitization.
