# Allowed dependencies: downward-only layer DAG

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted and enforced by CI (`make layers`, `scripts/ci_layers.py`).**

Dependencies point strictly downward. A crate may depend on workspace crates in lower
layers, never on one beside or above it. This applies across all Cargo dependency tables:
`dependencies`, `dev-dependencies`, `build-dependencies`, and target-specific dependencies.
Unlisted cross-crate imports fail `make check`.

---

## 1. Architectural layer hierarchy

```
L5 Edges:        ui · probe-cli · usecase · mcp-server
                        │
L4 Runtime:          ambient-rt
                        │
L3 Components:   probe · model-call · tweaker
                        │
L2 Capabilities: recorder · protocols · inference · engines
                        │
L1 Foundation:   driver (+ -macos, -windows) · guard · media-manager
                        │
L0 Shared:       contracts · common · rules
```

| Layer | Crates | Invariant |
|---|---|---|
| L0 Shared | `contracts`, `common`, `rules` | Foundation types and tables. No dependencies on L1–L5. Zero I/O or OS dependencies in `contracts` and `rules`. |
| L1 Foundation | `driver`, `driver-*`, `guard`, `media-manager` | OS abstraction, security policy, and persistence. Depends only on L0. |
| L2 Capabilities | `recorder`, `protocols`, `inference`, `engines` | Discrete platform capabilities and registries. Depends only on L1 and L0. |
| L3 Components | `probe`, `model-call`, `tweaker` | Hunter, Agent Bridge, Tweaker domain components. Depends on L2, L1, L0 through abstract ports. |
| L4 Runtime | `ambient-rt` | Session orchestration, composition root, and routers. Wires concrete L2/L3 types. Depends on L3, L2, L1, L0. |
| L5 Edges | `ui`, `probe-cli`, `usecase`, `mcp-server` | User interfaces, CLI tools, harnesses. Depends downward on L4, L3, L2, L1, L0. |

---

## 2. Allowed project edges table

| Consumer crate | Allowed workspace dependencies | Notes |
|---|---|---|
| `contracts` | `common` | Shared wire DTOs and boundary types; depend on neutral utilities only. |
| `common` | *(none)* | Primitives (clock, `Cancel` token) with no internal crate dependencies. |
| `rules` | `contracts`, `common` | Declarative configuration tables; zero network or file I/O in rules library. |
| `driver` | `contracts`, `common`, `rules` | OS driver trait definitions and policy types. |
| `driver-macos` | `driver`, `contracts`, `common`, `rules` | macOS platform driver implementation (same-layer edge to `driver`). |
| `driver-windows` | `driver`, `contracts`, `common`, `rules` | Windows platform driver implementation (same-layer edge to `driver`). |
| `guard` | `contracts`, `common`, `rules` | Capability evaluation, action budgets, and audit logging. |
| `media-manager` | `contracts`, `common`, `rules` | Conversation store, memory-only evidence cache, artifact blobs. |
| `recorder` | `driver`, `contracts`, `common`, `rules` | In-memory frame ring and interaction event track. |
| `protocols` | `driver`, `contracts`, `common`, `rules` | Read-only sensing tools and UI tree inspectors. |
| `inference` | `contracts`, `common`, `rules` | Structured LLM/VLM callers; zero dependency on UI or agent backends. |
| `engines` | `driver`, `guard`, `contracts`, `common`, `rules` | Action actuation engines behind Guard checks. |
| `probe` | `recorder`, `protocols`, `inference`, `driver`, `media-manager`, `contracts`, `common`, `rules` | **FORBIDDEN: `engines`**. Context probing is read-only by construction; `media-manager` is used only for the `EvidenceCachePort` trait re-export. |
| `model-call` | `inference`, `contracts`, `common`, `rules` | Agent providers and prompt renderers; no direct OS or engine calls. |
| `tweaker` | `engines`, `protocols`, `guard`, `contracts`, `common`, `rules` | Action intent routing and post-action sensor verification. |
| `ambient-rt` | `probe`, `model-call`, `tweaker`, `recorder`, `protocols`, `inference`, `engines`, `driver`, `guard`, `media-manager`, `contracts`, `common`, `rules` | Composition root and orchestration state machine. |
| `ui` | `ambient-rt`, `model-call`, `recorder`, `protocols`, `media-manager`, `guard`, `driver`, `driver-macos`, `driver-windows`, `contracts`, `common`, `rules` | Tauri frontend, system tray, window lifecycle. |
| `probe-cli` | `ambient-rt`, `probe`, `protocols`, `recorder`, `media-manager`, `driver`, `driver-macos`, `driver-windows`, `contracts`, `common`, `rules` | Headless diagnostic tool; `ambient-rt` supplies the MediaManager-backed `MediaPort`. |
| `usecase` | `ambient-rt`, `probe`, `model-call`, `recorder`, `protocols`, `media-manager`, `driver`, `driver-macos`, `driver-windows`, `contracts`, `common`, `rules` | Automated end-to-end evaluation harness. |
| `mcp-server` | `ambient-rt`, `contracts`, `common`, `rules` | External Model Context Protocol interface. |

---

## 3. Strict dependency invariants

1. **Down-only directionality:** No crate may depend on another crate in the same layer
   or a higher layer, except for the explicit same-layer edges:
   - `contracts` → `common`
   - `rules` → `contracts`
   - `driver-*` → `driver`
   - `protocols-*` → `protocols`
2. **Read-only probe isolation (`probe` never depends on `engines`):**
   Context hunting must never actuate the user's screen. Probing is read-only by
   construction. The `probe` crate cannot declare a dependency on `engines`.
3. **No sibling dependencies among components:**
   L3 components (`probe`, `model-call`, `tweaker`) never depend on one another.
   Communication flows upward via emitted events (`AgentEvent::ToolCall`) to `ambient-rt`,
   which orchestrates interactions.
4. **Third-party dependency isolation:**
   Third-party dependencies (e.g. `reqwest`, `serde`, `tokio`) must be declared directly
   by the consuming crate in its own `Cargo.toml`. No crate may rely on implicit transitive
   dependencies from workspace roots or sibling crates.
