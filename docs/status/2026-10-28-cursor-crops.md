- 2026-10-28 — **Attention frames carry a full-resolution cursor crop (#141)**: a screenshot
  request can ask for a crop around a point, and the Windows driver takes it from the same
  Windows.Graphics.Capture frame as the downscaled display image, so one capture yields both.
  The crop is not scaled, moves inside the display at its edges, and reports the region it
  covers as fractions. The Recorder asks for it on the display under the cursor only (default
  800×600 physical pixels, `RecorderConfig::cursor_crop_size`), drops it when the capture falls back
  to another display, and counts its bytes against the 15 MB budget like the frame it belongs
  to. Crops follow the frame's privacy gates — a pause, the deny list, Tweakie's own window or
  a focus move drops the whole frame. macOS returns frames without a crop until a Mac can
  implement and verify it; `tweakie-probe --attention` prints how many frames carry one.
