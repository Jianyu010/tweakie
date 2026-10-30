- 2026-10-30 — **The Quick lane hunts on its own (#4)**: `Hunter::hunt` plans one step per tier
  the catalog provides (a tool manifest now declares its `Tier`, and so does a plan step), walks
  the ladder through the tool registry and hands what it found to the assembler. An empty,
  unsupported or failed rung falls through with a `Downgraded` note next to the tool's own issue,
  written only when the next rung actually runs; an image that does not fit is dropped and the
  walk goes on, and an exhausted time, token, cost or action budget stops it and explains every
  untried tier as `OverBudget`; cancellation stops it with `Cancelled`; a low-confidence item is
  kept and the next rung is tried, with the trail naming the retry only once it runs; a tool's
  cost and actions are charged even when its item is not kept, including what a failed call
  reports it spent. The plan is deterministic until the Strategist lands (#53), and `expand` is
  still unsupported (slice E).
