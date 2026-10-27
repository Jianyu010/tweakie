- 2026-10-27 — **Attention keeps displays apart (#103)**: the Recorder asks the driver for the
  display list (`OsDriver::displays`, `EnumDisplayMonitors` on Windows, `CGGetActiveDisplayList`
  on macOS), captures the display under the cursor at the usual rate and every other display at
  most once every 2 s. Frames, focus changes and clicks carry their display id (now 64-bit), and
  an earlier screen is chosen from the display the user left, so switching windows across
  monitors no longer attaches the other monitor. Timeline lines and earlier-screen labels name
  the display only when more than one is in play. UC-010 `across-displays` documents the manual
  two-monitor check.
