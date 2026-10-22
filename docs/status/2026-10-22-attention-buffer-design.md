- 2026-10-22 — **ADR-0003 accepted; the attention buffer design is settled, not built (#79)**:
  invariant 6 now allows the in-memory rolling buffer and a short tail after submit. ADR-0003 and
  the layered spec give the Recorder a dense tier (~10 s), a sparse tier (~3 min of frames tied
  to events) and ~10 min of events, frames with a full-resolution cursor crop, and a 1.5 s tail
  after the user leaves Tweakie: sent with the ask when they leave within 0.75 s of submit, else
  kept for the next follow-up. `AttentionClip` carries the tiers, crops and tail, and the
  Recorder facade has a `tail` method that returns an `Unsupported` issue.
