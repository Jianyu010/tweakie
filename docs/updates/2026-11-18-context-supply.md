- 2026-11-18 — **Context supply v2 design proposal (#297)**: one payload for both the user's ask
  and the cat's proactive look — text-first (`reader` body) with pixels as fallback, an event
  ring plus a text ring replacing the 2 fps frame recording, and a timer-driven proactive look
  whose local layer only filters "nothing changed" (the model judges whether to speak). Rewritten
  in full on 2026-11-19 after two external review rounds: the v2 errata are folded into the body
  (ReaderPart and ImagePart shapes, message auth, SensePort direction, the additive
  PROTOCOL_VERSION rule), every `file:line` reference is re-pinned to f56c6fd, the arithmetic
  follows one per-look formula (32-40 baseline looks a day at ~1.7k tokens, capped by a 20k
  hourly bucket), and the empty-body image fallback is an explicit executor guarantee rather
  than a confidence downgrade. Section 15 records how the two external reviews were adjudicated
  against the code, and the ordered build plan lands beside the spec as
  docs/plans/2026-11-19-context-supply-steps.md. Frozen on 2026-11-20 after the maintainer
  decision round: the body is read after the freeze in parallel with typing, and a submit joins
  that in-flight read instead of starting a second one behind #240's foreground gate (§3.0); the
  five open §11 items are decided (Dwell 20/60 minutes, `text-floor` 200, the three-source status
  line, and a new ADR-0010 amending ADR-0003). Status: `Accepted`. Refs #297.
