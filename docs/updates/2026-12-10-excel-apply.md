- 2026-12-10 — **`content.edit(mode=apply)` writes one spreadsheet cell, or one bounded region,
  and one Ctrl+Z restores it (#554)**. A cell the model proposed against can now be applied:
  the edit re-reads the ref, checks the echoed version and the cell's declared `replace`, and
  then writes it through the live Excel channel. A read-only or protected workbook never offers
  the action, so an apply against it is refused instead of reaching COM; a target whose bounds
  moved, whose workbook changed, or whose cell no longer matches the version is refused as a
  conflict with the target left untouched. A value holding a line break or tab is refused because
  a typed cell entry cannot carry it. A value that starts with `=`, `+` or `@` (or `-` followed
  by something other than a number) is typed with Excel's text marker, so it is stored as the
  proposed text and never evaluated as a formula. Insert is unsupported: Excel replaces a cell's
  value.

  Excel records neither a COM `Range.Value2` assignment nor any other automation write in its
  undo history: `Application.Undo` fails with 0x800A03EC and a focused Ctrl+Z leaves the cell
  unchanged, while the same value typed by keyboard is one edit. The write therefore selects the
  checked cell and types the value as Unicode key events, committing with Ctrl+Enter; the
  read-back hashes the cell, and the receipt reports one undo step only when the read-back
  matched the replacement and the cell changed. An empty replacement presses Delete, which
  clears the cell as one undo step. Typing reaches the foreground window, so the apply requires
  Excel in front with the sheet grid focused: a write the app started on its own is refused when
  another app is in front, a user-granted apply may bring Excel forward from Tweakie's own panel
  (the same rule as a confirmed typed node action), and a minimized window or a focused ribbon or
  formula bar is refused rather than typed into. The foreground is checked again immediately
  before the keys, after the selection work, so a switch to another app in between refuses instead
  of typing there. The commit events are sent in order; a batch the system accepted only in part
  is completed by releasing the keys, an entry that stopped before the Return key is abandoned
  with Escape so the cell keeps its text, and one that already passed the Return key is left for
  the read-back to verify rather than reported as no write. The user's previous selection is
  restored after the edit (a following undo may in turn place the selection on the edited cell).

  A data-validation rule can turn the commit into a modal dialog the adapter cannot predict, so a
  validated cell is refused, and the region fill refuses if any cell of its rectangle has a rule.
  Excel raises instead of returning a type for a cell without a rule; the adapter reads the rule
  through a helper that treats that raise as "no rule" and reports any other read failure as a
  failure with nothing written. The read offers `replace` only when the workbook is not read-only,
  has no password and the active sheet is not protected, so a protected sheet never shows an
  action its apply would refuse. The write keeps the Word editor's safety shape: a busy guard, a
  bounded worker, the write permit handshake, the foreground and idle check before the permit and
  again immediately before the input, the shared IME-composition gate, and no abandonment once
  the permit is taken.

  The live gate can also fill the rectangle it read (at most 100 cells) in one typed commit:
  every cell is read before the permission and again after it and the fill is refused if any
  changed or carries a validation rule, the stored address is selected, one Ctrl+Enter enters the
  value into the whole selection, every cell is read back, and one `Application.Undo` must restore
  all of them. A green gate exit requires that fill proof, so a run on a single-cell selection
  reports that the fill case was skipped and does not count as a full pass. Region fill is gate
  evidence, not a tool action the model can ask for.

  The toolbar's apply card now dispatches through one content edit shape to whichever Office
  channel the captured app uses, so Excel applies the same way Word does; an Excel selection is
  a cell range rather than character offsets, so the receipt reports its selection effect as
  unknown instead of inventing a span.

  `probe-cli excel-gate` runs the live Windows path: it reads the selection, proposes one
  replacement, authorizes it through Guard, applies and undoes it `--runs` times (re-authorizing
  when the per-conversation budget is spent), then fills the rectangle the first read reported
  and undoes it once. It prints counts, bounds, flags, hashes and timings only, never the cell
  text, the sheet name or the workbook path.

  **Live evidence (Windows 11, Microsoft 365, 2026-12-11).** On a scratch workbook with Excel in
  front, the gate applied and undid two rounds: both replacement read-backs verified, both
  receipts reported one undo step, and one `Application.Undo` restored the original text each
  time. The region fill wrote four cells by one Ctrl+Enter and one undo restored all four. The
  foreground did not change (0 focus transfers). A replacement of `+1 555 0100` and one of
  `=SUM(A1:A2)` were each applied, read back as exactly that text and restored by one undo, so the
  literal entry path holds under the gate. Timings from the last full run: read p50 14.8 ms / p95
  30.4 ms; edit p50 100.7 ms / p95 617.3 ms; undo p50 25.2 ms / p95 36.1 ms. Typed Delete for an
  empty value and a CJK value were verified with the same input path in live probes. The gate's
  output holds counts, bounds, flags, hashes and timings only.

  Unit tests cover the applied receipt and ref mapping, a stale version, a changed cell, a moved
  target, a read-only cell and a value a typed entry cannot hold each refused before any write,
  a formula-like value reaching the editor as a literal entry, the literal-text prefix rules, the
  apply-and-undo outcome mapping, the region fill receipt, the foreground classifier, and the
  typed-input event shape. The local gates pass: `cargo fmt --all --check`;
  `cargo clippy --workspace --all-targets --locked -- -D warnings`; `cargo test --workspace
  --locked` (2477 passed, 17 ignored); and, with `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py`,
  `scripts/ci_i18n.py`, `scripts/ci_usecases.py` (7 scenarios, 53 cases) and `scripts/tests`
  (374 passed).
  - Closes [#554](https://github.com/Jianyu010/tweakie/issues/554), part of #205.
