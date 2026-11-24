- 2026-11-24 — **Four stable keyframes under the Text frame policy (#371)**: the S4 gate failed
  scenario 2 ("the chart I just scrolled past"), so the plan's keyframe intermediate state lands
  before S5-4. Under `FramePolicy::Text` the recorder now samples each display every
  `keyframe_interval` (default 1 s) and keeps a screen only when the previous sample of that
  display was byte-identical, so only screens that came to rest become keyframes; that also means
  a scrolling screen never evicts the last stable one. A keyframe's moment is the last sample
  that confirmed it on screen, so a still screen stays current (and in a clip) however long the
  user reads, while a screen left behind keeps the moment they left it; keyframes unseen for
  30 minutes are dropped. A change that is only a flicker (a taskbar clock tick, a blinking caret;
  at most a tenth of a coarse 32×32 luma grid moved) updates the display's newest keyframe in
  place instead of taking a slot, so near-copies cannot crowd out the screens the user left; the
  JPEG decode this needs runs only when a change has already settled. At most four are kept,
  oldest dropped first, within a 1 MiB budget, and
  they carry no cursor crop. `FrameTier::Keyframe` is a new variant (additive: no protocol
  version change). The `Legacy` dense/sparse tracks and the event
  and text-ring behavior are unchanged; under `Text` a tail still carries no frames and no display
  is raised to the main cadence for a tail. A snapshot carries the keyframes within its window,
  and the probe attaches keyframes the visit selection did not pick to `earlier_frames`, labeled
  "the screen N s ago" and deduplicated against the visit frames, so the pre-scroll and
  post-scroll screens can both reach the model. The default stays `Legacy` until S5-4. Refs #371,
  #329, #330, #326, #308, #297.
