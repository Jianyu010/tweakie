# Component facades, ports and internal boundaries

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted and enforced (`make layers`, ADR-0004, #50, #53).**

Within each crate, architecture boundaries enforce loose coupling, explicit authority,
and straightforward unit testing. Internal structure follows four mandatory patterns:

---

## 1. One facade per component (`pub mod api;`)

Every component crate in layers L1 through L4 (with the exception of `driver` and its
platform implementations) exposes exactly one public item in its `src/lib.rs`:

```rust
// In src/<crate>/src/lib.rs
pub mod api;

// All other modules are private or pub(crate)
mod engine;
mod storage;
```

- **Enforcement:** `scripts/ci_layers.py` (`make layers`). If any public struct, enum,
  trait or submodule other than `api` is declared in `src/lib.rs`, CI fails.
- **Consumption:** External callers import items exclusively via `tweakie_<crate>::api::...`.
  The `api` module acts as a curated boundary re-exporting only stable types and entry points.
- **Encapsulation:** Internal modules, helper structs, and wire details remain `pub(crate)`
  or private. Internal refactorings do not ripple across the workspace.

---

## 2. Ports, not siblings (dependency inversion)

L3 components (`probe`, `model-call`, `tweaker`) must never reference or depend on sibling
components, nor may they name concrete L2 capability types directly. Instead:

- **Ports defined locally:** Each component defines the abstract traits it requires in a
  local `ports` module (e.g., `probe::api::Ports` defines `ModelPort`, `ToolRegistryPort`,
  `RecorderPort`, `EvidenceCachePort`).
- **Injected at composition roots:** Concrete adapters are instantiated and injected by
  `ambient-rt` or the binary composition root (`ui`, `usecase`).
- **No direct sibling calls:** If an agent in `model-call` requests context expansion or screen
  action, it does not call `probe` or `tweaker`. It yields an event (such as
  `AgentEvent::ToolCall`), which `ambient-rt` receives and routes to the appropriate component.
  Components yield values or events; the runtime coordinates outcomes.

```
┌──────────────┐                  ┌──────────────┐
│ probe (L3)   │                  │ tweaker (L3) │
└──────▲───────┘                  └──────▲───────┘
       │ Ports trait                     │ Ports trait
┌──────┴─────────────────────────────────┴───────┐
│              ambient-rt (L4)                   │
│  Wires concrete L2 adapters to L3 port traits  │
└──────────────────────┬─────────────────────────┘
                       │ Calls facade APIs
         ┌─────────────┴─────────────┐
         ▼                           ▼
┌──────────────────┐       ┌──────────────────┐
│ recorder (L2)    │       │ engines (L2)     │
└──────────────────┘       └──────────────────┘
```

---

## 3. Separation of domain rules, data types and I/O

- **L0 `contracts`:** Holds plain serialization DTOs and boundary data types (e.g.,
  `ContextPacket`, `Evidence`, `Issue`, `Budget`, `ProbeMessage`). No network calls,
  filesystem I/O, or OS handles are permitted in `contracts`.
- **L0 `rules`:** Holds declarative policy and routing tables (`RuleSet`, `ActivationRules`,
  `DebounceRules`, `BudgetRules`, `PrivacyRules`). Rules are pure deterministic data loaded
  from TOML or JSON and validated in memory.
- **Adapters implement I/O:** Network operations, disk writes, and operating system API calls
  belong strictly in L1 foundation crates (`driver`, `media-manager`, `guard`) or L2 adapters.
- **Pure domain logic:** Decision framing, token estimation, diff generation, and context
  assembly execute deterministically against in-memory data structures without hidden side-door
  I/O.

---

## 4. Composition roots and startup cleanliness

- **Explicit assembly:** Crates do not instantiate global state or self-initialize background
  threads on module load. Importing a Rust module performs zero startup I/O.
- **Composition roots:** Only `ambient-rt` (for runtime subsystems) and the application binaries
  (`ui/src/main.rs`, `probe-cli/src/main.rs`, `usecase/src/main.rs`) construct concrete types,
  bind OS drivers, and start background workers.
- **No circular callbacks:** Handlers and adapters pass messages through typed channels or return
  concrete futures. Bidirectional references and back-imports into coordinators are strictly
  forbidden.
