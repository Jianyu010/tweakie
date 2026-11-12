- 2026-11-12 — **MediaManager concurrency stress tests (#245, RFC #207)**: threads sharing one
  `MediaManager` behind a lock run interleaved evicting puts and `gc_ephemeral` sweeps with a
  small budget, mixed TTLs and displays, plus concurrent `acquire`/`release` churn; after the
  joins the byte counter, the `order` index and the leases agree, a live lease still protects
  its item (and releases it once expired), and an ephemeral-only run creates no file. Closes
  #245; refs #207.
