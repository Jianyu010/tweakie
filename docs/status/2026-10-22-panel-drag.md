- 2026-10-22 — **The panel drags from its background (#71)**: the whole panel is a deep Tauri
  drag region, so dragging blank space (the bar, its padding, the context chip) moves the window
  like the Swift panel; the transcript, history and notes opt out so text stays selectable. A
  focus loss now dismisses the panel only when the cursor actually left it, so starting a drag
  no longer closes it.
