- 2026-12-08 — **A stale `desktop.read` recovers in one fresh snapshot (#510)**. A read that
  names a node reference from an earlier snapshot, or any reference while no snapshot is
  current, no longer ends in "take a new desktop.snapshot". The tool takes one fresh
  accessibility snapshot of the same bound window under the same capture, process, window and
  foreground checks, makes it current, and resolves the same stable node identity there. The
  result names the new snapshot id and says the earlier reference expired, then returns only that
  node's bounded detail under the existing character cap — never the whole tree. The refresh uses
  the snapshot read's own bounds and budget, so a provider error, timeout or cancellation fails
  the read and is not attempted again; one fresh snapshot is the ceiling.

  The branches stay distinct. A node missing from the current snapshot keeps its `Expired` answer
  and an ambiguous identity keeps its `Ambiguous` answer, and neither takes a snapshot. A
  reference that resolves in the refreshed tree is read normally; one that disappears from it
  fails as missing there, and one that becomes ambiguous is not mapped by position — both with no
  retry. A refreshed tree that hit the driver's walk budget is reported as `Downgraded` and its
  evidence as low confidence, and a node outside that partial tree is reported as missing under a
  truncated tree rather than as definitively gone. A read that resolves in the current snapshot
  still passes the same binding and foreground checks as before, and no path focuses, clicks or
  reads a pixel.

  `desktop.act` is unchanged: a reference from an earlier snapshot, or with no snapshot current,
  is still refused before Guard or an engine runs, and it never guesses a node by position. Its
  existing bounded relocation inside the driver — a 5 s request timeout, a 3 s walk budget under
  it, and the stable runtime id only — is pinned by tests.

  Acceptance is covered by unit tests for the three expiry paths (recovered, missing, ambiguous),
  the single-refresh bound, node-only bounded content, a refresh that fails without a retry, and
  the act refusal, plus the request-bounds and walk-budget invariants. `probe-cli desktop-ref`
  is the live gate: over the window in front it takes two snapshots, reads through the first
  reference after the second expires it, then reads the same reference against a store with no
  snapshot. On Windows both branches re-read the node in a fresh snapshot with no issues over a
  17-line, 16-node tree. The local format, lint, workspace test, layer, i18n and use-case gates
  pass.
  - Closes [#510](https://github.com/Jianyu010/tweakie/issues/510), part of #425, #210.
