- 2026-11-18 — **The cat teleports across displays instead of running the whole desktop
  (#295)**: a locomotion leg that crosses physical displays and is at least 280 logical points
  long is replaced by a two-phase teleport. The companion loop holds the cat at its drawn spot
  while the destination stays stable for 220 ms (a short `curious` look toward the other display),
  then plays `teleport-out` (180 ms), moves the avatar window once with the existing per-monitor
  physical mapping, plays `teleport-in` (250 ms) and a 450 ms `curious` recovery. A 2 s cooldown
  keeps rapid focus switching from becoming a teleport storm; a moving target restarts the
  stable window. Same-display legs and short cross-display hops keep walking or running. The
  departure/arrival pose owns locomotion while it runs, the body is click-through while it is
  invisible, and `displayed_avatar`, `displayed_monitor`, the frame monitor and the walk leg are
  updated atomically at the swap. An attended chatbox already freezes the cat; an open but
  unattended card follows the swap. `prefers-reduced-motion` uses a short fade instead of the
  squash/pop and spawns no particles. UI-mechanical only: no capture, `AttentionWorkingSet`,
  `ContextPacket`, history or model-context changes. See
  [the companion spec](../specs/2026-11-11-desktop-companion-ui-shell.md) §4.6. Refs #295.
