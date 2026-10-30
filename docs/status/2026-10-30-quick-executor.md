- 2026-10-30 — **The Quick lane hunts on its own (#4)**: `Hunter::hunt` plans one step per tier
  the catalog provides (a tool manifest now declares its `Tier`, and so does a plan step), walks
  the ladder through the tool registry and hands what it found to the assembler. An empty,
  unsupported or failed rung falls through with a `Downgraded` note next to the tool's own issue;
  an unaffordable image or an exhausted time budget stops the walk and explains every untried
  tier as `OverBudget`; cancellation stops it with `Cancelled`; a low-confidence item is kept and
  the next rung is tried. The plan is deterministic until the Strategist lands (#53), and
  `expand` is still unsupported (slice E).
