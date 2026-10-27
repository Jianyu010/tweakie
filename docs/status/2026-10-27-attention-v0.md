- 2026-10-27 — **Attention picks the frames the user dwelled on (#139)**: the hunter's attention
  step segments the clip's event track into window visits and picks up to 6 earlier screens by
  dwell — the windows the user actually stayed in, not just the one before each of the last two
  switches. Each screen is labelled with its window, how long it was on screen and where focus
  went next, keeping the multi-display rules (the screen comes from the display the user left, a
  mid-visit window move bounds it, nothing falls back across displays). The Quick lane renders
  what the step picks; the timeline is unchanged. `usecases/recent-activity/cases/dwelled-on-windows`
  proves more than two switches now fit (weekly, probation).
