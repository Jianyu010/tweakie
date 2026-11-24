- 2026-11-24 — **Four stable keyframes under the Text frame policy (#371)**: the S4 gate failed
  scenario 2 ("the chart I just scrolled past"), so the plan's keyframe intermediate state lands
  before S5-4. Under `FramePolicy::Text` the recorder now samples the cursor display every
  `keyframe_interval` (default 1 s) and other displays at the existing 2 s cadence (keyframes
  must not raise a secondary display's capture load), and keeps a screen only when the previous
  sample of that display was byte-identical, so only screens that came to rest become keyframes;
  that also means a scrolling screen never evicts the last stable one. The cursor display still
  captures once a second to recognise a stable screen, so what disappears is the cursor crop and
  the dense/sparse retention, not the capture itself. A keyframe's moment is the last sample
  that confirmed it on screen, so a still screen stays current (and in a clip) however long the
  user reads, while a screen left behind keeps the moment they left it; keyframes unseen for
  30 minutes are dropped. A change that is only a flicker (a taskbar clock tick, a blinking caret;
  at most one cell in fifty of a 64×64 luma grid moved by more than six levels) updates the
  matching keyframe of that display in place instead of taking a slot — every held screen is
  compared, newest first, so scrolling back to an earlier view after a clock tick refreshes it
  rather than storing it twice — and near-copies cannot crowd out the screens the user left. The grid is fine enough that a scrolled text or code page still reads as
  a different view; the JPEG decode it needs runs only when a change has already settled, and
  outside the recorder's buffer lock, with each keyframe's grid cached so a later comparison
  decodes none of the stored pictures. At most four are kept,
  oldest dropped first, within a 1 MiB budget — re-checked after an in-place update too — and
  they carry no cursor crop. `FrameTier::Keyframe` is a new variant (additive: no protocol
  version change). The `Legacy` dense/sparse tracks and the event
  and text-ring behavior are unchanged; under `Text` a tail still carries no frames and no display
  is raised to the main cadence for a tail. A snapshot carries the keyframes within its window,
  and the probe attaches keyframes the visit selection did not pick to `earlier_frames`, labeled
  "the screen N s ago" and deduplicated against the visit frames, so the pre-scroll and
  post-scroll screens can both reach the model. The default stays `Legacy` until S5-4. Refs #371,
  #329, #330, #326, #308, #297.
