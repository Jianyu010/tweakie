- 2026-12-10 — **`content.read` reads a bounded page of cells from the open Excel workbook
  (#535)**. The Office content channel gains an Excel reader beside the Word one. It reads the
  active sheet's selection or its used region, one bounded page at a time: at most 20 non-empty
  cell nodes per read, at most 1,500 characters per cell, at most 1,900 estimated tokens per
  page, and at most 200 cells scanned per read while skipping empty ones. A cell longer than the
  cap is cut and carries a visible `[truncated at 1500 characters]` marker inside the cap, so a
  page never exceeds either limit. The page also stops before the model-facing 2,000-token read
  cap: each node's header is estimated with the shared token rule, so the harness never has to
  drop a node and withhold the cursor. When the target continues, the read returns an opaque
  cursor naming the first cell the page did not show, so a text-heavy page still continues
  instead of stranding the rest of the target; the whole sheet is never returned, and a sparse
  used region costs no more than the scan cap instead of one COM call per empty cell.

  Each node is a cell with its sheet address: the ref names the workbook digest, target, sheet
  and absolute cell position, and the four-part version names `excel` as the workspace, the
  workbook's document identity (its saved path, a web location, or the display name of an
  unsaved workbook — never a fabricated path), the `Sheet!A1` anchor and a hash over the raw
  text and the target bounds, so a changed cell or a changed target never keeps its version. The
  node declares `read` as its only action and `com` as its source; the displayed cell text is
  masked with the shared secret rule and the masked text is then cut at the cap, so masking can
  never grow a node past it, and the result reports whether anything was masked. `dirty` comes
  from the workbook's `Saved` flag, so an unsaved workbook is marked live-and-dirty.

  A follow-up ref or cursor is accepted only when this reader handed it out: a malformed value
  or one from another reader, workbook or sheet is refused before any COM call, and the same
  cell in a target that has since moved is refused as soon as the read returns the target's
  bounds. Learning that the target moved costs one bounded page, not a second COM round-trip.
  The target must be one cell range: a multi-area selection, or a selected chart or shape, is
  `Unsupported` with the reason rather than silently concatenated. The Excel channel
  serves the selection and the used region (`ContentTarget::Region` is new, so Word refuses it
  with its own reason) and refuses Word's paragraph and page targets; the shared office content
  reader picks the channel from the captured app, so PowerPoint or any other app answers
  not-a-workspace without a COM call. Reads attach with `GetActiveObject` only, never start
  Excel, and never call `Activate`, `Select`, `Text` or a write, so the selection and the
  workbook are left as they were. A cell, selection or workbook property that cannot be read is
  a failure carrying the COM reason; it is never answered as an empty cell or as "no workbook".

  `probe-cli content-gate` takes `--app word|excel` (Word stays the default). The Excel gate reads
  the selection `--runs` times, follows the returned cursor, re-reads a cell through its ref,
  reads the used region within the same node cap, and checks that a non-Excel app answers
  not-a-workspace. It prints cell counts, character counts, flags and timings only — never the
  workbook path, name, sheet name or any cell text.

  **Live evidence (Windows 11, 2026-12-10).** With an unsaved workbook open in Excel, a 40 × 10
  filled used region, a 100 × 10 selection, a recognized secret in one cell and a cell longer
  than the cap, `probe-cli content-gate --app excel --runs 5` printed `selection page of 17
  cells, 84 chars, redacted=true, continues=true, dirty=yes`, `the cursor continued with 14
  cells; no whole target was returned`, `the cell ref re-read the cell it named`, `used region
  page of 17 cells, continues=true`, the not-a-workspace check against another running app, and
  `read p50=36.5 ms p95=55.1 ms`. The page is shorter than the 20-node cap because the token
  budget stopped it after 17 short cells; the next page carried the 1,500-character cell and
  still continued. A second run in a fresh workbook gave the same counts and flags (`read
  p50=31.0 ms p95=43.4 ms`). After each run the selection still reported 100 rows by 10 columns
  at the same top-left cell, the used region still 40 × 10, and the workbook still unsaved: the
  reads moved nothing and wrote nothing.

  Unit tests cover the bounded page and its version tuple, a version that changes with the target
  bounds, cursor continuation and the start the backend was given, ref re-read, refusals for an
  unissued value, another workbook and a moved target, the empty target, the missing workbook, a
  non-Excel app, the per-cell cut and marker, shared redaction, masking before the cut so it
  cannot grow a node past the cap, the node cap, the scan cap over a sparse region, skipped empty
  cells, out-of-bounds positions, A1 addresses past column Z, and ref/cursor round trips; a
  text-heavy page stops before the token budget and its cursor names the first cell it did not
  show; dispatcher tests cover the channel choice and each channel's target refusals.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,393 passed); and, with
  `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py`
  (7 scenarios, 47 cases) and the script tests (366 passed).
  - Closes [#535](https://github.com/Jianyu010/tweakie/issues/535), part of #205.
