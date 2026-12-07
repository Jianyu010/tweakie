- 2026-12-08 — **`content.edit(mode=apply)` writes one bounded Word range and returns the new
  version (#501)**. An apply resolves which read it is based on — a proposal id held by the run,
  or the `expected_version` the model echoed — and then hands it to the workspace's write port.
  A proposal is one-shot: the lookup spends it, the request's ref, op and value must equal the
  proposal's, and a successful write also drops every other proposal for the same target. An
  apply naming neither source is refused before any read, as before.

  The Word write port re-reads the slice by the ref it was given and compares all four version
  parts — workspace, document, anchor and hash — against what Word holds now. A mismatch, a
  non-body story, or a protected or read-only document is `NotDone` before any COM write; the
  target is never overwritten. A replace writes the slice's own span; an insert writes an empty
  span immediately before the slice's text. The editor uses a detached `Range`, never the live
  selection, so a user selection elsewhere no longer refuses a content apply; the span hash,
  document identity, body story and IME check still gate it, before and after the undo record
  opens. `WordEdit` gains `require_selection` and `continues`: the first turns off only the
  selection-equality check for a range edit, the second makes the editor's span hash follow the
  bounded read's truncation flag so a continuing slice re-hashes identically instead of looking
  changed on every apply.

  After the write the same ref is read again, so the receipt carries a fresh ref and the new
  version; the previous version is stale from that moment. The receipt is one untrusted text
  block: mode, op, proposal id when used, the new ref, document, anchor and hash, source,
  `verified` from the editor's read-back of the replacement, `undo.record` closed and its state
  as the evidence one Ctrl+Z covers the edit (Word exposes no record id), and the measured
  focus and selection effects. A replacement that could not be read back or a new version that
  could not be read is still reported as applied, with a `Downgraded` note and no fabricated
  success.

  Guard is asked before the write port reads or writes: an apply with no grant, a stop, or a
  ticket that needs confirmation returns `PermissionDenied` and nothing is written. The
  authorization card and the per-run write budget are separate work; until they land, a
  default-deny policy refuses every apply.

  Acceptance is pinned by unit tests for the apply receipt, proposal consumption and replay,
  mismatched proposal edits, a stale version and anchor, read-only and gate refusals, an insert
  at an empty span, an unverifiable write, the range-edit gate, the continuing-slice hash, and
  the store's one-shot lookup and invalidation, plus the local format, lint, workspace test,
  layer, i18n and use-case gates.
  - Closes [#501](https://github.com/Jianyu010/tweakie/issues/501), part of #205. Refs
    [#496](https://github.com/Jianyu010/tweakie/issues/496),
    [#498](https://github.com/Jianyu010/tweakie/issues/498).
