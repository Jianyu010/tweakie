- 2026-12-10 — **`content.edit(mode=apply)` writes one spreadsheet cell, or one bounded region,
  and a single undo restores it (#554)**. A cell the model proposed against can now be applied:
  the edit re-reads the ref, checks the echoed version and the cell's declared `replace`, and
  then writes it through the live Excel channel. A read-only or protected workbook never offers
  the action, so an apply against it is refused instead of reaching COM; a value starting with
  `=` is refused as a formula rather than evaluated; a target whose bounds moved, whose workbook
  changed, or whose cell no longer matches the version is refused as a conflict with the target
  left untouched. Insert is unsupported: Excel replaces a cell's value.

  The write is one `Range.Value2` assignment. Excel has no per-record undo, so the editor cannot
  close a named undo record the way the Word editor does; it proves the write by reading the
  cell back and hashing it, and calls it one undo step only when the read-back matched the
  replacement and the cell actually changed. The undo path re-reads the cell, refuses if it
  moved since the write, runs `Application.Undo` (the programmatic equivalent of one Ctrl+Z) and
  verifies the original hash came back. A delayed undo could take back a user's later action, so
  the gate pairs apply and undo in one round trip; the tool's apply leaves the undo to the user.
  The write keeps the Word editor's safety shape: a busy guard, a bounded worker, the write
  permit handshake, the foreground and idle check before the permit and again immediately before
  the assignment, the shared IME-composition gate, and no abandonment once the permit is taken.

  A live gate can also fill the whole selected rectangle (at most 100 cells): every cell is read
  before the permission, re-read before the write and refused if any changed, then filled in one
  `Range` assignment, read back cell by cell, and undone once, so one Ctrl+Z restores the entire
  region. Region fill is gate evidence, not a tool action the model can ask for.

  The toolbar's apply card now dispatches through one content edit shape to whichever Office
  channel the captured app uses, so Excel applies the same way Word does; an Excel selection is
  a cell range rather than character offsets, so the receipt reports its selection effect as
  unknown instead of inventing a span.

  `probe-cli excel-gate` runs the live Windows path: it reads the selection, proposes one
  replacement, authorizes it through Guard, applies and undoes it `--runs` times (re-authorizing
  when the per-conversation budget is spent), then fills the selected rectangle and undoes it
  once. It prints counts, bounds, flags, hashes and timings only, never the cell text, the sheet
  name or the workbook path.

  **Live evidence (Windows 11, 2026-12-10).** EVIDENCE_PLACEHOLDER

  Unit tests cover the applied receipt and ref mapping, a stale version, a changed cell, a moved
  target, a read-only cell and a formula value each refused before any write, the apply-and-undo
  outcome mapping, and the region fill receipt. The local gates pass: `cargo fmt --all --check`;
  `cargo clippy --workspace --all-targets --locked -- -D warnings`; `cargo test --workspace
  --locked` (TEST_COUNT passed); and, with `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py`,
  `scripts/ci_i18n.py`, `scripts/ci_usecases.py` (7 scenarios, 49 cases) and the script tests.
  - Closes [#554](https://github.com/Jianyu010/tweakie/issues/554), part of #205.
