- 2026-11-16 — **Cat-anchored chatbox and Windows companion geometry (#280)**: The Ask panel is
  now the cat's chatbox. It opens beside the cat (right, left, above or below, with a 10 pt gap),
  keeps the side chosen at open while it fits, and follows the cat on every locomotion frame and
  on each content resize. While it is open the cat settles: locomotion, cursor avoidance and
  re-docking are frozen and the cat faces the card, so moving the pointer into the input can no
  longer make the cat dodge and drag the panel away. Opening it while the companion toggle is off
  temporarily shows the cat (`summoned`, not persisted) and closing it restores the hidden state;
  a snoozed cat wakes, and turning the companion off closes an open chatbox. The cat shows `typing`
  while an answer is pending and `nod` when it arrives, and each raise from closed still starts a
  new conversation. History and new-conversation stay in the chatbox; settings, companion and quit
  stay in the tray; there is no right-click menu. The card uses the warm cream/brown pet palette,
  a mini cat face and brand, a speech tail that points at the cat, a short scale/fade-in that
  `prefers-reduced-motion` disables, and a calmer avatar frame rate under reduced motion.

  Review hardening: the summon and first placement use the monitor holding the cat rather than the
  cursor; an in-flight walk settles at the drawn frame instead of the engine's stale destination;
  the frozen cat stays on the display it settled on even when focus moves to a window on another
  monitor; a summoned cat's window is placed at the anchored spot immediately; a forced side flip
  turns the cat too; re-anchoring is throttled to ~32 ms, skips unchanged positions and only
  forces on an actual height change; the open side is chosen for a compact card rather than the
  previous answer's height; every terminal answer path ends `typing`; and Windows placement uses
  the per-monitor physical mapping so mixed-DPI targets land correctly. Because per-monitor
  logical rects overlap on mixed-DPI desktops, the active monitor comes from the focused window's
  display, and the cat's monitor from where it was placed, not from an ambiguous point. A walk
  that crosses displays is interpolated in physical pixels along its leg, so the mixed-DPI scale
  change cannot teleport the cat at the boundary, even when the target is rebuilt mid-walk; the
  drawn physical point is mapped back to the
  display's logical space, so hit-testing, the chatbox anchor and the settle-at-drawn-frame path
  all follow the cat as drawn. A cached placement from a display that was unplugged or rescaled
  is ignored, and a cat spot on no connected display falls through to the cursor's display
  instead of the primary. The chatbox anchor is published before the
  chatbox opens, so the settling loop never reads the previous spot, and a finished turn only
  clears the cat's typing state while no newer run owns it.

  The same behavior runs on Windows now that `OsDriver::display_bounds` (monitor bounds divided by
  the per-monitor DPI scale, in Tauri's logical points) and `OsDriver::visible_windows`
  (`EnumWindows` Z-order with desktop/shell/tool/cloaked/minimized filtering, DWM extended frame
  bounds, UWP host resolution and capture-policy redaction) are implemented. See
  [the companion spec](specs/2026-11-11-desktop-companion-ui-shell.md) §4.4 and
  [the Windows driver guide](windows-driver.md). Refs #280.
