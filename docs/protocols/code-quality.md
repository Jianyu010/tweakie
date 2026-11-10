# Code quality and contract discipline

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted Rust workspace standards and contract discipline.**

Code in Tweakie adheres to strict standards for type safety, maintainability, cross-platform
cleanliness, and behavioral consistency.

---

## 1. Rust standards and workspace lints

- **Rust 2024 edition:** All workspace crates use Rust edition 2024 (`edition = "2024"`).
- **Workspace lints and `-D warnings`:** Code must compile cleanly across all target platforms
  (Linux CI, macOS, Windows) under `-D warnings` in Clippy.
- **Formatting:** Code must be formatted with `rustfmt` using workspace defaults:
  `cargo fmt --all --check` must pass in CI.
- **Asynchronous cleanliness:** Async functions must never perform blocking file or network
  I/O on runtime worker threads. Use `tokio::task::spawn_blocking` where blocking operations
  are unavoidable.

---

## 2. Contracts discipline and data validation

Types defined in `src/contracts` serve as authoritative cross-subsystem boundaries:

1. **Plain serialization types:** Structs and enums in `contracts` are pure data carriers
   (`Serialize`, `Deserialize`, `Clone`, `Debug`, `PartialEq`). They contain no business logic,
   I/O routines, or runtime state.
2. **Explicit units and epochs:**
   - Durations are represented in milliseconds (`u64`) or explicitly typed standard durations.
   - Timestamps are RFC 3339 UTC strings or `SystemTime`.
   - Policy revisions and epochs use monotonic `u64` sequence counters.
3. **Token estimation in quarter-tokens:** Text evidence is costed using quarter-token
   estimation (`estimate_tokens` in `contracts::evidence`): approximately 4 Latin characters
   per token, and 1 token per non-ASCII/CJK character (#109). Producers must not invent custom
   token scales.
4. **Untrusted text fencing and sanitization:** Untrusted screen content (AX names, OCR text,
   browser DOM text) must be marked `Trust::Untrusted`. Prompt renderers
   (`model-call/src/render.rs`) sanitize and fence this content within strict XML tags
   (`<context>` and `<item>`), escaping attribute injections and tag terminators to prevent
   prompt injection attacks.

---

## 3. Cohesion over premature scaffolding

- **No empty boilerplates:** Do not create deep directory hierarchies with one empty struct
  or trait per file. Group related functions and types into cohesive, readable modules.
  Approximately 300–500 lines per file serves as a natural refactoring guide.
- **Unbuilt facades return structured issues:** Facades under construction (`guard`,
  `engines`, `tweaker`) must return `Issue::unsupported("<crate>.<method>")`. Never invent
  dummy mock data or panic with `todo!()` or `unimplemented!()` in production paths.

---

## 4. Behavioral compatibility on replacement

When replacing or refactoring an architectural component (e.g. migrating `ConversationStore`
from `history.json` to SQLite WAL, or moving Probe from in-process function calls to loopback
gRPC):

1. **Preserve semantics:** The replacement must satisfy all existing behavioral invariants,
   including allowlist bindings, lease expiration, error types, cancellation handling, and
   data redaction.
2. **Transport transparency:** Changing the communication transport (in-memory vs loopback
   gRPC) must not alter the meaning or ordering guarantees of messages.
3. **Verification obligation:** Architectural migrations must be accompanied by unit tests
   verifying edge cases and end-to-end `usecase` tests demonstrating feature parity.
4. **Data migration:** Upgrades to persistence schemas require backward-compatible readers
   or automated migration paths for existing user data in user application directories.
