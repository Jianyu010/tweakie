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

  Word cannot target an undo record: `Document.Undo` takes back the most recent action, so a
  programmatic undo separated from the write by any user action could take back the user's edit.
  The editor therefore offers one apply-then-undo round trip, performed back to back in the same
  worker and COM session: it applies the edit, verifies the written span still holds the applied
  hash, calls one `Document.Undo` and verifies the original hash came back. The undo runs only
  when the read-back hashed to the replacement itself and Word closed the edit's undo record:
  a span that changed after the write (including the user typing into it), a read-back that is
  not the replacement, or a record that did not close leaves the edit in place instead of
  undoing what may be the user's own most recent action, and the result says which check failed.
  The re-check proves the target, not that the edit is still Word's newest action: an edit the
  user makes outside the span between the read-back and the undo is indistinguishable, because
  Word has no per-record undo. That residual window is accepted, not closed. A delayed
  programmatic undo is not offered, and undoing later is the user's own Ctrl+Z. Both steps run
  on the bounded STA worker, and the
  edit's timeout and cancellation notes say what was abandoned; once the write is granted the
  round trip is waited for, so a reported failure cannot overlap text that may still land. The
  permit is requested before the undo record opens, so a wait cannot group the user's typing into
  the edit's record. The returned receipt carries the resulting span hash, whether that read-back
  hashed to the replacement itself (so the intended text is proven, not merely a reversible
  write), whether Word closed the undo record, and the measured effects — whether the foreground app changed and where Word left the
  selection; the undo receipt carries the restored hash and the same effects.

  `probe-cli word-gate [--replacement <text>] [--runs <1-15>] [--accept]` is the end-to-end run:
  it reads the live selection, prints lengths, hashes and the proposal, and asks Guard for
  `content.edit`; without `--accept` it stops before writing. With it, each run is authorized
  afresh from a deny-all in-memory policy and a discarding audit, applies the replacement,
  immediately undoes it and verifies the original hash. It prints no document path, selected text
  or replacement, and a run counts only when both the post-edit hash and the restored hash were
  read back. On this machine, five round trips over a selected span restored the hash 5/5 with
  the pre-state verified every time; the foreground app never changed, and Word moved the
  selection to the start of the edited span — a measured effect, not a refusal. Read p50/p95 was
  25.7/26.7 ms, edit 38.7/42.7 ms and undo 33.9/39.6 ms (the same three steps, measured before
  the two write steps were combined into one worker call). The product tool that proposes and
  applies this edit is wired in the following content-tool work; this change is the measured
  channel and its gate.
  - Refs [#490](https://github.com/Jianyu010/tweakie/issues/490), part of #205.
