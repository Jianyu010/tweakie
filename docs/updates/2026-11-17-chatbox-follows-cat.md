- 2026-11-17 — **The open chatbox follows the cat again (#291)**: the fixed `ChatboxAnchor`
  chosen at open is gone. While the panel is open, the companion loop re-places it from the
  avatar's currently drawn rect on each motion frame, with a 1 px deadband so a stationary cat
  never nudges the window. The side chosen at open is kept while it still fits; near a display
  edge the card flips to the first side with room and the `panel-side` event turns the tail with
  it. `resize_panel` now re-places the card around the current position instead of a stale
  anchor, and a display/work-area change re-places it even while the cat is still. `panel-tail`
  and the `.detached` state are removed: the tail always points at the cat.

  Attendance is unchanged: an attended cat settles, so the card is stationary while the user
  types or hovers; an unattended cat resumes working-set-driven movement and the card follows.
  A side flip now also updates the coordinator's copy, so an attended cat faces the card's new
  side. Pointer-over attendance requires actual pointer motion: a card that slides under a
  parked pointer does not freeze the cat on its own. No conversation, model-call, capture,
  `ContextPacket` or privacy behavior changes. See
  [the companion spec](../specs/2026-11-11-desktop-companion-ui-shell.md) §4.4. Refs #291.
