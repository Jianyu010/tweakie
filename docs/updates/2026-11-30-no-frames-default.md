- 2026-11-30 — **No rolling screenshots by default (#412)**. `FramePolicy` grows from two
  states to three: `NoFrames` (default) takes no rolling screenshot at all, `Keyframes` (renamed
  from `Text`) keeps up to four stable keyframes as opt-in visual memory, and `Legacy` remains
  ADR-0003's dense/sparse track for rollback until #332 removes it.
  - The recording loop skips the whole screenshot block under `NoFrames`; events, the text ring,
    pause/allowlist/revision privacy clearing and the event/spot pruning keep running. Tails carry
    no frames under `NoFrames` or `Keyframes`, `snapshot` carries only what the policy holds, and
    any runtime policy switch still empties the frame track so the old policy's frames cannot
    leak into the new one. The ask-time current screen is outside the loop
    (`protocols::capture_context`) and is unchanged.
  - Windows release evidence, one real recorder on a single display, 15 s warm-up then 60 s per
    phase on the same host and session (aggregates only, never screen content; reproduce with
    `cargo test --release -p probe-cli -- --ignored --nocapture frame_track_cost_evidence`):

    | phase | CPU per minute | working set | frames retained |
    |---|---|---|---|
    | `NoFrames` (default) | 0.05 s (0.1% of one core) | 12.9 MiB | 0 |
    | `Keyframes` | 6.31 s (10.5%) | 37.7 MiB | 0 stable screens this minute |
    | `Legacy` | 13.59 s (22.7%) | 45.5 MiB | 55 frames / 10.8 MB, all with a cursor crop |
    | `Keyframes` after `Legacy` | 6.25 s (10.4%) | 34.5 MiB | 0 stable screens this minute |

    The text ring is unchanged: one accessible-tree read per settled page, 20/20 reads succeeded,
    median 39.7 ms wall / 15.6 ms CPU per read in this batch.
  - Unit tests pin the default, `NoFrames` never calling `driver.screenshot` while events and
    bodies still flow, `Keyframes` still sampling, `Legacy` unchanged, frame-free tails, and a
    switch that clears the held track. The runner use cases for recent activity now opt into
    `Keyframes` explicitly, since they check earlier screens that the app no longer records by
    default. No contract field, `rules.toml` key or user-visible setting changed; the rollback is
    one value (`frame_policy: FramePolicy::Keyframes`) and `Legacy` stays available until #332.
  - Refs #412, #331, #330, #332, #384.
