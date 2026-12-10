- 2026-12-10 — **`content.edit(mode=propose)` proposes a bounded cell edit on the open Excel
  workbook (#542)**. A cell read from a workbook that confirmed it accepts changes now declares
  `replace` beside `read`, so the existing proposal path works for one cell: the tool re-reads
  the cell through the ref the model was given, checks the echoed `expected_version`, and returns
  a proposal id, the target ref and version, and a bounded diff of the displayed cell text. A
  read-only or password-protected workbook keeps `read` only, so a proposal against it is refused
  as unsupported instead of offering a write the workbook never confirmed; both write-state
  properties are read through the same COM worker, and an unreadable one is treated as not
  writable. The read still returns one cell page, never the sheet, so the proposal receipt shows
  the target cell alone under the existing character and diff caps.

  A target now holds at most one live proposal: inserting a new proposal for the same ref drops
  the held one first, so a superseded proposal id can no longer be applied against a target the
  newer proposal was built from. Proposals for other targets are untouched, and the ten-minute
  expiry and the 32-entry bound stay as they were. Proposal mode still takes no write path and
  offers no action, so answering a proposal produces no authorization card, spends no write
  budget, and leaves the cell, selection, active sheet and workbook state unchanged.

  `probe-cli content-gate --app excel` now also runs a proposal through the real content tools
  against a write port that refuses every write: it checks that the receipt carries a proposal
  id and `effects: none`, that no action is offered, and that a fresh read of the same ref still
  hashes the cell text it had before the proposal. The gate prints only counts and flags, never
  the cell text.

  **Live evidence (Windows 11, 2026-12-10).** With an unsaved workbook open in Excel and one cell
  selected, `probe-cli content-gate --app excel --runs 3` printed `selection page of 1 cells, 8
  chars, redacted=false, continues=false, dirty=yes`, `the cell ref re-read the cell it named`,
  `the proposal returned a bounded diff of 338 chars, no action, and the cell did not change`,
  `used region page of 15 cells, continues=false`, the not-a-workspace check, and `read
  p50=19.1 ms p95=56.2 ms`. After the run the selection was still the same single cell and the
  workbook still unsaved: the proposal wrote nothing. The gate printed no cell text.

  Unit tests cover a writable cell declaring `read` and `replace`, a read-only workbook declaring
  `read` only, a second proposal for the same target replacing the first and retiring its id,
  and the existing proposal receipt, stale-version and undeclared-action refusals. The local
  gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets --locked -- -D
  warnings`; `cargo test --workspace --locked` (2,404 passed); and, with `PYTHONUTF8=1 py
  -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_i18n.py` (616 keys),
  `scripts/ci_usecases.py` (7 scenarios, 48 cases) and the script tests (366 passed).
  - Closes [#542](https://github.com/Jianyu010/tweakie/issues/542), part of #205.
