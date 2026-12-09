- 2026-12-09 — **Interval looks ignore focus switches and stay single-flight (#526)**. The
  acceptance evidence now pins what the interval trigger promises, without changing the
  controller: a focus switch is never a trigger, and a look that is already running is never
  queued behind.

  **What is proven.** With a fake clock, 30 focus switches across ten minutes spend no provider
  call and never reach the due state: a look's packet — the only path that reads the document
  body and takes the snapshot — is built by the worker that starts from a due poll, so no switch
  starts it. The interval set longer than that stretch expires afterwards and spends exactly one
  call, and the switches it waited out are carried rather than discarded as an empty update.
  Ticks that arrive while a look is in flight are answered as in-flight: they queue nothing, do
  not move the interval's start, and the first tick at the planned interval after the look
  settles is due again. No switch path logs or carries body text; the tests assert on metadata
  only.

  **How it is tested.** `src/ambient-rt/src/look_host.rs` adds
  `focus_switches_inside_the_interval_spend_no_call_and_start_no_worker` (30 switches at 20 s
  spacing, interval 1,800 s: every check returns not-due with `IntervalNotElapsed`, so no due
  poll ever starts the worker; then exactly one due look at 1,800 s) and
  `in_flight_ticks_do_not_queue_or_advance_the_interval` (four ticks
  inside a look return `InFlight`, the look settles inside its packet lifetime, the interval
  still starts at the due look, 1,799 s is not due and 1,800 s is due).
  `src/ambient-rt/src/judge_schedule.rs` adds
  `a_long_interval_carries_every_switch_it_waited_out` (every switch is refused as
  `IntervalNotElapsed`; the digest that finally expires contains all 30). Existing tests already
  covered the day-long cost gates, quiet intervals, min-gap and the rolling-hour cap, so this
  change adds only the missing acceptance assertions.

  **Commands and results.** On Windows 11 (10.0.26100), rustc 1.99.1:

  ```text
  cargo fmt --all --check                                  clean
  cargo clippy --workspace --all-targets --locked -- -D warnings
                                                           clean
  cargo test --workspace --locked                          438 ambient-rt tests pass;
                                                           the workspace suites all pass
  py -3.12 scripts/ci_layers.py                            19 crates, all dependencies down
  py -3.12 scripts/ci_usecases.py                          7 scenarios, 44 cases valid
  py -3.12 scripts/ci_i18n.py                              594 keys, all translated
  py -3.12 -m pytest -q scripts/tests                       365 passed
  ```

  Idle CPU and memory are intentionally not recorded here: this change is test-only and alters
  no runtime behavior, so a sample would describe an unchanged build rather than this change's
  evidence. They are informational only and never a CI gate. No live desktop run is claimed:
  this is test evidence over the existing controller, and it alters no interval semantics.
  - Closes [#526](https://github.com/Jianyu010/tweakie/issues/526).
