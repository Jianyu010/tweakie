- 2026-10-23 — **Windows screenshot (#75)**: the Windows driver captures the monitor under the
  cursor with Windows.Graphics.Capture through a free-threaded `Direct3D11CaptureFramePool`,
  copies the frame to a staging texture, converts BGRA to RGB, scales the long edge to at most
  1568 px and encodes JPEG at quality 0.8. Tweakie's own windows are excluded with
  `WDA_EXCLUDEFROMCAPTURE`, D3D11 falls back from hardware to WARP, and `E_ACCESSDENIED` maps to
  `PermissionDenied(ScreenCapture)`. The live test produced a 200 KB 1568x882 JPEG.
