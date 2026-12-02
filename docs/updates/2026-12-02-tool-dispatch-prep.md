- 2026-12-02 — **P6 tool-dispatch prep (#460)**. The tool layer is ready for `act` without a
  behavior change: every tool name now comes from one `contracts::ToolName` catalog
  (`context.expand`, `desktop.snapshot`, `desktop.read`) used by the provider parse/echo, the
  specs, the dispatcher and the UI policy, so the three copies of each literal and the repeated
  "arguments did not parse" branches are gone. `ToolHost` is the one dispatch entry point and
  owns `ContextExpand` and `DesktopTools`; P6 adds the `act` handler beside them, not inside the
  desktop handler. `driver::SnapshotResolver` over a `SnapshotStore` resolves a `NodeRef` to the
  one current snapshot and node, which `desktop.read` uses today and `ActionTarget::Node` will
  reuse without engines depending on runtime state. No `act`, Guard, engine or boundary type
  changed; the P5 read-only surface is exactly as before.
  - Part of [#425](https://github.com/Jianyu010/tweakie/issues/425), #210; refs #458.
