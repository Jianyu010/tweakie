- 2026-10-22 — **Cancelled check runs carry no verdict (#45)**: `merge-gate` ignores a
  `cancelled` tier-1 run, like a `skipped` one, so a later successful run on the same head can
  pass; `revoke` no longer fails the gate for a cancellation. A real failure still blocks.
