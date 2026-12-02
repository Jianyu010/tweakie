- 2026-12-02 — **Accessibility node identity for P5 (#451)**. `contracts` gains `NodeId`,
  `SnapshotId` and `NodeRef`; a reference is only meaningful inside the snapshot that produced
  it. `driver::UiNode` gains `id: Option<NodeId>` and `id_is_fallback`: a node with only a
  positional name is marked, so a later read can refuse it instead of mapping by position.
  - Windows UIA reads `RuntimeId` first, then `AutomationId` plus role and accessible name. macOS
    AX reads `AXIdentifier`, then `AXDOMIdentifier`. A repeated identifier inside one tree is
    demoted to a marked positional fallback so two nodes never share a reference.
  - No tool, snapshot cache or action exists yet: `desktop.snapshot` / `desktop.read` and the
    staleness rules are the next step of P5, and `engines`/`guard` remain unchanged.
  - Windows live evidence (one foreground window, identifiers and counts only, no content):
    19 nodes, 19 stable ids, 0 fallbacks. Tests cover runtime-over-automation choice, the macOS
    identifier order, fallback marking and duplicate collapse; the macOS driver compiles and
    lints for `aarch64-apple-darwin`, and its runtime evidence comes from the Mac CI job.
  - Refs [#451](https://github.com/Jianyu010/tweakie/issues/451), #425, #210. The P5 plan is in
    [the P0–P6 plan](../plans/2026-12-01-p0-p6/P5-只读CUA-2026-12-01.md).
