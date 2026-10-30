# Milestones: Observer, then Commander

- Status: rough plan, one module per week, starting 2026-10-26
- Design: `docs/specs/2026-10-22-layered-architecture.md` (the boxes); ADR-0003 (attention
  buffer), ADR-0004 (acting through `act`)
- Replaces the version list in `docs/idea.md` § Roadmap as the order of work
- Tracked on GitHub: one milestone per week (M1–M5, plus Later) and the tracking issue #25

Tweakie has two halves. The **Observer** works out what the user is doing and gathers clean
context for it. The **Commander** hands that context to an agent that gets the work done. The
thinking stays with the agent (invariant 2).

## Names onto the boxes

The product names below are the ones we use in planning. The crates and the spec keep their names.

| Product module | Spec boxes | Crates |
|---|---|---|
| Observer · Attention capturer | Recorder, plus Hunter's Attention step | `tweakie-recorder`, `tweakie-hunter::attention`, `tweakie-inference` |
| Observer · Context grabber | Hunt tools, plus Hunter's Strategist and Executor | `tweakie-tools` (+ `tweakie-tool-*`), `tweakie-hunter::{strategist, executor}` |
| Observer · Context assembler | Hunter's Assembler | `tweakie-hunter::assembler` |
| Commander · Dispatch | Agent Bridge backends and its tool exposure, the Runtime's Job lane, the MCP server | `tweakie-agent-bridge`, `tweakie-runtime`, `tweakie-mcp-server` |
| Commander · Engines | Tweaker, Action engines, Guard | `tweakie-tweaker`, `tweakie-engines`, `tweakie-guard` |

## Milestones

Every milestone finishes with a use case under `usecases/` that passes on a Mac (AGENTS.md §7),
plus a status entry. Weeks run Monday to Sunday.

> Platform note (2026-10-28): the contributor working this plan is on Windows only, so the Mac
> checks in these milestones cannot be run here. They stay open as blocked items on their issues
> rather than being dropped; a Windows-runnable use case is the substitute evidence where one
> exists.

### M1 · Attention capturer: week of 2026-10-26

Recording is mostly built (#100, #120). This week finishes recording and adds the step that reads
the recording.

- [x] Recorder tails: the post tail and the return tail (1.5 s, or until focus comes back)
      (#128, #129, #130).
- [ ] Cursor crops: PR #143 implements the Windows side; macOS is follow-up #142.
- [x] Windows parity for the event track (PR #125).
- [ ] Attention: `AttentionClip` → `AttentionReport`. Local heuristics come first (dwell, the last
      meaningful interaction); #140 picks screens by dwell, but the `AttentionReport` resolver and
      the ambiguous-case vision call are not built.
- [ ] `tweakie-inference`: the first real client behind `infer::<T>` (PR #145).
- **Done when** an ask names what "this" refers to across a window switch, and replayed clips
  score it (spec §6 rule 13).

### M2 · Context grabber: week of 2026-11-02

- [ ] Fix the tool manifest: built-in tools use the MCP schema (spec §10).
- [ ] Grabbers: web page (DOM, URL with the user's session), PDF (path, page and text), Word and
      Excel (file read), video (URL, timestamp, transcript), images and screenshots (region crop,
      OCR), links.
- [ ] Strategist: `AttentionReport` + question → `HuntPlan`. The Executor runs the plan in parallel
      with budgets and replans at most once.
- **Done when** "explain this figure" on a PDF and "where is this place?" on a video each get the
  document or transcript, not just a screenshot.

### M3 · Context assembler: week of 2026-11-09

The core exists (#107): ranking, dedupe, budget.

- [ ] Redaction, trust tags, untrusted text fenced as data.
- [x] Drill-down handles stored in `tweakie-store::evidence_cache`, and `context.expand` (#179).
- [ ] Wire `Hunter::hunt` end to end, then switch the ask flow from `capture_context` to the Hunter
      in the Quick and Deep lanes.
- **Done when** the Deep lane's bundle fits its budget, carries no duplicates, and beats the raw
  `ContextPacket` on the existing use cases.

### M4 · Commander: Dispatch: week of 2026-11-16

- [ ] A JiuwenSwarm backend in `tweakie-agent-bridge`, beside Claude Code and the APIs.
- [ ] DeepSeek Harness: Tweakie as its external tool (#20) and DSH as a model backend over ACP
      (#22).
- [ ] The PPMA connector (#7).
- [ ] The Job lane: a detached run, progress shown in the panel or tray, the result written out,
      and the user notified.
- [ ] `tweakie-mcp-server`, so a dispatched agent can call `context.expand` and `context.hunt`.
- **Done when** "summarize the video I just watched" runs as a job and leaves a file.

### M5 · Commander: Engines: week of 2026-11-23

- [ ] Accept ADR-0004 first. It changes invariant 7.
- [ ] Guard: per-app grants, confirmation for irreversible actions, the e-stop and the audit log.
- [ ] Tweaker: the router over one or two borrowed engines (spec §10: licences), the inline and
      background executors, and the verifier.
- [ ] Inline helper: co-writing in the user's own editor through `act`, behind Guard.
- [ ] The DSH plugin and its plugin-market listing (#21).
- **Done when** an inline edit is proposed, confirmed, applied and verified, and it is in the
  audit log.

## Not in these five weeks

The ambient timeline (`docs/idea.md` v1, #18) and watch subscriptions (#19), voice input, more app adapters, Windows parity beyond
the Recorder, and action engines beyond the first ones.
