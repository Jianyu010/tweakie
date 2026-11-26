- 2026-11-26 — **Settings uses one card, row and save vocabulary (#387, part of #383)**: a new
  `settings-ui.js` owns the shared presentation rules. Each form snapshots its last accepted
  values, enables Save only while dirty, disables it in flight, and reports `Saving…` / `Saved` /
  the error in its own footer save bar. Background `focus` and `rules-changed` refreshes no longer
  need per-page dirty flags: they apply server state only while the form is clean. Rule
  violations map through each field's `data-rule-key` instead of hand-kept id tables, mark the
  field with `aria-invalid` and an inline error, open the owning disclosure, and focus the first
  one; a live preview marks fields without moving focus. Immediate switches and selects share one
  path that disables the control while pending, reverts on failure, and replaces `alert()`. Model
  endpoint and key, Usage's kept card, Proactive tuning and Advanced now save from their footer;
  General, Language, Activity switches, Shortcut and permission grants use the immediate path. No
  rule key moved or changed and no backend behaviour changed. Refs #387, #383.
