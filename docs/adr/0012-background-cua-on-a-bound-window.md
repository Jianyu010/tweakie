# ADR-0012: Background CUA acts only on a bound window, behind an explicit mode

- Status: Accepted
- Date: 2026-12-10
- Accepted: 2026-12-11
- Refs: #540, #466, #468, #488, ADR-0004, ADR-0011

## Context

`desktop.act` acts inline today. Every dispatch in `src/ambient-rt/src/harness/act.rs` passes
`ActMode::Inline`; `ActionGate::check` in `src/ambient-rt/src/harness/desktop.rs` runs
`check_binding` and then `check_foreground`; and `Engines::invoke` in `src/engines/src/api.rs`
already hands the mode to `Guard::check` and to the audit line. `ActMode` and
`ActionGrant.mode` exist in `src/contracts/src/action.rs`, and `src/guard/src/grants.rs`
already matches a grant by app + verb + exact mode, but no production path can reach
`Background`: the tool has no mode input and every call site hardcodes inline.

"Background" here means acting on the bound app's window while another window is in front:
no focus steal, no pointer move, no raising the target. It does not mean a background thread,
an asynchronous task, a minimized Tweakie, or an invisible operation. It is a new act and
capture exception, so the user must be able to see it and stop it. `inline` keeps its current
meaning and foreground rule.

Five questions gate any implementation: who chooses the mode, which verbs may run in the
background, how a background request is authorized and confirmed, what the user sees, and what
happens on conflict or failure.

## Decision

### 1. The model requests the mode explicitly; the default is inline

- `desktop.act` accepts an optional `mode` (`inline`, the default, or `background`). The model
  states it. The runtime never infers it from focus, app type, verb, history or a heuristic; an
  unknown value is `Unknown`, not a guess. Parsing lives beside the existing `desktop.act`
  argument parser in `src/model-call/src/tools.rs`.
- One action is one `desktop.act` call. A task is one `AgentRun`, which today performs at most
  one write, and a bounded batch will later carry several actions. `mode` is optional on every
  call, and an omitted mode is always parsed as `inline`; it is never copied from an earlier
  action or from the run. The first action fixes the run's mode, every later call must name the
  same mode explicitly, and a different mode is refused, so a run never mixes inline and
  background. Omitting the mode in a background run therefore means inline and is refused as a
  mismatch, not resolved from history. A task that needs the other mode is a new run.
- Guard matches app + verb + mode exactly (`ActionGrant.mode` and `grants::lookup`). A grant with
  no mode covers inline only. A background grant never accepts an inline request and an inline
  grant never accepts a background one. Authorization for one mode is not authorization for the
  other.

### 2. Background verbs are the focus-independent semantic verbs only

Allowed in the background: `invoke`, `set-value`, `toggle`, `select`, `expand`, `collapse`,
`scroll`, `scroll-to`.

Never in the background: `type`, `paste`, `key`, `focus`. Text input and keyboard synthesis
depend on focus and the input method, their effects are global, and their failure is not
recoverable by re-reading the tree; they stay inline-only. `focus` is not model-facing.

### 3. Authorization and confirmation

- A first background request with no covering grant returns `NeedsAuthorization`, and the panel
  shows one card that names the background mode, the app and the verb, with a session or always
  scope (the existing card and `Guard` flow). A denial runs nothing and spends no budget.
- After a session or always grant, later background actions are not confirmed again. The action
  budget, the visible indicator, the panel entry and the audit remain. A verb the policy marks
  irreversible keeps its per-action confirmation ticket.
- A denial is not a fallback trigger. Nothing is retried and nothing runs inline automatically.
  The model may, in a later run, explicitly request `inline`; that request meets the inline grant
  and the foreground rule on its own.

### 4. Visibility while a background action runs

- The tray shows a background-operation indicator while the action is active; the panel lists
  each step with its mode; the append-only audit writes one line per action carrying `verb`,
  `app`, `mode=background` and the outcome. The audit never carries content, keys or arguments.
- The e-stop and a grant revocation stop background and inline alike and take effect before the
  next action.
- Default deny stands: with no background grant, no background action runs. There is no standing
  mode that silently switches behavior.

### 5. Conflicts and failure are optimistic, then refuse

Before dispatch the action is validated against the state the decision was made from:

- the node still resolves from the same snapshot reference (never remapped by position);
- `value`, `enabled`, `selected` and `expanded` match that snapshot (the request carries the
  expected state and the driver compares it after locating the node);
- the window still exists and the process id and start time are not reused;
- the session idle gate says the user has not just typed or clicked.

Any mismatch is `NotDone` with an explicit note: no retry, no overwrite, no fallback to inline.
UI Automation has no compare-and-swap, so the check and the Invoke still have a TOCTOU window,
and `idle_time` is session-wide, not attributable to the target app. This record states both as
known misjudgement bounds and prefers refusal.

## Consequences

- Background capability is reachable only by an explicit model request plus an exact-mode grant;
  default deny and the user's ability to stop it survive.
- `ActMode` already flows through the guard, the engine registry and the audit. The foreground
  rule becomes mode-conditional: background skips `check_foreground` and keeps `check_binding`
  (allowlist, pause, process identity, window identity) and the e-stop. Every hardcoded
  `ActMode::Inline` dispatch site in `ActTools` must pass the parsed mode instead.
- The mode is not a permission. Selecting `background` grants nothing; `Guard` still decides the
  app, the verb, the mode and the budget.
- Background read is a separate capture exception; this record does not open it. Its first cut,
  when a later change opens it, reads only the bound window through the existing binding and
  evidence trail; that change states how the read is made visible and stoppable (recorded at
  acceptance, 2026-12-11).
- The window-listing tool, the conflict-check implementation and batch behavior are separate
  work. This record promises no code or UI.
- macOS compiles the same interface and reports background as `Unsupported` until a platform
  adapter exists; live evidence for this round is Windows only.

## Unresolved

- A minimized target window is not treated as background; UIA may expose a stale tree, so it
  starts refused rather than guessed. A later record may define a safe subset.
- Editing an existing grant's verbs or mode from Settings is deferred; the policy file remains
  hand-editable and a new grant comes from the card.
- A batch spanning both modes is not allowed; batches stay single-mode until there is measured
  need.
- Menus and popups that live in another window, and cross-app acting, are outside this record.
