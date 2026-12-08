- 2026-12-08 — **A proactive look sends one bounded work packet, reserved before the call (#503)**.
  The packet renders the workspace identity (app id, kind, masked title — never a path), the
  target selection's version, the live Word slice (the selection and the paragraph the caret
  touches together with its two neighbours), the interval summary, the recent action kinds and the
  lines the judge already said. Action kinds carry no element text, URL or selection contents.
  Every body goes through the shared `common::redact` masking again (the content reader already
  masks; this is the second gate), is capped per node (a selection at 4,000 characters, any other
  node at 1,500) and is wrapped in the context engine's untrusted-data fence, so document text
  that looks like an instruction stays data. A body that had to shrink ends with
  `…[truncated; <hash>]` — the cut is explicit and the full body's hash names what was cut — and a
  slice the reader itself continued through `next` carries the same marker naming the reader's
  full-slice hash, so it is never passed off as the whole target. Header fields are capped at 60
  characters, so an oversized window title cannot eat the input budget and silence every look.
  The document id, which is a path, never travels. The packet is fitted to the 1,500-token default
  input budget with a 3,000-token hard ceiling; a packet that cannot fit is not sent at all. The
  live slice is read only while the ring's app is still the frontmost one; a switch to another
  app before the read ends the look without a call, so no content from a workspace the user left
  leaves the machine.

  Before the judge call the worker reserves the declared input budget, the judge system prompt's
  estimated size and the configured one-shot output ceiling (`oneshot-model-max-tokens`, 2,048 by
  default) against the proactive hour, so the hold covers everything settle later charges. A failed reservation is silence, recorded as an `OverBudget` diagnostic line; nothing is
  spent first and accounted afterwards. Settling releases the hold before it charges, so only the
  actual usage counts against the hour, and a hold whose worker died expires with its hour. The
  target gate re-reads the same target the packet named — the selection's version, or the
  paragraph window's when the selection is empty (a bare caret) — before the placement decision,
  so a line about a changed target is not shown at all; settle repeats the comparison and
  withholds it while still charging the call. With no version at all the
  attention epoch remains the only gate, as before.

  Diagnostics keep the packet's size, estimated input tokens, reservation, node count, hash and a
  truncation flag — never its text; the log line carries the same metadata plus the target anchor
  and hash. The Word reader gains an internal paragraph-window target that returns the touched
  paragraph and its neighbours as one detached range; it is requested directly and is not
  parseable from a tool argument, a ref or a cursor, so a model cannot steer the window. Reading
  still never moves the selection. Acceptance is pinned by unit tests for the rendered shape, the
  fence and redaction, the selection cap with its marker, the hard-ceiling fit, reservation
  accounting and release, the version gate and the diagnostics line, plus the local format, lint,
  workspace test, layer, i18n and use-case gates.
  - Refs [#503](https://github.com/Jianyu010/tweakie/issues/503), part of #205, Refs #496, #499.
