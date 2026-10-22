- 2026-10-22 — **Layered architecture proposed (#50)**:
  `docs/specs/2026-10-22-layered-architecture.md` splits Tweakie into layers L0–L5 (Hunter, Agent
  Bridge and Tweaker over a session runtime), with facades, contract types and downward-only
  dependencies; its crate layout is built (#53) and the new components are facades only.
  ADR-0003 (rolling in-memory attention buffer) and ADR-0004 (agents act only through `act`,
  behind Guard) are Proposed.
