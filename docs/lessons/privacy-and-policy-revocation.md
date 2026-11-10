# Privacy enforcement requires default-deny identity and atomic revocation across in-flight state

**Context:** privacy ship gate enforcement (ADR-0003, `docs/ops/2026-10-27-privacy-ship-gate.md`) and the transition from app exclusion deny-lists (#164) to default-deny allowlists (`CapturePolicy`, #177), alongside prompt injection defenses (#4, #187).

**Attempt:** initially filtered sensitive applications at capture time using process names and title deny-lists, relying on basic boundary checks when taking screenshots or harvesting window text.

**Outcome:** capture-time filtering alone failed to provide reliable privacy guarantees across several concrete failure modes:
1. Applications without canonical bundle identifiers or executable paths, as well as transient windows with unreadable accessibility focus, slipped through name-based exclusion filters (#164).
2. When a user revoked access or toggled an app off in Settings, previously captured frames and text already buffered in `Recorder`, cached in `EvidenceCache`, or staged in an active `Session` / in-flight `AskRequest` could still stream to an external AI provider or be replayed when resuming past turns from `ConversationStore` (#131, #177).
3. Untrusted screen text and DOM trees harvested from third-party applications could forge closing `</context>` XML tags or fabricate attributes, hijacking the provider prompt unless structurally escaped (#4, #187).

**Lesson:**
1. **Default-deny identity:** bind `CapturePolicy` strictly to verified, stable application identifiers (macOS bundle identifiers or Windows executable paths). An empty allowlist denies all capture; unidentified processes or unreadable focus states fail closed.
2. **Atomic revocation across state tiers:** stamp monotonic policy revision numbers onto every capture event. Any policy change must immediately flush the `Recorder` buffer, purge the in-memory `EvidenceCache` (minting a new session epoch so outstanding `h-<session>-<n>` handles expire as `IssueKind::Expired`), clear the active `Session`, serialize provider network dispatches with revocation checks, and forbid resuming persisted conversations from `ConversationStore` under a modified allowlist.
3. **Quarantine untrusted text:** treat all screen, accessibility, and DOM data as untrusted external payloads. Sanitize XML delimiters, tag closures, and marker strings in `model-call/src/render.rs` before assembling the prompt bundle.

**Evidence and limits:** `[invariants-and-privacy.md](../protocols/invariants-and-privacy.md)`, `[events-and-authority.md](../protocols/events-and-authority.md)`, [docs/ops/2026-10-27-privacy-ship-gate.md](../ops/2026-10-27-privacy-ship-gate.md), and issues #131, #164, #177, and #187. Verified by unit tests across `recorder`, `driver`, `driver-macos`, `driver-windows`, and `ambient-rt`. This addresses local capture and buffer isolation, not external model provider data retention.
