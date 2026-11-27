- 2026-11-27 — **The ask reads the event ring's whole window (#401, from #388)**: the Recorder
  keeps events for `proactive.event_window_secs()` (default 1800 s), but the UI asked for a
  hard-coded 600 s snapshot, so an ask (and, once hosted, a proactive look every 900 s) could
  summarize less history than the ring already held — two sources of truth for one window.
  - The UI now derives both the capture and the panic-fallback snapshot from
    `lock(&state.rules).proactive.event_window_secs()`, the same value it already passes to
    `Recorder::set_event_window`. The `ATTENTION_WINDOW` constant is gone; a rule save changes
    the read window without a restart, and a unit test pins the default (1800 s) and a longer
    interval (1.5× the look interval).
  - The usecase harness derived its own 600 s constant too; it now derives one value and uses it
    for both the Recorder's retention (`set_event_window`) and the ask snapshot, so the snapshot
    filter can never exceed what the ring kept. The evaluation runs therefore read the same
    extent as the product.
  - No `rules.toml` key changed and no new setting was added. Refs #388.
