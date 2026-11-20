- 2026-11-20 — **ADR-0010 amends ADR-0003: a text-first attention payload (#297)**: the
  Recorder keeps its rolling, in-memory buffer, tails and privacy rules, but an event track plus
  an in-memory text-span ring replace the dense and sparse frame tiers, and an ask carries at
  most one fallback image instead of a frame set. The four ADR-0003 motives are covered by
  events plus body text, with the screenshot fallback and, if the gate fails, an intermediate
  state of at most four stable keyframes. The ADR is `Proposed`; ADR-0003 stays in force for
  everything not superseded and records a proposed amendment by 0010, effective on acceptance.
  See
  [the spec](../specs/2026-11-18-context-supply.md) and
  [ADR-0010](../adr/0010-text-first-attention.md).
