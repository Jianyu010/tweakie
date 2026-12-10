- 2026-12-08 — **`content.edit(mode=apply)` writes one bounded Word range and returns the new
  version (#501)**. An apply resolves which read it is based on — a proposal id held by the run,
  or the `expected_version` the model echoed — and then hands it to the workspace's write port.
  A proposal is one-shot, but only a write spends it: the lookup reads it without removing it, a
  refusal leaves it held so the model can correct its request and retry the same id, and an
  applied write spends it and drops every other proposal for the same target. An apply naming
  neither source is refused before any read, as before.

  The Word write port re-reads the slice by the ref it was given and compares all four version
  parts — workspace, document, anchor and hash — against what Word holds now. A mismatch, a
  non-body story, or a protected or read-only document is `NotDone` before any COM write; the
  target is never overwritten; a protected or read-only document and an empty target each carry
  their own refusal reason instead of reading as "not body text", and a target whose bounds moved
  since the read comes back as the same `TargetChanged` refusal as any other stale version rather
  than as a read error. A replace writes the slice's
  own span; an insert writes an empty span before the slice's text by default, or at its end when
  `position=after` names that side (#546), and its gate hashes the slice beside it rather than an
  empty span, so text that moved after the read cannot match. The editor uses a detached `Range`, never the live
  selection, so a user selection elsewhere no longer refuses a content apply; the span hash,
  document identity, body story and IME check still gate it, before and after the undo record
  opens. `WordEdit` gains `require_selection` and `continues`: the first turns off only the
  selection-equality check for a range edit, the second makes the editor's span hash follow the
  bounded read's truncation flag so a continuing slice re-hashes identically instead of looking
  changed on every apply.

  After the write the same ref is read again, so the receipt carries a fresh ref and the new
  version — built from that re-read's own slice start, not the write's, when the write changed
  where the slice begins; the previous version is stale from that moment. An undo repeats the
  edit's truncation flag in both of its span hashes, so a continuing slice restores and verifies
  under the same hash convention the apply used. The receipt is one untrusted text
  block: mode, op, proposal id when used, the new ref, workspace, document, anchor and hash, source,
  `verified` from the editor's read-back of the replacement, `undo.record` closed and its state
  as the evidence one Ctrl+Z covers the edit (Word exposes no record id), and the measured
  focus and selection effects. A replacement that could not be read back, an undo record Word did
  not close, or a new version that could not be read is still reported as applied, with a
  `Downgraded` note and no fabricated success.

  Authorization is not decided here: asking Guard without the authorization card would
  default-deny every apply, so the gate, the card and the per-run write budget belong to the
  write-safety slice. The live write port therefore ships closed: the tool host gets a port that
  refuses every apply as unsupported, and the write-safety slice opens it with the authorization
  card, the foreground/idle check and the one-write-per-run budget. The bounded write itself is
  exercised through the reader and editor tests, so no shipped path writes a document before
  that gate exists.

  Acceptance is pinned by unit tests for the apply receipt, proposal consumption and replay,
  mismatched proposal edits, a stale version and anchor, read-only and gate refusals, an insert
  at an empty span, an unverifiable write, the range-edit gate, the continuing-slice hash, and
  the store's one-shot lookup and invalidation, plus the local format, lint, workspace test,
  layer, i18n and use-case gates.
  - Closes [#501](https://github.com/Jianyu010/tweakie/issues/501), part of #205. Refs
    [#496](https://github.com/Jianyu010/tweakie/issues/496),
    [#498](https://github.com/Jianyu010/tweakie/issues/498).
