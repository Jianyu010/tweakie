- 2026-10-27 — **Attention keeps displays apart (#103)**: the Recorder asks the driver for the
  display list (`OsDriver::displays`, `EnumDisplayMonitors` on Windows, `CGGetActiveDisplayList`
  on macOS), captures the display under the cursor at the usual rate and every other display at
  most once every 2 s. Frames, focus changes, clicks and scrolls carry their display id (now
  64-bit), and an earlier screen is chosen from the display the user left, so switching windows
  across monitors no longer attaches the other monitor. Timeline lines and earlier-screen labels name
  the display only when more than one is in play. Focus changes use the focused window's display
  from the driver (not the cursor; on macOS the cursor is only a fallback without Accessibility),
  and a tail captures the returned window's display at the main rate while it runs, so a returned
  window away from the cursor still gets a screen; it keeps that display's frames captured after
  `left_at`, or its newest frame when a capture during the tail confirmed the screen did not
  change, and when that display is unknown it keeps a screen only if one display is attached. `AttentionClip`
  carries the attached display list, so old events from an unplugged monitor do not add labels or
  break the single-display fallback. Earlier screens never fall back across displays, and moving a
  window between monitors updates its focus event. Unplugging a display drops its buffered frames. The deny list still applies to the frontmost app; a denied app left open on another
  display can appear in that display's frames. UC-010 `across-displays` documents the manual
  two-monitor check.
