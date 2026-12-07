- 2026-12-07 — **Proactive looks keep a one-day "why silent" timeline (#484)**. `ambient-rt`
  gains a metadata-only `LookDiagnostics` ring beside `LookHost`. Every check now names the layer
  that answered: the caller's pre-poll gates (switch/consent, no one-shot judge, recorder stopped,
  no ring, excluded front), the bubble gate and the `[proactive]` hour budget, the schedule's
  `NotDue` reason (first check, interval not elapsed, empty update, minimum gap, rolling-hour cap),
  the judge (spoke / silent / error with latency and estimated tokens) and the bubble (shown,
  unplaced, or re-gated during the call). `JudgeSchedule::due` keeps its exact behavior; the new
  `check` returns the same `Digest` or the reason it was refused, and the `ui` loop reports its own
  outer skips through `note_skip`, so a skip can no longer look like "not due". The ring retains
  at most 24 hours or 20 000 entries, holds no title, URL, app identity or body text, and is
  clearable; the counts answer "due / gated / judge / bubble" over the retained window. Nothing
  about triggering, gating or budgets changes, and no UI surface reads the timeline yet — T5's
  offline replay is its consumer.
  - Closes [#484](https://github.com/Jianyu010/tweakie/issues/484), part of
    [#210](https://github.com/Jianyu010/tweakie/issues/210); refs #403, #405, #480, #482.
