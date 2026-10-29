- 2026-10-29 — **Recent activity keeps recording around an excluded app (#164)**: an excluded
  app no longer pauses or clears the buffer; the driver leaves its pixels out of every frame, its
  focus events carry no app or title, its clicks and scrolls are dropped, and a tail keeps the
  safe frames with an unnamed `returned_to`; a list change still clears everything.
