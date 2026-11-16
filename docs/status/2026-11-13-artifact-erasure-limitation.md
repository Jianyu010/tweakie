- 2026-11-13 — **Artifacts stay un-scoped by app; app erasure removes metadata only (#253,
  RFC #207)**: the owner decided not to add an app association to the content-addressed artifact
  store. `MediaErase::App` therefore continues to filter metadata records only, and already-saved
  artifact objects survive an app-scoped erasure; any future app-scoped erasure surface must
  state that limitation to the user before it runs. `data-ownership.md` records it explicitly;
  the schema migration, shared-content ownership and orphan-cleanup work that a "yes" would
  require is not started. RFC #207 is closed with this decision recorded. Closes #253; refs #207.
