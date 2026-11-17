- 2026-11-17 — **The cat is always on screen and the chatbox only pauses it while attended
  (#289)**: The permanent `companion_enabled` setting, the tray `Show Desktop Companion` item,
  the Settings switch and the `summoned` / `chatbox_summoned` restore branches are gone. The tray
  keeps Ask, Record, Settings and Quit; an old `companionEnabled=false` no longer hides the cat and
  is dropped on the next save. The avatar window pauses only while the document is hidden.

  The open chatbox no longer freezes the cat indefinitely. `chatbox_open` (panel visible) is
  separate from `chatbox_attended` (panel focused, pointer over the card, or panel
  input/click/scroll within a 1.2 s grace). While attended the cat settles at the drawn position,
  faces the card and shows the conversation animation; when the user clicks another app or
  scrolls elsewhere, the panel stays open and the cat resumes working-set-driven locomotion,
  docking and cursor avoidance. Returning attention settles it in place without moving the panel.

  The panel is fixed at the avatar position, side and monitor chosen at open; `resize_panel`
  re-centers it around that anchor instead of following the cat, and the `panel-side` flip event
  is gone. A new `panel-tail` event hides the speech tail when the unattended cat leaves the
  anchor and restores it when the cat returns. Attendance is UI-mechanical only: it never enters
  `AttentionWorkingSet`, `ContextPacket`, the conversation seed or model context, and the
  `chatbox_activity` command sends a timestamp, not input content. See
  [the companion spec](specs/2026-11-11-desktop-companion-ui-shell.md) §4.3–4.4. Refs #289.
