- 2026-11-27 — **The proactive look is hosted end to end, and its wake-ups are counted (#403,
  #405, from #388)**: the S6 pieces existed as libraries; nothing composed them, so the bubble
  gate never received a verdict and Settings said "saved, not running".
  - **One composition, testable without a clock or a model**: `ambient-rt::look_host` connects
    the schedule, interval digest, ledger and bubble gate behind a `Judge` trait. `poll` is the
    cheap local check — pause/exclusion, then the gate, then the `[proactive]` hourly call and
    token caps, then `JudgeSchedule::due` — and returns a `Look`; a look the gate would refuse
    or the cap would reject never reaches the model. `settle` charges only the proactive
    `UsageMode` bucket, re-checks the gate after the call (a switch turned off mid-call wins),
    and records the verdict as Spoke, Silent or Error; an error counts no tokens. A line counts
    as Spoke only when the bubble was actually on screen — the coordinator's "visible" is an
    intent, so the UI also checks the bubble window after showing it; the arbiter can still
    decline it (a snoozed cat, a deferral), and a remark the user never saw must not spend the
    daily cap, mute its topic or enter the next prompt as something already said. The prompt
    carries the last three lines spoken (`SAID_RECENTLY`). Time is an argument and the judge is
    a port, so nine fake-port tests cover due, not-due, paused, excluded, gated, over-budget,
    silent, error, an unplaced bubble and the prompt history; no test calls a model. The
    4-characters-per-token estimate covers the digest, the said-recently lines and the short
    judge system prompt (`SYSTEM_TOKENS = 150`) because no provider usage reaches this layer.
  - **The UI only owns the blocking parts**: `ui::proactive` builds the one-shot client from
    the same Settings and secret as the agent provider (`inference::judge`), including the
    `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` / `OPENAI_API_KEY` fallback the provider already
    reads, so an environment-only key still gets a judge and Settings' "saved, not running" line
    is true; it resolves `Proactive + SingleTurn` through `ModelRouter::resolve_mode` instead of
    assuming the lane, and runs the call on a `proactive-judge` thread. The companion loop checks
    every 5 s and an `AtomicBool` keeps at most one look in flight, so the 16–500 ms loop never
    blocks. A rule save replaces the host's rules on the next check (the interval clock restarts;
    the lines already said stay). Capture pause, the lock screen and an excluded or unidentified
    frontmost app silence the look before any prompt is built. The worker re-checks privacy on
    both sides of the call: under the same `policy_change` lock Settings publishes with, it
    requires the ring's capture-policy revision, a live pause probe and a frontmost app the
    allowlist still permits before sending, so a revocation, lock or switch landing while the
    worker was queued cannot reach the model; before showing, it requires all three again, so
    a switch to a private or revoked app during the blocking call is silence, not a bubble. A
    Claude Code subscription has no
    structured HTTP endpoint, so the judge is absent, the look stays silent, and Settings keeps
    "saved, not running"; for the API-key choices and the OpenAI-compatible endpoint the callout
    clears. Claude Code with an API key keeps its stored-key-only contract, as the CLI owns the
    environment in that mode.
  - **The ring reports its real coverage, cheaply**: `Recorder::look_ring` returns the window's
    events and newest bodies, the ring's coverage start and the cached pause state without copying
    frames or probing the OS, so the 5 s check does not run a full snapshot. The coverage start is
    the newest of the retention cutoff, the last privacy clear, the last resume and the session
    start: a pause or lock inside the interval can no longer be summarized as if it had been seen.
    The view also carries the capture-policy revision its contents were valid for, and
    `Recorder::capture_paused` probes pause on demand (one OS query) for a caller that speaks
    after a delay. A policy revision another writer publishes during the read returns nothing
    instead of stale text.
  - **The gate learns from the user's answer**: expanding a proactive bubble records `Engaged`;
    dismissing or snoozing it, or letting it time out, records `Ignored`. The coordinator reports
    an expiry once, so the count cannot double. A proactive bubble whose surface could not be
    shown is withdrawn from the coordinator when the look settles silent, so it can neither
    appear on a later tick nor expire as an ignore the user never caused; a newer bubble is
    never touched. Bubbles from the dialogue are not counted, and no other bubble action changes
    the gate's behavior.
  - **The host's cost is a number (#405)**: `common::counters` holds two process-lifetime
    atomics — planned/event-driven host wake-ups and OS queries — incremented by the recorder
    tick, the per-frame focus read that ties a frame to its window, the session-start, tail and
    allowlist reads, the tail polls, the geometry read and its fallback focus read, the look
    check, and the driver's focus/pause probes. Animation wakes and display compositing are not
    host work and are not counted. A once-a-minute count-only log line reports the deltas, which is the
    measurement recipe for #332's idle target (≤1.5 wake-ups/s after frame deletion). No new
    dependency and no content: the module cannot store an app, title, path or body.
  - **Evidence and limits**: `cargo test --workspace --locked`, `cargo clippy --workspace
    --all-targets --locked -- -D warnings`, `cargo fmt --all --check`, the scripts tests and the
    layer/i18n/usecase checks are green on Windows; the macOS check is the platform team's
    per-revision run. The wiring is platform-neutral Rust; only the counters' actual idle rate
    is a runtime measurement, and #332 reads it from the log line. No use case is added: the
    host is wall-clock- and OS-driven, so a deterministic scenario cannot express "an hour has
    passed"; the fake-port tests cover the same decisions without a real model, which the
    evaluation harness deliberately does not fake. Refs #403, #405, #332, #388.
