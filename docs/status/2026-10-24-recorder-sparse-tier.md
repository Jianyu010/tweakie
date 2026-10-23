- 2026-10-24 — **Recent activity keeps the screens of the last 3 min that matter (#120)**: the
  Recorder's sparse tier keeps, for 3 min, each frame tied to a focus change, a click or a scroll
  that settled, once it leaves the 10 s dense tier; the rest are dropped. It holds at most 60
  frames within a 15 MB budget for both tiers, thinning other displays first and then evenly,
  in memory only and cleared on every pause. An ask can now show the window the user left more
  than 10 s before the hotkey.
