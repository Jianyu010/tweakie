# Names, crates and processes

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted crate layout on main (#191); multi-process sensing isolation proposed under RFC #198.**

**Tweakie** is the product, menu-bar companion, and repository. A Rust workspace
crate (`src/<name>`), a component public boundary (`pub mod api;`), and an operating
system process are separate architectural concepts. Do not infer process boundaries
or access permissions simply from directory structures.

---

## 1. Rust workspace crates (src/)

Every crate belongs to an architectural layer (L0–L5). Cargo workspaces enforce
layer hierarchy and prevent circular references.

| Layer | Crate | Intended responsibility |
|---|---|---|
| L0 | `contracts` | Canonical boundary DTOs, wire schemas, Probe IPC messages, router/presentation values; zero domain logic. |
| L0 | `common` | Domain-neutral utilities shared by two or more crates (clock, `Cancel` tokens, identifier minting). |
| L0 | `rules` | Declarative configuration tables (activation, debounce, budgets, persona, privacy) loaded from TOML/JSON. |
| L1 | `driver` | Cross-platform `OsDriver` trait: sensing, input, screen capture, secret storage, and `CapturePolicy` allowlists. |
| L1 | `driver-macos` | macOS implementation: `ScreenCaptureKit`, Accessibility APIs, `CGEventTap`, Keychain, proxy detection. |
| L1 | `driver-windows` | Windows implementation: `Windows.Graphics.Capture`, UI Automation, `WH_MOUSE_LL`, Credential Manager. |
| L1 | `guard` | Policy gates, per-app capability grants, confirmation tickets, action budgets, and append-only audit logging. |
| L1 | `media-manager` | Persistent conversation history and metadata log in separate SQLite WAL stores, memory-only `EvidenceCache`, and blob storage. |
| L2 | `recorder` | In-memory rolling frame buffer (dense 10 s, sparse 3 min) and 10-minute user interaction event track. |
| L2 | `protocols` | Read-only sensing tools (sensors snapshot, traced capture, UI tree inspection, media decoders). |
| L2 | `inference` | One-shot structured model calls (Anthropic Messages API, OpenAI-compatible chat endpoints) with forced tool schemas. |
| L2 | `engines` | Screen actuation engine implementations (AppleScript/App Intents, Accessibility, DOM/CDP, pixel computer use). |
| L3 | `probe` | Context intelligence: Attention analysis, Strategist planning, Executor ladder execution, and Context Assembler. |
| L3 | `model-call` | Agent provider bridge (Anthropic API, OpenAI, Claude Code headless), prompt rendering, answer streaming. |
| L3 | `tweaker` | Action intent normalizer, engine router ladder, execution runner, verifier, and undo tracking. |
| L4 | `ambient-rt` | Session runtime state machine, Quick/Deep lanes, cross-turn diffing, theme routing, presentation arbiter. |
| L5 | `ui` | Native Tauri tray application: global hotkey listener, floating ask panel window, and Settings view. |
| L5 | `probe-cli` | Headless CLI tool to test and inspect platform driver context captures and Recorder buffers. |
| L5 | `usecase` | Automated end-to-end integration and evaluation harness executing realistic user interaction scenarios. |
| L5 | `mcp-server` | Planned external Model Context Protocol server exposing Tweakie context tools to external agents. |

---

## 2. Component facades

Within layers L1 through L4, each crate (except platform drivers) publishes exactly
one public interface module: `pub mod api;`. 

Internal submodules remain private or `pub(crate)`. Callers import items strictly as
`tweakie_<crate>::api::...`. This guarantees that internal refactorings, adapter
replacements, and module restructuring do not break workspace consumers.

---

## 3. Process topology

Tweakie coordinates execution across three distinct process boundaries:

```
┌─────────────────────────────────────────────────────────────┐
│ 1. Desktop Companion Process (Tauri GUI + AmbientRT)        │
│   ui (Tauri WebView + Tray)                                 │
│   ambient-rt (Session Runtime, ThemeRouter, Presentation)    │
│   model-call (Agent Provider Bridge, Prompt Renderer)       │
│   tweaker (Action Router, Verifier)                         │
│   media-manager (Conversation Store, Evidence Cache)        │
│   guard (Capability Grants, Audit Log)                      │
└──────────────────────────────┬──────────────────────────────┘
                               │ Loopback TCP (length-prefixed JSON)
                               │ contracts::probe::ProbeMessage
┌──────────────────────────────▼──────────────────────────────┐
│ 2. Isolated Probe Subsystem Process                         │
│   probe (Attention, Strategist, Executor, Assembler)        │
│   protocols (Sensors, UI Tree, Adapters)                    │
│   recorder (In-Memory Dense/Sparse Frame Rings)             │
│   driver (OsDriver macOS/Windows native calls)              │
└─────────────────────────────────────────────────────────────┘
                               │ Subprocess stdio (sanitized)
┌──────────────────────────────▼──────────────────────────────┐
│ 3. External Subprocesses & Utilities                        │
│   claude (Claude Code CLI headless mode)                    │
│   probe-cli / usecase (Standalone verification binaries)    │
└─────────────────────────────────────────────────────────────┘
```

1. **Desktop Companion Process (`ui` + `ambient-rt` + `model-call` + `tweaker` + `media-manager` + `guard`):**
   The user-facing GUI application. Owns the menu-bar tray item, global keyboard shortcuts,
   floating chat panel, conversation persistence, and user confirmation modals. Operates as
   the composition root for runtime orchestration.

2. **Isolated Probe Sensing Subsystem (`probe` + `protocols` + `recorder` + `driver`):**
   To isolate native OS framework hangs, driver panics, accessibility stalls, and video
   memory allocation spikes, sensing runs out-of-process. Communication occurs over local
   loopback TCP (`127.0.0.1:<port>`) as 4-byte big-endian length-prefixed UTF-8 JSON frames
   of the `contracts::ProbeMessage` enum (serde_json), with a 32 MiB frame cap. Observations
   carry only `contracts::MediaRef` handles; a `MediaLocation::Memory` ref is
   producer-relative, so the companion process reads its bytes with the capability-negotiated,
   token-gated `FetchMedia`/`MediaChunk` exchange of
   [ADR-0008](../adr/0008-loopback-media-fetch.md). Chunks are bounded and base64-encoded, the
   Probe leases the item while a fetch reads it, and the consumer reassembles and re-homes the
   bytes in its own in-memory store; no fetch path writes pixels to disk. A crash or restart in
   the Probe subsystem does not kill the UI or lose conversation history.

3. **External Subprocesses & Standalone Binaries:**
   - `ClaudeCodeProvider` launches the local `claude` CLI as an isolated headless child
     process with sanitized environment variables, restricted toolsets, and no session leakage.
   - `probe-cli` and `usecase` execute as standalone CLI binaries for diagnostic inspection
     and automated CI evaluation.
