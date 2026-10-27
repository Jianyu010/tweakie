- 2026-10-27 — **Recent-activity privacy gate pinned by tests (#131)**: the Recorder now has
  explicit tests for lock and Secure Input pauses, Tweakie's own windows in frames, events and
  tails, deny-list matching by a Windows executable path, and a finished turn that writes no
  attention or tail detail to `history.json`. The Windows driver reads a real session record and
  fails closed on a missing one. `docs/ops/2026-10-27-privacy-ship-gate.md` maps every ADR-0003
  promise to its test and lists the manual Windows checks; Settings no longer claims Windows
  detects password fields or accepts an AUMID. UC-009 `paused-lock` documents the lock case.
  Mac CPU/memory/battery cost and private browsing remain open in #131.
