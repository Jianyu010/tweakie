- 2026-10-26 — **Recorder tails and the submit grace (#128, slice A)**: `Recorder::tail` now
  records the 1.5 s after focus left Tweakie for the grace, stops early when focus comes back or
  the caller cancels, returns the events and frames from that moment with `returned_to`, and obeys
  the same pause/privacy rules as the rolling buffer. `tweakie-runtime` adds `Tails`: the 0.75 s
  grace, the return tail and a cancellable post-tail watcher for the next turn. Wiring them into
  the ask request and the agent prompt is the next slice.
