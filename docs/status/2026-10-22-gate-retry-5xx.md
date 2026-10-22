- 2026-10-22 — **The merge gate survives a transient GitHub server error (#86)**: `GitHub.call` in
  `scripts/ci_gate.py` tries a 429/500/502/503/504 again up to twice (2 s, then 4 s) for calls
  safe to repeat (reads, GraphQL queries, status writes, label removal), never past the sweep's
  deadline; a 4xx, a comment, a review dispatch or a re-run stays one try.
