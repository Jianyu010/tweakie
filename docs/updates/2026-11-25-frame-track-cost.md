- 2026-11-25 — **Frame-track cost after the default flip (#331)**: S5-4 made `Text` the default;
  this records the three S5-5 comparison points, measured after the flip on Windows (release
  build, single display, live recorder against the real desktop — aggregates only, never screen
  content).
  - **CPU and memory.** One recorder warmed up 15 s, ran 60 s under the default `Text`, 60 s
    under `Legacy` through the runtime switch, then 60 s back under `Text` — the two `Text`
    samples bracket the `Legacy` one:

    | | `Text` (default) | `Legacy` (rollback) |
    |---|---|---|
    | recorder CPU | 5.4–5.6 s per minute (9.0–9.4% of one core) | 12.3 s per minute (20.4%) |
    | process working set | 33 MiB (34 MiB after the switch back) | 52.5 MiB |
    | frames retained | 0 keyframes / 0 bytes, no cursor crop | 56 frames / 14.1 MB, every one with a crop |

    `Text` still captures the cursor display once a second — two identical samples are what
    makes a screen a keyframe — so the flip does not stop capture; it removes the cursor-crop
    encode and the dense/sparse retention. Per hour on Windows with one display that is ~3,600
    full-screen encodes instead of ~14,400 (7,200 screens + 7,200 crops), and the recorder's CPU
    roughly halves: ~6 min instead of ~12 min of one core per hour. Secondary displays keep the
    2 s cadence in both policies (~1,800 encodes/h each). The working set falls back to ~34 MiB
    after the switch to `Text`, so the 52.5 MiB phase difference belongs to the frame track, not
    to process growth. A screen that never holds still for one interval keeps no keyframe: both
    measured `Text` minutes ended with none.
  - **Scenario 2 ("the chart I just scrolled past").** Re-ran the S4-2 scenarios through the
    local gateway (answer `DeepSeek-V4.1-Flash-1017`, judge `GLM-5.3`, one repeat), arms
    B⁺=raw, B=screen-only, C=text, A=text-only:

    | scenario | raw (B⁺) | screen-only (B) | text (C) | text-only (A) |
    |---|---|---|---|---|
    | scrolled-figure | **1.00** | 0.00 | 0.00 | 0.00 |
    | scrolled-code | **1.00** | 0.00 | 0.00 | 0.00 |

    Unchanged from the pre-flip gate (raw 1.0, B and C 0.0): the bundle that carries the earlier
    screen still answers, and page text alone still cannot. That is what the keyframe branch
    keeps available under the flipped default.
  - **Text ring.** The ring costs one focused-window read each time a page settles. Timing the
    accessible reader's first step (`ui_tree` bound to the focused pid, in-process) gave a
    median 33.0 ms wall / 15.0 ms CPU over three successful reads, so the plan's 10–40 s CPU/day
    estimate corresponds to roughly 660–2,600 stable switches a day. The ring itself is a hash
    plus at most `text-span-keep` bodies of ≤400 chars — single-digit KB.
  - **Not measured here.** macOS (run the same ignored evidence test on an interactive Mac) and
    the body reader proper: its wall time is dominated by the target app's UI-automation server,
    which the in-process read cannot see. The numbers above are a proxy, labeled as one.
  - Reproduce: `cargo test --release -p probe-cli -- --ignored --nocapture
    frame_track_cost_evidence`; scenario table:
    `cargo run -p usecase -- eval --scenario scrolled-figure --scenario scrolled-code
    --arms raw,screen-only,text,text-only --repeats 1` against a local OpenAI-compatible gateway.
    Refs #331, #330, #371, #326, #308, #297.
