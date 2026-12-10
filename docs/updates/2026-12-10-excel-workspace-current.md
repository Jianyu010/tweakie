- 2026-12-10 — **`workspace.current` answers for the open Excel workbook (#532)**.
  `contracts::WorkspaceInfo` gains three optional metadata fields — `location`, the current place
  inside the workspace as the app names it (an Excel sheet), `selection_address`, the selected
  range's address when the channel addresses a range instead of numeric offsets, and
  `used_region`, the region the app reports holding content. An absent field is omitted, so the
  Word answer's shape is unchanged; the evidence block prints them as `document.location`,
  `selection.address` and `document.used_region`, each reduced to one bounded line.

  A read-only Excel workspace reader joins the Office adapter and reuses the existing COM
  metadata read. It attaches with `GetActiveObject` only (a closed Excel is never started) and
  reads `Workbooks.Count`, `ActiveWorkbook` identity, `Saved`, `ReadOnly`, `HasPassword`, the
  active sheet's name, the sheet's `UsedRange.Address` and, for the active workbook, the
  application's `Selection.Address`. It never calls `Activate`, `Select`, `Text` or any write, so
  the read neither starts Excel, moves the selection nor takes focus. A non-range selection is a
  `Downgraded` note; a focused workbook that is not the active one keeps its sheet metadata but
  reads no selection. The read runs on the same bounded STA worker as the position adapter (2 s
  cap, one in-flight guard per app): a wedged Excel is abandoned and cannot grow a worker per
  read.

  The tool boundary keeps four answers apart: an open workbook (identity from the saved path, the
  web location of an online workbook, or the display name of an unsaved one; `dirty` from
  `Saved`; `secure` unless both `ReadOnly` and `HasPassword` confirm the workbook is writable;
  the sheet and range addresses; `read` as the only declared action), Excel with no open workbook
  (`Unsupported`), a captured app without a workspace channel (`Unsupported`), and a workbook
  that cannot be read (`Failed`). A new office workspace reader picks the Word or Excel channel
  from the captured app and returns the shared metadata; the UI port and the live gate both read
  through it, and PowerPoint or any other app answers not-a-workspace without a COM call.

  `probe-cli workspace-gate` takes `--app word|excel` (Word stays the default) and prints the
  document digest, dirty/secure state, actions, numeric selection, the location, selection
  address and used region as presence flags and digests, and the source — never the workbook
  path, name, sheet or addresses themselves.

  **Live evidence (Windows 11, 2026-12-10).** With an unsaved workbook open in Excel and a range
  selected, `probe-cli workspace-gate --app excel --runs 20` printed `document present (document
  digest …, dirty=yes, secure=false, actions [read], selection none, location present (digest …),
  selection address present (digest …), used region present (digest …), source com)`, the
  not-a-workspace check against another running app, and `metadata p50=17.8 ms p95=40.3 ms`.
  Unit tests cover the saved, web-hosted and unsaved identity, the conservative secure flag, the
  sheet/selection/used-region metadata, the no-workbook and non-Excel answers, the unreadable
  error, channel selection, and the evidence block's new fields.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,364 passed); and, with
  `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py`
  (7 scenarios, 46 cases), `scripts/ci_i18n.py` (594 keys) and the script tests (366 passed).
  - Closes [#532](https://github.com/Jianyu010/tweakie/issues/532), part of #205.
