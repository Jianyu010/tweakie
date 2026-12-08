- 2026-12-08 — **A node's platform state is readable without guessing (#514)**. A snapshot node
  now carries a bounded state alongside its action set: `selected`, `expanded` (expanded /
  collapsed / partially expanded / leaf), `toggled` (on / off / indeterminate) and `value`. Each
  facet is filled only when the platform's accessibility pattern exposes it and the read
  succeeds; an absent facet is unknown, never `false` and never an empty default. A value read
  keeps the reader's password guard: a control the provider marks as a password never has its
  value read or rendered.

  The snapshot walk reads state for the interactive roles it already probes, once per node,
  through the same pattern lookup, inside the existing 8 s tree-walk budget with the deadline
  checked before every provider call and before each child walk. A text field's value reuses
  the value the node reader already read, so state adds no second value read for it; other
  value-bearing nodes read it once, capped at the same 2 048 characters as an action's value
  re-read. Non-interactive roles are not probed and report no state. Snapshot lines render the
  known facets (`selected` / `unselected`, `expanded` / `collapsed` / `partially-expanded` /
  `leaf`, `toggled=on|off|indeterminate`, and a value for non-text-field nodes), and
  `desktop.read` lists them; the generic accessible-tree evidence and reader text keep their
  previous shape.

  A quiet action's result carries the target node's state, but reads only what the action
  consumes: `set-value` reads back the target's value, and that read fills both
  `observed_value` and the state's `value` facet; `invoke` reads nothing, because the action is
  already applied and no unbudgeted provider call should follow it. There is no whole-tree
  re-read, no screenshot and no focus change, and a failed read leaves its facet unknown. A
  post-action verdict that needs more facets will add them with its own budget. Windows
  implements the probing; macOS keeps the shared interface and an unknown state with probing
  deferred.

  `probe-cli node-state` is the live gate: it snapshots the window in front and prints node,
  interactive and state-reporting counts plus a per-role facet histogram, never a name, value or
  window title. Over a live window with a check box, radio button, text field, combo box and a
  tree, the check box reports `toggled` and no `selected` facet, the radio button reports
  `selected` and no `toggled` facet, the text fields and the combo box report a `value`, the
  tree control reports `expanded`, and a plain button reports none of the facets — the absent
  facet is unknown, not `false`. Acceptance is also pinned by unit tests for
  the pattern-to-state mapping, the unknown defaults, the probe deadline cut, the snapshot and
  detail rendering, and the live gate's counting, plus the local format, lint, workspace test,
  layer, i18n and use-case gates.
  - Closes [#514](https://github.com/Jianyu010/tweakie/issues/514), part of #425, #210.
