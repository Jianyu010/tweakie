- 2026-12-08 — **Snapshot lines expose the semantic actions a node reports (#512)**. A UI snapshot
  now carries, per node, the short action set its platform accessibility patterns advertise:
  `invoke`, `value`, `toggle`, `select`, `expand`, `collapse` and `scroll`. The set is rendered
  on the node line as `actions=invoke,value` and comes from pattern queries, not from the role,
  so an executor can choose a verb the node actually offers instead of trying each one. An empty
  set is unknown or unprobed and is documented as never meaning "unsupported"; the snapshot tool
  description tells the model the same.

  On Windows only interactive roles are probed — button, text field, link, list, list item, menu,
  menu item, check box, radio button and combo box. Each element is visited once per snapshot and
  probed at most once, inside the tree walk's existing 8 s budget; the deadline is checked before
  every cross-process pattern query and before each child `FindAll`, so no provider call outlives
  the budget. A probe the deadline cuts short reports no set but marks the tree truncated, and a
  node reached without budget keeps an empty set under the same truncated tree; neither case
  lets an unprobed node look complete. Non-interactive roles are not probed and report no actions. Exposing the
  ExpandCollapse pattern advertises both `expand` and `collapse`, because the pattern offers both
  directions; which one applies is a later state read's job. Probing only queries patterns — it
  never invokes, focuses, scrolls or writes. RadioButton and ComboBox gain explicit role
  mappings. macOS keeps the shared role vocabulary and interface and reports an empty action set,
  with probing deferred.

  A node with no printable stable identity is now rendered `(unaddressable)` instead of `[-]`, so
  the marker says what it means and is not confused with a missing value or a clipped field. The
  rest of the existing id, name and value caps are unchanged.

  `probe-cli node-actions` is the live gate: it snapshots the window in front and prints node,
  interactive, action-reporting and unaddressable counts plus a per-role action histogram, never
  a name, value or window title. Over a window holding a button, text field, check box, radio
  button and combo box, the live run reports `Button` with `invoke`, `TextField` with `value`,
  `CheckBox` with `invoke` and `toggle`, `RadioButton` with `invoke` and `select`, and `ComboBox`
  with `value`; the MenuItem reports `invoke`, `expand` and `collapse`, the List reports
  `scroll`, and no non-interactive node reports an action. Acceptance is also pinned by unit
  tests for the pattern-to-code mapping, the interactive-role set, the deadline gate, the
  action rendering and the `(unaddressable)` marker, plus the local format, lint, workspace test,
  layer, i18n and use-case gates. Action codes appear only on snapshot lines: the generic
  accessible-tree evidence and reader text keep their previous shape. The live gate counts an
  unaddressable node by the same rendered rule the snapshot uses, so its totals cannot diverge
  from the lines it validates.
  - Closes [#512](https://github.com/Jianyu010/tweakie/issues/512), part of #425, #210.
