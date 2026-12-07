- 2026-12-07 — **An accepted Word edit applies and one undo restores it (#490)**. The live Word
  selection read gains its one write channel in `protocols`: `WordEditor` applies an accepted
  replacement to the exact span a read hashed, through `Range.Text`, inside one Word undo record.
  The gate is checked twice — before the record starts and again after it starts — and refuses
  without writing when the active document changed, the text at the accepted span changed, the
  Word selection moved from that span, or the user is composing with an input method; composing
  is read from Word's own window's input context, before the hash is trusted, because a
  composition string is not committed text yet. A refusal is an outcome, not an error, so a
  caller falls back to a read and a suggestion, and the refusal names which re-check failed. A
  replacement over the 16K character read cap is refused before a worker starts; the edit also
  refuses a span selected outside the document body, where Word's selection-relative offsets do
  not address the same text through `Document.Range`.

  The undo channel takes the applied edit's receipt, verifies the span still holds what was
  written (so a later user edit is never the one the undo takes back), calls one `Document.Undo`
  and verifies the original hash came back; a stale span refuses the undo instead. Both calls
  run on the bounded STA worker, and the edit's timeout and cancellation notes say what was
  abandoned. The returned receipt and undo receipt carry the resulting span hash and the measured
  effects — whether the foreground app changed and where Word left the selection.

  `probe-cli word-gate [--replacement <text>] [--runs <1-15>] [--accept]` is the end-to-end run:
  it reads the live selection, prints lengths, hashes and the proposal, and asks Guard for
  `content.edit`; without `--accept` it stops before writing. With it, each run is authorized
  afresh from a deny-all in-memory policy and a discarding audit, applies the replacement, undoes
  it and verifies the original hash. It prints no document path, selected text or replacement. On
  this machine, five round trips over a selected span restored the hash 5/5 with the pre-state
  verified every time; the foreground app never changed, and Word moved the selection to the
  start of the edited span — a measured effect, not a refusal. Read p50/p95 was 25.7/26.7 ms,
  edit 38.7/42.7 ms and undo 33.9/39.6 ms. The product tool that proposes and applies this edit is
  wired in the following content-tool work; this change is the measured channel and its gate.
  - Refs [#490](https://github.com/Jianyu010/tweakie/issues/490), part of #205.
