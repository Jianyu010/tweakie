# Layered architecture: Hunter, Tweaker and the session runtime

- Status: Proposed (issue #50); the crate layout is built (#53), the components are facades only
- Date: 2026-10-22
- Decisions: ADR-0003 (rolling attention buffer), ADR-0004 (agents act only through `act`)
- Feeds: #27 (`area/*` labels follow the component split in §3)

This spec states the target component design: the boxes, the layers they sit in, what each one
owns, and the APIs between them. `ARCHITECTURE.md` describes the code as built today; it changes
when the code does. The crate layout of §9 is built (#53, PRs #54–#61): every crate exists,
the moves are done and the layer check runs in `make check`. The new components are facades only:
each unbuilt method returns an `Unsupported` issue (§6 rule 8), so none of the behavior in §1,
§5 and §7 exists yet.

## 1. The workflow

Tweakie has two halves. The **Hunter** finds out what the user means; the **Tweaker** changes
things on screen. The thinking stays with the agent backend (Claude Code, Codex, the Anthropic
API, any MCP client): Tweakie owns context and hands.

1. **Attention.** A rolling, in-memory buffer of the last seconds to minutes (frames plus an event
   track) is turned into a report of what the user was looking at and what "this" refers to; on a
   follow-up it also sees where the user went after the previous answer (a post tail). Where the
   user goes right after asking (a return tail) arrives while the hunt runs, so it is not hunted:
   it reaches the agent as its own labelled block beside the bundle (§5, ADR-0003). One
   screenshot of the frontmost window is not enough: the last click may have been incidental, and
   five Safari windows look alike.
2. **Strategy.** A model turns the attention report and the question into a hunt plan, choosing
   steps from a catalog of hunt tools.
3. **Hunt.** The plan's steps run: screenshots, AX and DOM reads, path-based file reads, scrolling
   a shadow copy of a document, transcripts and speech recognition for long videos, and, when
   needed to pin down the referent, web search. The catalog grows over time.
4. **Assembly.** Evidence is ranked, deduplicated, compressed to a budget, redacted and tagged with
   its provenance and trust, and rendered as a context bundle with drill-down handles.
5. **Answer.** The agent answers with that bundle and can pull more through Tweakie's tools.
6. **Act** (Tweaker). When the agent wants to change something, it asks Tweakie's `act` tool. The
   Tweaker routes the request to a borrowed engine, inline or in the background, behind a policy
   the agent cannot override, and verifies the result.

## 2. Layers

Dependencies point downward only. A box never calls a box in its own layer or above it.

```
L5 EDGES        ┌ Ask panel (Tauri) ┐ ┌ Triggers (hotkey, voice) ┐ ┌ MCP server (out) ┐ ┌ probe CLI ┐
                          │ commands ↓   ↑ event stream
L4 RUNTIME      ┌──────────────────── Session Runtime  (orchestrator + composition root) ───────────────┐
                │ session state machine · lanes (quick / deep / job) · budgets · cancel · tool-call router  │
                └────────┬───────────────────────────┬─────────────────────────────┬─────────────────┘
L3 COMPONENTS   ┌──── Hunter ─────────┐     ┌──── Agent Bridge ────┐     ┌──── Tweaker ──────────┐
                │ Attention           │     │ backend adapters     │     │ Intent normalizer     │
                │ Strategist          │     │ (Claude Code, Codex, │     │ Engine router (ladder)│
                │ Hunt executor       │     │  Anthropic API, MCP) │     │ Executor: inline / bg │
                │ Assembler           │     │ Tweakie tool exposure│     │ Verifier · Undo log   │
                └─────────┬───────────┘     └──────────┬───────────┘     └──────────┬────────────┘
L2 CAPABILITIES ┌ Recorder ┐ ┌ Hunt tools (registry) ┐ ┌ Inference (VLM/LLM) ┐ ┌ Action engines (registry) ┐
                │ ring buf │ │ sensors · fetchers ·  │ │ structured one-shot │ │ intents/AppleScript · AX ·│
                │ + events │ │ media · app adapters  │ │ model calls         │ │ CDP/DOM · cua · delegated │
L1 FOUNDATION   ┌ OsDriver (sense + act primitives) ┐ ┌ Guard (policy, grants, audit) ┐ ┌ Store ┐ ┌ Secrets/Config ┐
L0 SHARED       ┌ contracts (boundary data types) ┐ ┌ common (errors, ids, clock, tracing, retry) ┐
```

| Layer | Role |
|---|---|
| L5 Edges | How a user or another program reaches Tweakie. No domain logic. |
| L4 Runtime | Runs one session end to end; the only place that knows concrete types and wires them. |
| L3 Components | The three domain components. Each is one facade over private sub-modules. |
| L2 Capabilities | Pluggable things the components use: registries of tools and engines, model calls, the recorder. |
| L1 Foundation | The OS behind one trait, plus policy, storage and secrets. |
| L0 Shared | Data types that cross boundaries, and utilities with no domain logic. |

## 3. Components

### L3 Hunter

| Sub-module | Owns | Never does |
|---|---|---|
| Attention | `AttentionClip` → `AttentionReport`: ranked focus hypotheses and the referent of "this". Local heuristics first (dwell per window and region, last meaningful interaction); a vision model only when they are ambiguous. | Choose tools. |
| Strategist | `AttentionReport` + question → `HuntPlan`: a small DAG of catalog steps, each with a reason, a budget and a stop rule. Until the model-backed planner lands (#53), the Quick lane's plan is deterministic: one step per tier the catalog provides, in ladder order, each carrying the tier its manifest declares. | Run anything. The plan is data, validated against the catalog and Guard. |
| Executor | Runs the plan's steps in order (a fallback ladder cannot run its rungs in parallel) with timeouts and returns `Evidence[]`; replans at most a bounded number of rounds (default 1, later). Stops at the first tier it is sure of, keeps a low-confidence item and tries the next rung, and records `Downgraded`, `OverBudget` and `Cancelled` for every rung it could not use (`2026-10-30-context-item-schema.md` §2). | Call action engines. Hunter does not depend on that crate. |
| Assembler | Ranks, dedupes, compresses to budget, redacts and trust-tags evidence into a `ContextBundle` with drill-down handles. It ranks by the item's declared `tier` and never guesses one; which tier to try, and what to try after an empty or unsupported one, is the Executor's decision. Untrusted text is fenced as data (`2026-10-30-context-item-schema.md`). | Talk to the agent. |

### L3 Agent Bridge

Opens a session with the backend, streams its answer, and exposes Tweakie's tools to it:
`context.expand(handle)`, `context.hunt(goal)` and `act(request)`. It grows out of the
`AgentProvider` interface, now in `crates/tweakie-agent-bridge`. It **never runs those tools
itself**: a tool call is emitted upward as an `AgentEvent::ToolCall`, and the Runtime routes it.

### L3 Tweaker

A router, a policy check and a verifier over borrowed engines, not a computer-use engine of its own.

| Sub-module | Owns |
|---|---|
| Intent normalizer | Turns an `ActionRequest` into the engine-neutral form the router reads. |
| Engine router | The fallback ladder: app intent or AppleScript → AX → DOM (CDP) → pixel computer use. Every result reports the rung it used. |
| Executor | Runs inline (the user's foreground window, visible cursor) or in the background (background windows, a headless browser, a virtual display). |
| Verifier | Senses again through L2 sensors (never through Hunter) and checks that the effect happened. |
| Undo log | Records what was changed and how to reverse it, where an engine can. |

It never decides *what* to do; the agent does.

### L2 capabilities

- **Recorder**: the rolling attention buffer (ADR-0003), memory only. A dense tier (the last ~10 s
  of changed frames, at most ~2 fps, on the display under the cursor; other displays get one frame
  every 2 s only when they change), a sparse tier (the last ~3 min, only frames tied to an event)
  and an event track (the last ~10 min: focus changes, clicks with the AX element under them,
  scrolls, selection and URL changes, dwell per window). Frames, focus changes, clicks and
  scrolls carry their `DisplayId`; frames of other displays are thinned first. Each frame is a downscaled JPEG,
  plus a full-resolution crop around the cursor on the display under it. It also records the tail
  after the user leaves Tweakie: 1.5 s, or until focus comes back. It records and selects nothing:
  the Runtime times the tails, Attention picks the frames.
- **Hunt tools**: a registry of `HuntTool`s, each with an MCP-shaped `ToolManifest`. Families:
  sensors (screenshot, region crop, AX tree, DOM, file read), fetchers (web search, URL fetch with
  the user's session), media (transcript, speech recognition, keyframes) and app adapters
  (YouTube, PDF, IDE). Third-party MCP servers plug in with the same manifest schema.
- **Inference**: structured one-shot model calls for Attention, Strategist and Assembler, e.g.
  `infer::<T: Schema>(prompt, images, budget, cancel) -> T`. Can be small, local or cheap models.
  Conversations belong to the Agent Bridge, not here.
- **Action engines**: a registry of `ActionEngine`s. *Primitive* engines take click, type and
  set-value calls (cua-driver, AX MCP servers, CDP/Playwright, AppleScript and App Intents).
  *Delegated* engines take a goal and run their own loop (Claude or Codex computer use, Agent S).

### L1 foundation

- **OsDriver**: today's `crates/tweakie-driver` trait, extended with the act primitives
  (`perform`, `ui_tree`), and the OS's manual HTTP(S) proxy (`system_proxy`), which the runtime
  hands to the agent backend (`api::system_proxy`).
- **Guard**: per-app and per-capability grants, budgets, confirmation for irreversible actions,
  the e-stop and an append-only audit log. The L2 registries call it on every invoke, so no caller
  can skip it (ADR-0004).
- **Store**: conversation history, the in-memory evidence cache for drill-down handles, settings.
  History never holds pixels; the cache holds full items (images included) for one session, never
  on disk, and is cleared on a session switch.
- **Secrets/Config**: the Keychain (Credential Manager on Windows) through `OsDriver`, and config.

## 4. APIs between boxes

Each component crate exposes one facade, its only `pub` surface; everything else is `pub(crate)`.
These facades are the whole API between components:

```rust
Recorder::new(driver: Arc<dyn OsDriver>) -> Recorder; start(); stop(); is_recording() -> bool
Recorder::snapshot(window: Duration) -> AttentionClip   // the before part, frozen at the hotkey
Recorder::tail(kind: TailKind, left_at: SystemTime, length: Duration, cancel: Cancel) -> AttentionTail
Hunter::hunt(req: HuntRequest, budget: Budget, cancel: Cancel) -> HuntOutcome  // bundle, issues, trace
Hunter::expand(handle: EvidenceHandle, budget: Budget, target: TargetModel) -> HuntOutcome
AgentBridge::open(spec: SessionSpec) -> AgentSession
AgentSession::send(turn: UserTurn) -> Stream<AgentEvent>        // Text | Status | ToolCall | Done
AgentSession::reply(id: ToolCallId, result: ToolResult)
Tweaker::act(req: ActionRequest, mode: ActMode, budget: Budget) -> ActionOutcome
Tweaker::confirm(ticket: ConfirmTicket) -> ActionOutcome
```

The **contracts** crate (L0) holds only the types that cross a boundary: `AttentionClip`,
`AttentionReport`, `HuntPlan`/`HuntStep` (a step names its tool and the `Tier` that tool
declares), `ToolManifest` (name, input schema, declared `Tier`, side-effect class),
`Evidence` (handle, `Tier`, content, provenance
with `CaptureMethod` and `Confidence`, `Trust`, `Redaction`, cost, token estimate), `ContextBundle`,
`ActionRequest`, `ActionOutcome`, `Budget`, `TargetModel` (image capability and per-image token
estimate), `Issue` and `TraceEvent`. The evidence item's schema is
`2026-10-30-context-item-schema.md`.

A child never calls its parent and siblings never call each other; anything that needs another
box comes back as a return value or stream event, and the Runtime routes it:

```rust
// The agent wants more context mid-answer: the Bridge emits, it does not call Hunter.
AgentEvent::ToolCall { id, call: TweakieTool::Expand(handle) }
// Runtime: hunter.expand(handle, budget, target) → session.reply(id, result)

// The Tweaker needs the user's yes: it returns, it does not call the panel.
ActionOutcome::NeedsConfirmation(ticket)
// Runtime → panel → user confirms → tweaker.confirm(ticket)
```

## 5. One ask, through the boxes

1. A trigger fires. The Runtime takes `Recorder::snapshot` *before* any Tweakie UI appears, then
   shows the panel.
2. The user submits a question. The Runtime opens or continues an `AgentSession`, picks a lane
   (§7) and calls `Hunter::hunt` on the clip (Attention → Strategist → Executor → Assembler), all
   at once. The clip carries a post tail from the previous turn, if any, so Attention sees it.
3. At the same time the Runtime settles the tail (ADR-0003): if focus leaves Tweakie within
   0.75 s of submit, it calls `Recorder::tail` (1.5 s from leaving) on a blocking task, so the
   hunt keeps running; otherwise there is none, and the first later leave is recorded as a post
   tail for the next follow-up turn.
4. The question is sent once **both** the bundle is ready and the tail is settled (the grace
   passed with no leave, or the tail was recorded). The grace runs alongside the hunt, so in the
   Quick lane (about 1–2 s) and the Deep lane it adds no wait. The hunt does not wait for a return
   tail and Attention is not re-run: the Runtime sets the tail as the bundle's `return_tail`, and
   the Agent Bridge renders it as its own labelled block, "where the user went after asking" (the
   focus target as text plus the tail's last frame), fenced as untrusted data (§6 rule 10). The
   Runtime holds one image's price back from the hunt's budget so the frame still fits; the
   block's text (at most eight one-line events) is bounded and appended after the fit.

   On a follow-up in the same conversation the Runtime sends only what changed in the
   description-backed text: the session keeps the previous finished turn's description in memory,
   and after the hunt it replaces the metadata and selection items with a line diff when the app,
   window and URL are the same, the capture is at most 120 s later, the previous description was
   not clipped, the lines both descriptions share are still in the same order, and the diff is
   under 60% of the full text and cheaper in tokens than the text it replaces (the assembler's
   estimate, #109). Images are always resent, and every reset — a new conversation, a resume, a
   changed view, a long gap, a reordered description — sends the full text. The baseline is never written to disk; the diff item
   is cached like any other, so it can be expanded.

   > The Runtime starts the hunt beside the grace (#4, slice D): the packet captured before any
   > Tweakie UI is the hunt's seed (metadata, selection, recent activity, earlier screens, the
   > post tail) and its current screen is the screenshot rung, so `hunter::api::hunt` returns the
   > bundle while the tail settles. The provider renders it with the return tail as its own
   > block; `v0_bundle` remains for callers with no Hunter (the use-case runner).
5. While the answer streams, `ToolCall` events are routed: `context.*` to Hunter, `act` to
   Tweaker, each with what is left of the session budget.
6. On `Done` the Runtime saves the turn (question, answer, text description of the context; never
   pixels) to the Store.

## 6. Rules

1. **One facade per component.** Internals are `pub(crate)`; other crates see only the facade.
2. **Clear boundaries.** Every box has an "owns" and a "never does" (§3). If describing a box
   needs "and also", split it.
3. **Downward only, no sideways calls.** A box may hold and call boxes below it, never one beside
   or above it. Enforced by the crate graph: Cargo rejects cycles, and a layer check in
   `make check` (`scripts/ci_layers.py`) reads each crate's `Cargo.toml` directly, with no cargo
   on the CI runner, and compares every dependency (normal, dev, build, per-target) against the
   layer table of §9, so a sideways or upward import fails CI. Three same-layer edges are
   allowed, each an implementation over what it builds on: `tweakie-contracts` → `tweakie-common`,
   `tweakie-driver-*` → `tweakie-driver` and `tweakie-tool-*` → `tweakie-tools`. One downward
   edge is forbidden: `tweakie-hunter` → `tweakie-engines` (rule 6). A crate missing from the
   table fails the check too.
4. **`contracts` and `common` are separate.** `contracts` holds boundary data types; `common`
   holds utilities with no domain logic. Code moves down into either only when two or more
   components need it.
5. **Values cross boundaries, not references.** Contract types are immutable, serde-serializable
   and versioned, so any box can later move out of process (a sensor in a helper process, a tool
   as an MCP server) without changing its API.
6. **Reading and acting are different types.** `HuntTool` and `ActionEngine` are separate traits
   in separate crates, and Hunter cannot depend on engines: the read-only property of hunting is
   structural.
7. **Every manifest declares a side-effect class and the tier it provides**: `Pure`,
   `ReadsUserState`, `MutatesShadowView` or `Mutates`, and one `Tier` so the plan can put the
   tool on the ladder without guessing from its name. Hunter may use up to `MutatesShadowView`:
   it may scroll a copy of a document in a hidden window or headless browser, never the user's own
   window.
8. **Partial results plus issues, never a hard failure.** Every stage returns what it has and an
   `Issue` for what it lacks (today's `captureIssues`, generalised).
9. **Budgets and cancellation flow down.** Every facade call takes a `Budget` (time, tokens, cost,
   actions) and a cancel token; a callee never spends more than it was given.
10. **Provenance, trust and redaction on every evidence item.** Every item states them; none has
    a default, so a new producer cannot omit the decision. Content from pages, documents and
    images is `Trust::Untrusted`: it reaches the agent fenced as data, never as instructions
    (`2026-10-30-context-item-schema.md`).
11. **Only the composition root knows concrete types.** All wiring lives in the Runtime and the app
    binary; components see traits and registries.
12. **Telemetry is the only upward channel.** Boxes emit `TraceEvent`s to a one-way sink, which
    powers a "what Tweakie saw and did" view. It never carries control flow.
13. **Every L3 box is testable with fake L2s**, and recorded attention clips replay as an eval set
    for Attention and Strategist.

## 7. Lanes

The full pipeline before the first token is too slow for "how do you like this?". The Runtime
picks a lane per session; the boxes are the same, only budgets and skipped steps differ.

| Lane | What runs | Budget |
|---|---|---|
| Quick | Attention heuristics; no Strategist, or one model call doing attention and plan together; the agent expands lazily | about 1–2 s before the agent starts |
| Deep | The full pipeline with bounded replanning | seconds to tens of seconds |
| Job | Deep, detached; the result is written out and the user notified | minutes |

The Strategist plans first and then executes, with bounded replanning, rather than running a
free loop: it keeps latency, cost and the audit trail predictable.

## 8. Tweakie and the agent backend: the locality rule

- **Tweakie hunts what only this machine can see**: the screen, local files, logged-in sessions,
  background windows, what happened in the last few seconds.
- **The agent researches the world**: web search, general knowledge, reasoning, code it runs in
  its own sandbox.
- Tweakie searches or fetches the web only to pin down the referent ("which video is this?") or
  when the content needs the user's own session. Otherwise it passes the URL as a handle and the
  agent fetches it.
- Hunting can be lazy: a lean bundle up front, and `context.expand` / `context.hunt` for more.

## 9. Mapping onto the crates

| Layer | Crates | Moved from (#53) |
|---|---|---|
| L0 | `tweakie-contracts`, `tweakie-common` | `tweakie-core::packet` (`ContextPacket`, the minimal `ContextBundle` until the Hunter is built) and `tweakie-core::time`; the §4 types are new |
| L1 | `tweakie-driver` (+ `-macos`, `-windows`), `tweakie-guard`, `tweakie-store` | the driver crates as they were; `tweakie-agent::conversation` → `tweakie-store::history`; Guard is a facade |
| L2 | `tweakie-recorder`, `tweakie-tools` (+ `tweakie-tool-youtube`, …), `tweakie-inference`, `tweakie-engines` | `tweakie-core::capture` → `tweakie-tools::sensors` (the Quick lane's sensor set); the others are facades |
| L3 | `tweakie-hunter`, `tweakie-agent-bridge`, `tweakie-tweaker` | `tweakie-agent` → `tweakie-agent-bridge`; Hunter and Tweaker are facades with their ports |
| L4 | `tweakie-runtime` | `crates/tweakie-app/src/session.rs` |
| L5 | `tweakie-app` (Tauri), `tweakie-mcp-server` (not created yet), `tweakie-probe` | as they were |

`tweakie-core` and `tweakie-agent` no longer exist. `ARCHITECTURE.md` §1 lists what each crate
holds today.

The Swift app this spec left in place was removed later (ADR-0006).

## 10. Open questions

- The tool catalog is MCP-native from day one (built-in tools use the same manifest schema as
  third-party servers): confirm, and pick the manifest fields.
- How the Strategist is evaluated before it gates real asks (replayed clips, §6 rule 13).
- Which engines to wrap first for the Tweaker ladder, and their licences (avoid AGPL perception
  bundles).
- Windows equivalents for the Recorder's event track and for background acting.
