- 2026-12-22 — **`content.read` and `content.edit` handle an Excel range, and an arithmetic
  formula can be typed as a formula (#631)**. Selection and used-region reads skip empty cells,
  so a sheet with a large empty area could not be pointed at a specific named block and no write
  could fill an empty rectangle. `content.read` now takes `target = "range"` with `range` in A1
  notation (`C1:D5`, `$C$1:$D$5`, or one cell), bounded to at most 100 cells and to the sheet's
  1,048,576 rows and 16,384 columns; a malformed, missing or oversized range, or one asked of a
  target or channel that has no range, is refused before any COM call. A whole-target read
  (selection, used region or range) whose rectangle is within the same 100-cell cap now also
  returns a range descriptor node after its cells: kind `range`, anchor `Sheet!A1:B2`, a
  four-part version hashed over the document identity, sheet, bounds and every non-empty cell in
  the rectangle, text `"{n} non-empty cell(s) in this range"` (or no text when the rectangle is
  empty), the shared `read` action and `replace` only when the workbook is writable and every
  cell is empty. A cell whose displayed text is empty but that holds a formula or a stored value
  still counts as non-empty and keeps `replace` off, so the display never hides content from the
  fill check; that hidden-content check runs only on targets within the 100-cell cap, so a
  large sparse read keeps its bounded scan, and a cell whose formula and stored-value reads both
  fail counts as occupied rather than empty. The descriptor is emitted only when the read starts
  at the target's beginning
  (no `from` and no cursor or ref); a continuation read pages on without repeating it. Range cells
  carry refs ending in `:{row}:{col}`, the range cursor as `excel:range:{target}:…` pages the
  rectangle without resending earlier cells, and ref/cursor parsing rejects a plain cell form
  naming target `range`, a non-40-hex digest, an empty sheet, out-of-sheet bounds, bounds over
  the 100-cell cap and a cell outside the range's bounds. A cell or range-cell ref re-read
  returns only the one cell it names and reads as empty when that cell has been cleared, rather
  than returning the next occupied cell the scan reaches. A range descriptor edit after the
  active sheet changed is refused as a moved target, not a stale ref. Word and the generic
  live-text channel refuse the range target with their own reason.

  `content.edit` against a range descriptor ref fills the rectangle in one typed commit. The
  apply re-reads the descriptor, refuses a stale version, a moved sheet or bounds, a read-only or
  protected workbook, any non-empty cell and any cell with a data-validation rule before writing,
  then selects the stored rectangle and types one value, committing with Ctrl+Enter; every cell
  is read back and the previous selection is restored. The receipt carries the document, sheet,
  bounds, cell count, read-back hash, verification, whether the fill changed anything, whether
  the one undo step closed, and the effects. Round-trip undo stays a cell edit and refuses a
  range fill as a range, not a cell. A value that starts with `=` is typed as a real formula only
  when the whole formula stays inside the narrow arithmetic grammar: cell references (with `$` and
  `A1:B2` ranges), numbers, whitespace, `+ - * / ^ % ( )` and the pure functions SUM, AVERAGE,
  MIN, MAX, COUNT, ABS and ROUND with comma-separated arguments (ROUND takes two, and any
  function at most 255), bounded in nesting depth; any other `=` formula is refused before
  anything is written as `UnsupportedFormula`, and other formula-like values keep their
  literal-text entry path. A range reference is an array value: it is accepted only where an
  aggregate (SUM, AVERAGE, MIN, MAX, COUNT) consumes it, arithmetic and ABS/ROUND keep an array an
  array, and the top-level result must be a scalar, so a dynamic-array formula can never spill
  outside the cell or rectangle being written. A formula that refers to the cell being written,
  or that forms a dependency cycle among the cells of a filled rectangle after Ctrl+Enter's
  relative adjustment, is refused as `CircularReference` before typing because Excel would show
  its circular-reference modal. The reader's pre-flight check runs the value shape check and that
  rectangle cycle check before returning a ready edit, so the live gate never offers a card for
  a formula that apply would refuse. Before typing, the COM edit checks cycles through existing
  formulas outside the edited cells by walking Excel's dependents transitively: after one probe
  of the target's dependents, each filled cell whose new formula has references walks dependents
  breadth-first from itself, compares every reached active-sheet cell with every new reference,
  and adds an edge from the referencing cell to the filled cell whose dependents reached it,
  without entering the target rectangle whose old formulas are being replaced. A missing
  dependency property (`Nothing`) is a leaf with no dependents, not a failed read. Cross-sheet
  dependency areas keep their owning worksheet and are traversed on that sheet, while only
  active-sheet areas are compared with the new references, so a chain can leave the active
  sheet and still be followed back to it; an area whose workbook path was unreadable falls back
  to matching the active workbook by name when that name is present. Large dependent areas are
  tiled into bounded probes instead of refused by size. The graph over the filled cells
  (references inside the rectangle plus these transitive hits) refuses as `CircularReference`
  when it has a cycle. Dependency probes are capped per answer, per probed rectangle and per
  check, cache a repeated query, honor the deadline and cancellation, and run before the
  selection work and the final foreground, grid-focus and IME checks so those checks stay
  immediately before the keys; only an answer positively confirmed empty skips the extra check,
  while an oversized answer, an unreadable probe, metadata or identity, an exhausted budget or a
  dependency answer that fails during the walk is refused as `DependencyCheckIncomplete` rather
  than claimed circular. A formula
  entry is read back through `HasFormula` and `Formula`:
  a single cell or the top-left cell of a range must match the entered source without case or
  spacing, and every other filled cell must hold a formula, since Ctrl+Enter adjusts relative
  references per cell. A formula read is retried only while the property read fails, not for a
  cell that plainly holds no formula. A formula fill marks every read-back cell that holds a
  formula as occupied even when its displayed text is empty, hashes the rectangle from that
  state and derives `changed` from the hash; a single-cell formula entry also compares the
  read-back formula source with the formula held before the write, so replacing a literal with a
  formula of the same displayed text still reports a change. A literal entry is compared by its
  displayed text; the live gate's region fill always types literal text, carrying the text marker
  for formula-like values. The range fill re-checks every cell's data-validation rule again after
  the permit and before typing.

  The shared tool schema and model-side validation carry the new target and `range` property, the
  ambient harness describes it and renders an empty range, the workspace reader maps a range
  target to Excel and passes the range string, the UI command passes it through, and `probe-cli`
  counts only cell nodes against the cell cap so the descriptor does not displace a cell. Unit
  tests cover A1 parsing, the bounded range read and its descriptor, range cursor paging and
  range-cell ref re-read, a cell or range-cell ref read returning only its cell and empty once
  cleared, refusal of bad and oversized ranges and oversized ref/cursor bounds, no descriptor on
  a continuation or an oversized target, the empty descriptor, a formula-blank cell counting as
  content, the range fill mapping and receipt, refusal of a non-empty, stale, moved (including a
  changed active sheet) or read-only range, refusal of range round-trip undo, the range target
  wiring, the formula grammar's accepted and refused values including the arity bounds and the
  array rule for range references, reference shifting, rectangle intersection, clipping,
  subtraction and tiling and dependency graph cycle detection, circular-reference refusal for a
  cell edit and a range fill
  (including pre-flight
  before any validation read), the formula read-back comparison, proposal binding to a range cell
  or an empty range descriptor inside a multi-node range read, no fallback of an Excel ref to an
  unrelated single node, the read-only empty range message, and the tool-side range validation.
  The shared tool schema and model-side validation also bind a proposal to the exact node the
  request named: an Excel ref never resolves to a different single node left in the read, and an
  empty read-only range descriptor reports that the workbook is read-only or protected rather
  than claiming the range holds content.
  No live workbook was driven in this change; the typed path uses the same native input and
  read-back the #554 gate already proved.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,825 passed, 19 ignored); and, with
  `PYTHONUTF8=1 py -3.12`, `scripts/tests` (407 passed), `scripts/ci_layers.py` (19 crates),
  `scripts/ci_i18n.py` (614 keys) and `scripts/ci_usecases.py` (7 scenarios, 65 cases).
  - Closes [#631](https://github.com/Jianyu010/tweakie/issues/631).
