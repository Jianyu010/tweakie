- 2026-11-24 — **The `Text` frame policy is now the default (#330, plan S5-4)**: the recorder
  starts under `FramePolicy::Text`, so the text ring carries history and up to four stable
  keyframes keep the recent screens (the chart the user just scrolled past); the dense and sparse
  frame tracks, their cursor crops and the tail frames are off by default. Events, clicks and
  scrolls, the text ring and every privacy gate behave as before. Rollback is one line:
  `frame_policy: FramePolicy::Legacy` in `RecorderConfig`, or
  `Recorder::set_frame_policy(FramePolicy::Legacy)` at runtime — switching back resumes the
  dense/sparse track from that moment (it does not restore pictures `Text` did not keep).
  Release note: "the text ring carries history; the frame track can be switched back in one
  line." Refs #330, #371, #329, #308, #297.
