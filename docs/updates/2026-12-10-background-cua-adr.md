- 2026-12-10 — **The background CUA decision record is written (#540)**:
  [ADR-0012](adr/0012-background-cua-on-a-bound-window.md) is `Proposed`. "Background" means
  acting on the bound app's window while another window is in front — no focus steal, no pointer
  move, no raising the target — not an asynchronous or invisible task.

  The model requests the mode explicitly on `desktop.act` and the default stays `inline`; the
  runtime never infers it. One run declares one mode, every later action must repeat the same
  mode explicitly, and a mismatched or omitted mode is refused so inline and background never
  mix silently. Guard matches app + verb + mode
  exactly, so an inline grant never covers a background action and vice versa. Only the
  focus-independent semantic verbs may run in the background; typing, pasting, key presses and
  focus stay inline-only.

  A first background request raises the existing authorization card, which names the background
  mode; a denial runs nothing and spends no budget. After a session or always grant, later
  actions are not confirmed again unless the verb is irreversible, and the action stays visible
  through the tray indicator, the panel entry and one audit line per action, with the e-stop and
  revocation always available. Declining background never falls back to inline; the model may
  explicitly request inline in a later run.

  Pre-dispatch checks compare the target, its value/enabled/selected/expanded state, the window
  and process identity, and the session idle gate; any mismatch is `NotDone` with a reason, no
  retry and no overwrite. The record states the TOCTOU and session-wide-idle limits instead of
  promising a stronger guarantee. Background reads, the window-listing tool, conflict-check code
  and batch behavior are not opened by this record; background implementation waits for the ADR
  to be accepted.
  - Refs [#540](https://github.com/Jianyu010/tweakie/issues/540).
