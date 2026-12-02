# ADR-0004: Agents act only through Tweakie's `act` tool, behind Guard

- Status: Accepted
- Date: 2026-10-22
- Accepted: 2026-12-02
- Canonical invariant text: `docs/protocols/invariants-and-privacy.md` §7. AGENTS.md no longer
  carries the invariant list after the #211 documentation governance change, so the ADR no
  longer rewords it.
- Spec: `docs/specs/2026-10-22-layered-architecture.md` (issue #50)

## Context

Invariant 7 keeps the Claude Code provider read-only: only `WebSearch` and `WebFetch`, no file or
command tools, no user settings, no session persistence. `docs/idea.md` principle 5 keeps new tools
read-only "until acting is designed".

The Tweaker is that design. It lets the agent change things on screen, inline or in the
background, through borrowed engines (AX, AppleScript and App Intents, CDP, cua-driver, delegated
computer-use loops). The question is *where* the agent gets that power:

- **Give the backend its own tools** (Claude Code's computer use or Bash, Codex's computer use).
  Each vendor then has its own permission model, nothing is in Tweakie's audit log, and a page the
  agent read could steer the agent into acting with no local check.
- **One Tweakie tool, `act`, behind a local policy.** The agent asks; Tweakie decides whether the
  request is allowed, routes it to an engine and verifies it.

## Decision

- An agent backend never gets raw OS, file or command tools from Tweakie. It acts only by calling
  Tweakie's `act(request)` tool, which the Agent Bridge exposes and the Runtime routes to the
  Tweaker.
- Every action passes through **Guard** (L1), called by the action-engine registry on every invoke,
  so neither the agent nor a component can skip it. Guard enforces per-app and per-capability
  grants, action budgets, a confirmation for irreversible actions (`NeedsConfirmation`, answered by
  the user in the panel), the e-stop and an append-only audit log.
- A *delegated* engine (an external computer-use loop) runs behind the same Guard: Tweakie grants
  it a scope and a budget, and the engine adapter enforces them.
- Hunting stays read-only by construction: Hunter cannot depend on the engines crate, and hunt
  tools may go no further than the `MutatesShadowView` side-effect class.
- The Claude Code provider keeps every other restriction it has today: no user settings, no hooks,
  no session persistence, and it is never offered `act`.

### Acceptance note (2026-12-02)

Accepted with the backend-neutral reading below. URL + API-key providers are the primary path;
their tool definitions travel as native tool declarations, so they need no MCP bridge. The Claude
Code MCP bridge is deferred until that path is stable. No backend gets raw OS, file or command
tools either way.

The governed-acting invariant now reads: "**Agents act only through Tweakie's `act` tool, behind
Guard** (ADR-0004). A backend gets no file, command or computer-use tools of its own; providers
receive only Tweakie's tool definitions. URL + API-key providers are the primary path. The Claude
Code provider remains a supported backend and keeps its restrictions: its own `WebSearch` and
`WebFetch` only, plus Tweakie's read-only tools once its deferred MCP bridge exists; it is never
offered `act`, has no user settings and keeps no session persistence."

## Consequences

- One permission model and one audit log for every backend, and the user's policy holds whichever
  agent is connected.
- Prompt injection from captured content cannot act on its own: an action still needs a grant, and
  an irreversible one needs the user's yes.
- Tweakie must expose its tools through each backend's own format. URL + API-key providers
  receive Tweakie's tool definitions natively (the primary path); a Claude Code MCP bridge is
  deferred until that path is stable. Each bridge must stay in step with the vendor's tool format.
- Some vendor capabilities (their own computer use, their own sandboxes) are only reachable as a
  delegated engine behind Guard, not natively; that is slower to wire up but keeps the policy local.
- Until the Tweaker is built, `act` does not exist and invariant 7 keeps holding as it is.
