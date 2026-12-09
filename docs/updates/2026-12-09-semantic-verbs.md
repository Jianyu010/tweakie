- 2026-12-09 — **A snapshot node can be toggled, selected, expanded or collapsed, and a verb it
  does not advertise is refused (#518)**.
  `desktop.act` now accepts `invoke`, `set-value`, `toggle`, `select`, `expand` and `collapse`.
  The four new verbs act through the node's accessibility pattern — TogglePattern,
  SelectionItemPattern and ExpandCollapsePattern on Windows — and the driver re-locates the node
  by the identity the snapshot emitted before it looks the pattern up, so a verb never falls
  through to a different control.

  **Channel decision.** Every semantic verb is one accessibility-pattern call. None moves the
  pointer, types, pastes or writes the clipboard, and none focuses the target. Typing, pasting
  and key presses are a separate class of physical input and are not part of this tool.
  Document-level writes stay in the document workspace and do not become `act` verbs, and COM is
  not a general action channel. The receipt reports a focus change only when the snapshot and the
  post-action observation both read the target's focus and disagree; a quiet action that was not
  observed changing focus reports `focus_changed=false` rather than claiming anything by design.
  The tool description and the verb list in its schema say the same, so the model sees the
  channel and the verbs it may name.

  The snapshot already records which semantic actions each interactive node advertises.
  `ActTools` checks that record before Guard or the driver runs: a verb missing from a completed
  probe is refused as `Unsupported` with no side effect, no budget spent and no offer to act
  further. An empty set is unknown rather than unsupported — a platform that does not probe yet,
  a non-interactive role or a walk cut by its budget — so it falls through to the driver, which
  checks again after re-resolving the node by identity: a missing pattern is refused by name, so
  an outdated or incomplete snapshot cannot cause a guessed action.

  Verification reuses the action observation: after the result is reported, the driver re-reads
  only the acted verb's own state within the existing short deadline — the toggle state, the
  selection, or the expansion state — and the engine applies the verb's postcondition against
  the state the snapshot read before the action. `toggle` needs both sides known and a change;
  `select` needs the node selected; `expand` needs a non-collapsed state; `collapse` needs
  collapsed. An unknown state after the action leaves it unverified, never failed, and
  `dispatched` stays separate from `verified`. `text_changed` is still claimed only by a verified
  `set-value`. macOS compiles with the same interface and reports the four new verbs as
  `Unsupported` until its implementation follows.

  Unit tests cover the verb list and its round trip, the capability-to-verb mapping, pre-action
  refusal without a dispatch, a declared verb reaching the driver, each postcondition, and the
  focus comparison; the `cua-act` scenario gains checkbox, radio-button, tab and tree cases. The
  local format, lint, workspace test, layer, i18n and use-case gates pass. A Windows live run
  against a real window toggles a checkbox and selects, collapses and expands a tree node, each
  reporting its observed postcondition and `verified=true`. Selecting a second radio button in
  that app dispatched but the provider did not change its selection state, so the receipt
  reported `verified=false` with the postcondition false instead of claiming success; the app's
  hidden tab items were not exposed inside the bound window, so tab selection remains a
  documented use case rather than live evidence.
  - Closes [#518](https://github.com/Jianyu010/tweakie/issues/518), part of #425, #210.
