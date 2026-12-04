- 2026-12-04 — **The `context.hunt` tool (#477)**. The agent loop's fifth tool: a goal-directed,
  read-only search of the window the ask captured. `context.hunt(goal)` reads that window's
  accessibility tree once through the P5 binding and returns a fresh snapshot id plus up to
  eight element lines whose role, platform role, name or value contain a goal word (split on
  non-alphanumerics, case-insensitive). Matches are ranked by how many distinct goal words they
  contain, then by depth and depth-first order. A line with a printable `[id]` resolves through
  `desktop.read`; a node without a printable identity is neither listed nor counted. Taking the
  new snapshot replaces the previous one, so older references expire, and a goal with no match
  answers that in the evidence while still taking the snapshot.
  - The boundary is the foreground gate: a live re-read or screen re-capture mid-ask is not
    available, so this is the same accessibility read `desktop.snapshot` does, filtered by the
    goal. It never screenshots, reads pixels, focuses, moves the pointer or runs a reader, and
    it reads no other window.
  - Cancellation, a missing binding, and the capture-policy, pause, process-identity and
    window-existence checks reuse P5's rules, so a hunt cannot reach a window a snapshot or read
    would refuse.
  - Evidence: tests cover the catalog and parse round-trip, matching (case-insensitive, value
    and role), ranking, the addressable-only rule and a follow-up `desktop.read`, no-match with
    snapshot replacement, the eight-match cap with its note, no binding, an empty goal and a
    cancelled run; `ToolHost` routes the call to the desktop handler and the tool policy allows
    it. `contracts` (63), `protocols` (553), `model-call` (118) and `ambient-rt` (323) tests pass
    on Windows, clippy with `-D warnings` is green, the `ui` crate compiles, and the
    macOS-target check passes; macOS runtime evidence comes from the Mac CI job.
  - Part of [#210](https://github.com/Jianyu010/tweakie/issues/210); refs
    [#425](https://github.com/Jianyu010/tweakie/issues/425), #430, #452.
