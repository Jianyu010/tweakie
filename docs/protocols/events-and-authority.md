# Events, authority and failure semantics

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted pre-UI capture, tail semantics, default-deny policy, and action gate (ADR-0003, ADR-0004, #128, #177).**

Tweakie coordinates asynchronous sensing, user attention capture, external agent
streaming, and screen actuation. Strict event sequencing and failure contracts ensure
deterministic, secure behavior across all interactions.

---

## 1. Pre-UI capture and tail settlement

To ensure the agent receives the exact context the user was looking at, context is
captured *prior* to rendering any Tweakie interface:

```
User presses global hotkey (⌃⌥T / Ctrl+Alt+T)
  │
  ├─ 1. Instant capture: take snapshot of frontmost app, selection, URL, and screen
  │     (or freeze the Recorder's in-memory dense/sparse attention buffer)
  │
  ├─ 2. Display UI: show floating ask panel window; user types question
  │
User submits question
  │
  ├─ 3. Grace & return tail:
  │     - 0.75 s grace window (allows focus to return to original application)
  │     - 1.5 s return_tail recording (blocks or waits until focus returns or timeout)
  │     - Attach return_tail to ContextBundle
  │
Agent streams answer
  │
  └─ 4. Post tail:
        - Cancellable post_tail watcher tracks user actions after answer completes
        - Feeds next turn's diff baseline if user asks a follow-up
```

- **Invariants:** Neither the rolling buffer nor return/post tails are written to disk.
  Tweakie's own windows are filtered out of all captured frames.

---

## 2. Default-deny capture policy and revocation (#177)

Context acquisition operates on a strict default-deny basis:
- **Stable app identifiers:** Only applications explicitly enabled in Settings by stable
  platform identifier (macOS bundle ID, Windows executable path) are captured.
- **Empty policy denies all:** An empty allowlist denies every app. Unrecognized or
  anonymous window owners are denied by default.
- **Monotonic policy epochs:** Every change to the allowlist increments a monotonic
  revision epoch.
- **Immediate revocation:** When permissions are revoked or modified:
  1. Any in-flight capture referencing the old epoch is discarded immediately.
  2. The `Recorder` wipes its dense and sparse frame rings.
  3. `EvidenceCache` purges all stored items and invalidates outstanding handles.
  4. Active `Session` context and replayed turns are cleared.
  5. The final provider network dispatch is serialized against the policy lock so that
     no newly-revoked context can be transmitted over the wire.

---

## 3. Action authority and verification ladder (ADR-0004)

External agents possess no direct execution authority. Agents request actions solely
through Tweakie's `act` tool:

```
Agent emits ActionRequest
  │
  ▼
Guard::check (L1)
  │  - Validates action against per-app capability grants
  │  - Checks action budget (invocations, rate limits)
  │  - Evaluates reversibility
  │
  ├─ Irreversible / High Impact ──► User Confirmation (ConfirmTicket)
  │                                    │ Approved
  ▼                                    ▼
ActionEngine Invocation (L2 via Tweaker L3)
  Ladder: App Intent / AppleScript ──► AX ──► DOM (CDP) ──► Pixel Computer Use
  │
  ▼
Sensor Verifier (L2 sensors, not Hunter)
  │  - Re-reads screen state / AX tree to verify intended change occurred
  │
  ▼
Guard::record (L1)
  └─ Appends verified outcome to immutable audit log
```

- **Separation of intent from outcome:** An `ActionRequest` is an intent. It is never
  reported as complete until the post-action sensor verification succeeds.
- **User confirmation:** Irreversible actions (deletions, sending emails, payments, external
  API calls) must yield a `ConfirmTicket` requiring explicit user approval before execution.
- **Mode (ADR-0012):** every requested action carries an explicit `inline` (the default) or
  `background` mode. Guard matches a grant by app, verb and exact mode; a background grant covers
  nothing inline and vice versa. A background action reads and acts only on the bound window,
  never changes focus or the pointer, and is refused without a matching grant. Text input, paste
  and keys remain inline-only.

---

## 4. Failure, budget and cancellation semantics

Tweakie follows the principle that **errors are notes, not exceptions**:

- **Budget and cancellation tokens:** Every fallible or long-running facade method accepts a
  `Budget` (time deadline, max tokens, spend) and a `Cancel` token.
- **Partial results with structured issues:** Methods return what was gathered alongside
  `Vec<contracts::Issue>`. A missing sensor or permission produces a degraded packet rather
  than a panic:
  - `Issue::downgraded`: Returned lower tier evidence due to budget or latency constraints.
  - `Issue::over_budget`: Target budget or token limit was reached; items were truncated.
  - `Issue::cancelled`: The user closed the panel or cancelled the operation.
  - `Issue::expired`: An `EvidenceCache` handle (`h-<session>-<n>`) was requested after
    session termination.
  - `Issue::unsupported("<crate>.<method>")`: Facade method is not yet implemented.
  - `Issue::tool_failure`: An underlying sensing or actuation tool failed, with recorded spend.
- **No panics:** Production code must never call `unwrap()` or `expect()` on fallible OS
  handles, user inputs, or external network streams.
