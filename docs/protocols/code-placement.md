# Where new code goes

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted placement rules across workspace crates (src/*), usecases and docs.**

When introducing a new capability, data type, or refactoring existing logic, consult
this placement matrix. Placing code in the wrong layer or crate breaks the layer DAG,
violates privacy invariants, or causes CI failures under `make check`.

---

## 1. Responsibility placement matrix

| New responsibility | Crate / Directory location |
|---|---|
| Cross-crate DTOs, wire schemas, Probe IPC messages, router/presentation types | `src/contracts/src/` |
| Declarative policy/routing tables (activation, debounce, budgets, persona, privacy) | `src/rules/src/` |
| Pure domain-neutral utilities (monotonic clock, `Cancel` token, string helpers) | `src/common/src/` |
| OS platform driver traits, `CapturePolicy`, abstract primitives | `src/driver/src/` |
| macOS-specific APIs (`ScreenCaptureKit`, Accessibility, `CGEventTap`, Keychain) | `src/driver-macos/src/` |
| Windows-specific APIs (`Windows.Graphics.Capture`, UI Automation, `WH_MOUSE_LL`, Credential Manager) | `src/driver-windows/src/` |
| Security allowlists, capability grants, action budgets, confirmation, audit logging | `src/guard/src/` |
| Conversation persistence (`history.json`/SQLite WAL), `EvidenceCache`, blob storage | `src/media-manager/src/` |
| Rolling attention buffer (dense 10 s, sparse 3 min) and user interaction event track | `src/recorder/src/` |
| Context sensing tools (sensor snapshots, traced capture, UI tree inspection, media decoders) | `src/protocols/src/` |
| Structured one-shot LLM/VLM calls with schema extraction | `src/inference/src/` |
| Action execution engines (AppleScript/App Intents, Accessibility, DOM/CDP, pixel computer use) | `src/engines/src/` |
| Attention heuristics, Strategist hunt planner, Executor ladder, Context Assembler | `src/probe/src/` |
| Agent provider adapters (Anthropic API, OpenAI, Claude Code CLI), prompt rendering, answer streaming | `src/model-call/src/` |
| Action intent normalization, engine router ladder, execution runner, post-action verifiers, undo log | `src/tweaker/src/` |
| Session state machine, Quick/Deep lanes, cross-turn diffing, theme routing, presentation arbiter | `src/ambient-rt/src/` |
| Tauri desktop frontend, tray menu, floating ask window, Settings view, UI hotkeys | `src/ui/src/` (and `src/ui/ui/`) |
| Headless CLI tool for driver and probe diagnostics | `src/probe-cli/src/` |
| Deterministic and judge-evaluated end-to-end integration use cases | `usecases/` and `src/usecase/src/` |
| Repository hygiene, gatekeeper, autolabeling, layer checking, bundle scripts | `scripts/` |
| Architectural Decision Records, normative protocols, formal specs, status logs | `docs/` (`adr/`, `protocols/`, `specs/`, `status/`) |

---

## 2. Placement principles

1. **Prompts live with the caller:** Prompt templates, system instructions, and JSON schemas
   belong in the module asking the question. Agent bridge prompts reside in
   `model-call/src/prompt.rs`; one-shot extraction prompts belong in `inference/src/`.
2. **Zero I/O in shared L0 crates:** `contracts` and `rules` never initiate disk writes, network
   connections, or OS API calls. They define serializable data structures and pure functions.
3. **No secret OS side-doors:** Operating system interactions (display queries, window titles,
   mouse hooks, keychain access) must pass through `driver::api::OsDriver`. Never call platform
   C-bindings or native APIs directly from higher-layer components.
4. **Hunting is read-only by construction:** Read-only context tools reside in `protocols` and
   are planned by `probe`. Code that clicks, types, modifies files, or alters screen state belongs
   exclusively in `engines` behind `tweaker` and `guard`.
5. **UI strictly isolated to `ui`:** Frontend logic, HTML/CSS/JS assets, and Tauri webview
   invocations belong exclusively in `src/ui`. All underlying business logic must remain
   headless, portable, and testable on Linux runners without GTK or display servers.
