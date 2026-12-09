- 2026-12-09 — **A retained day of looks replays offline, and the Word loop reports its own
  rates and costs (#524)**. Two metadata-only timelines now survive long enough to be read back,
  and two `probe-cli` commands turn a saved file into the answers the evaluation needs: why a
  check was silent, why a bubble spoke then, whether the loop worked and what authorization
  cost.

  **Look timeline.** The proactive look's ring already recorded one line per decision (poll,
  packet, judge, bubble); the replay groups them into checks and names the layer that silenced
  each one — outer gate, schedule (`NotDue`), bubble gate, budget, judge, or delivery — and for
  a surfaced bubble carries the packet size, the judge's answer, its latency and tokens, and the
  delivery. Each check also shows the proactive hour's budget at that poll, so a replay shows how
  close the hour was to its cap. A due look the worker gave up on before the judge answered keeps
  its stop as a stage on that check (budget, packet over budget, packet expired, front changed,
  judge unavailable, worker failed), so it is attributed to a layer instead of reading as an
  incomplete timeline and without adding a phantom second poll. The timeline keeps a rolling day
  (24 h, 20,000 entries) in memory; `look-replay <timeline.jsonl>` reads the JSON-lines file the
  app exports and prints relative offsets, never absolute times, and never a window title,
  document name, URL or body text. A line that never attached to a poll is counted as an orphan
  instead of being silently dropped — even when every retained line is an orphan — and a
  malformed line fails with its number. A worker that outlived its window and reports after the
  loop started a newer look records no packet, judge or bubble stage, so neither its late packet
  nor its late answer is attached to the newer check.

  **Word loop.** A new bounded metrics ring records one line per content operation — read,
  propose, apply — with the outcome (`Ok`, `Unsupported`, `NeedsAuthorization`, `Conflict`,
  `NotDone`, `Failed`) and its latency, plus, for an applied write, whether Word closed its
  single undo record. A target change is its own `Conflict` outcome; an unsupported refusal stays
  `Unsupported`, any other write-port refusal (a foreground, idle or confirmation refusal) is
  `NotDone`, and only a result that actually offered a card is `NeedsAuthorization`; none of
  these counts as a success or as a conflict. The card's authorized rerun is recorded where it
  runs, so the write that actually lands is counted as `Ok` with its undo flag instead of staying
  at `NeedsAuthorization`. Authorization cards are recorded where the panel draws and answers
  them:
  offered, declined, granted for the conversation, granted always. Only authorization cards
  count as friction; an irreversible verb's confirmation card is its own step. `loop-summary
  <events.jsonl>` turns the file into per-op success counts, the conflict count and rate (apply
  target changes), one-undo coverage, p50/p95 per operation, and the card counts.

  **Where the data comes from.** Recording happens beside decisions that were already made, so
  the metrics never change whether an operation runs, what it returns, or whether a card
  appears. Nothing new is written to disk by the loop: both rings are memory-only and bounded,
  and the export is an explicit Settings action on the Proactive page (“Offline evaluation”),
  which downloads the JSON-lines file for `probe-cli` once the save has the file. The content
  tool records at the call's own arms: early validation refusals are `Failed`, each apply
  outcome keeps its exact meaning, and a result that only carries a downgrade is still `Ok`. The
  call shape and its receipts are unchanged.

  **Sample replay.** Reproducible from a hand-written file with these lines (times relative,
  workspace kind only):

  ```text
  {"at":{"secs_since_epoch":1700000000,"nanos_since_epoch":0},"stage":{"Poll":"Due"},"workspace":"word","budget":{"calls":0,"tokens":0,"max_calls":6,"max_tokens":20000}}
  {"at":{"secs_since_epoch":1700000001,"nanos_since_epoch":0},"stage":{"Packet":{"chars":900,"tokens":700,"reserved":3548,"nodes":4,"hash":42,"truncated":false}},"workspace":null,"budget":null}
  {"at":{"secs_since_epoch":1700000002,"nanos_since_epoch":0},"stage":{"Judge":{"answer":"Spoke","latency_ms":1200,"tokens":1700}},"workspace":null,"budget":null}
  {"at":{"secs_since_epoch":1700000002,"nanos_since_epoch":0},"stage":{"Bubble":"Shown"},"workspace":null,"budget":null}
  {"at":{"secs_since_epoch":1700000600,"nanos_since_epoch":0},"stage":{"Poll":{"NotDue":"IntervalNotElapsed"}},"workspace":"word","budget":{"calls":1,"tokens":1700,"max_calls":6,"max_tokens":20000}}
  ```

  ```text
  look replay: 2 checks over t+10m00s (1 surfaced, 1 silent, 0 orphan lines)
  polls 2: due 1, not due 1, gated 0, over budget 0, paused 0, excluded 0, busy 0, idle 0, settling 0, skipped 0
  packets 1 (truncated 0), judge spoke 1 drafted 0 silent 0 error 0, bubble shown 1 tray 0 suppressed 0
  silent: schedule 1
  t+0s word: due, budget 0/6 calls 0/20000 tokens, packet 900 chars 700 tokens, judge Spoke 1200ms 1700 tokens, bubble Shown (why now)
  t+10m00s word: NotDue(IntervalNotElapsed) silent: schedule, budget 1/6 calls 1700/20000 tokens
  ```

  A wider synthetic run (seven polls covering due, `IntervalNotElapsed`, `EmptyUpdate`,
  `MinGap`, a same-topic gate and a pause) names a layer for all six silences: outer gate 1,
  schedule 3, bubble gate 1, judge 1, with zero orphan lines; the one bubble line says “why
  now”.

  **Sample loop summary.** The same file feeds `loop-summary`:

  ```text
  loop eval: 10 retained lines
  read: tries 2, ok 1 (50%), unsupported 1, needs authorization 0, target changed 0, not done 0, failed 0; p50 8ms p95 12ms
  propose: tries 1, ok 1 (100%), unsupported 0, needs authorization 0, target changed 0, not done 0, failed 0; p50 35ms p95 35ms
  apply: tries 3, ok 1 (33%), unsupported 0, needs authorization 1, target changed 1, not done 0, failed 0; p50 30ms p95 48ms
  conflicts: 1 (apply target changed, 33% of applies)
  undo: 1 closed / 1 reported (100%)
  cards: offered 2, declined 1, session 1, always 0
  ```

  These samples are metadata only; they exercise the same code the app exports. Word was not
  running for this change, so no new live Word numbers are claimed here: the metric definitions
  are fixed first, and a live day is the next run of the same export, not a different path.
  Prior live channel numbers (read/edit/undo round trips on this machine) were recorded with the
  edit gate and are not repeated as this change's evidence.

  Acceptance is pinned by unit tests for the replay (each silence names a layer, worker stops are
  attributed without a second poll, why-now, packet and judge attachment, orphan lines including
  an orphan-only file, the per-poll budget render, newest-day window, out-of-order lines,
  JSON-lines round-trip, malformed-line numbers, a text-free render, and an empty day; a stale
  worker records neither its packet nor its settle stages), for the metrics ring (rates, a target change counted
  as the only conflict, a refused write counted as not-done, nearest-rank percentiles, undo
  coverage with an open record, one-day retention, hard bound, JSON-lines round-trip, malformed
  lines) and for the live recording path (one line per read/propose/apply with the undo flag
  carried through, including the card's authorized rerun). The local format, lint,
  workspace test, layer, i18n and use-case gates pass, and `probe-cli look-replay` /
  `loop-summary` were run on the sample files above. Listing or exporting changes no online
  behavior and tunes no threshold.
  - Closes [#524](https://github.com/Jianyu010/tweakie/issues/524).
