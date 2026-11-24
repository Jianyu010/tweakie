- 2026-11-24 — **A frame-policy gate, off by default (#329)**: `RecorderConfig.frame_policy`
  (default `Legacy`) and a runtime `Recorder::set_frame_policy`. `Text` records no frames at all:
  the loop does not ask the driver for a screen on any display, and a tail carries events but no
  frames, while focus, clicks, scrolls and the text-span ring keep working. Switching to `Text`
  also empties the frames already buffered, and a capture already in flight when the switch lands
  is rejected rather than refilling the ring; switching back to `Legacy` resumes capture from that
  moment without restoring what `Text` dropped. The default stays `Legacy` until S5-4, which now
  also waits for the keyframe intermediate state (#371) that the S4 gate triggered. Refs #329,
  #330, #371, #308, #297.
