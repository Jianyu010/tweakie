- 2026-10-22 — **The attention buffer design is settled, not built (#79)**: ADR-0003 (still
  Proposed) and the layered spec now give the Recorder a dense tier (~10 s), a sparse tier
  (~3 min of frames tied to events) and ~10 min of events, frames with a full-resolution cursor
  crop, and a 1.5 s tail after the user leaves Tweakie: sent with the ask when they leave within
  0.75 s of submit, else kept for the next follow-up. `AttentionClip` carries the tiers, crops
  and tail, and the Recorder facade has a `tail` method that returns an `Unsupported` issue.
