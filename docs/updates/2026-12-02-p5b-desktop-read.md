- 2026-12-02 — **Read-only desktop tools for P5 (#452)**. `desktop.snapshot` reads the captured
  window's accessibility tree once and returns one bounded, untrusted evidence block plus a
  snapshot id; `desktop.read` resolves one `NodeRef` inside that snapshot and returns the node's
  role, platform role, escaped name and bounded value, and bounds. A node id that cannot be
  printed verbatim (it needs escaping, exceeds the display cap, or is a positional fallback) is
  shown as `[-]` rather than as a reference that would fail later. Together with `context.expand` these are the three tools an
  `AgentRun` offers. Nothing here screenshots, reads pixels, clicks, types, scrolls, focuses or
  moves the pointer.
  - One snapshot is current at a time. A new snapshot replaces it, so a reference from an older
    snapshot is `Expired`, never remapped onto the new tree. A node with no stable id, or an id
    that repeats in the tree, is `Ambiguous` and is not resolved by position. `IssueKind` gains
    that variant, and the reader report names it.
  - Every read revalidates the capture binding: the app must still pass `CapturePolicy`, capture
    must not be paused, the process must still exist with the same creation stamp, the window must
    still exist, and the foreground app must be the bound one or Tweakie's own panel bound to that
    window (#418). A closed window, a reused pid or a foreground switch expires the snapshot.
  - The ask wires the binding from the pre-panel capture's live handle after the session reset;
    a resumed conversation or a refused capture carries no binding, so the tools refuse.
  - `SnapshotScope` stays in `contracts` and therefore carries no `WindowId`: `Foreground` and
    `BoundWindow` both mean the window the ask captured, and a binding without a window is
    refused for `BoundWindow`. Opening arbitrary windows stays out of P5.
  - Evidence: unit tests cover same-snapshot reads, cross-snapshot and missing-node expiry, closed
    window, paused capture, reused pid, policy refusal, no binding, foreground change, the
    panel-bound read, ambiguous fallback nodes, truncation notes, cancellation, and that no
    `perform` runs. A live Windows probe over one foreground window (counts only, no content):
    a 99-line / 8.1 KiB snapshot and one successful stable-node read. Workspace tests, clippy,
    the macOS-target build, layers, i18n and use-case validation are green; macOS runtime evidence
    comes from the Mac CI job.
  - Refs [#452](https://github.com/Jianyu010/tweakie/issues/452), #425, #210. The P5 plan is in
    [the P0–P6 plan](../plans/2026-12-01-p0-p6/P5-只读CUA-2026-12-01.md).
