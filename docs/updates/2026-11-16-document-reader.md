- 2026-11-16 — **Document-family reader (#233)**: `protocols::DocumentReader` reads a TXT,
  Markdown, DOCX, XLSX or PPTX named by the focused app's `document_path` or a `file://` URL and
  returns the locator, the format and a bounded file-content window plus the structure the file
  carries. TXT reports its line count and BOM-aware encoding; Markdown adds an ATX/setext
  heading outline (at most 200 entries rendered as `position.outline.N` under an 8 KiB total)
  and the first H1 as the title; DOCX adds paragraph text, `pStyle`/`outlineLvl` headings, a
  paragraph count and core-properties title/author; XLSX adds sheet names, hidden flags and
  dimensions with a 3-sheet × 20-row × 8-column grid preview and resolved shared strings;
  PPTX adds presentation-order slides through `presentation.xml` relationships (falling back to
  numeric part order), slide text and speaker notes, and a slide/read count. Formulas are never
  evaluated (cached values are shown with a note), macros are detected by `vbaProject.bin` and
  never run, external relationships are never followed and embedded objects are never
  extracted. A remote document URL is a locator only; the reader does not download it.
  OOXML packages are parsed in memory by a bounded reader added with the change: a 64 MiB
  package, a 16 MiB decompressed part, 48 MiB decompressed per read, 10,000 entries, stored and
  deflate methods only, encrypted and ZIP64-size entries refused, local/central names matched,
  and declared sizes checked against the bytes actually produced. A malformed package or a
  missing required part is a locator plus a `Failed` issue. The live position belongs to the
  editor: the reader accepts an injected `DocumentPositionProvider` (implemented by the Office
  COM, WPS and Notepad adapters of #234–#236) and merges page/sheet/slide/line/column and the
  opener's saved flag, but never imports those adapters and never calls file content `live`; a
  false saved flag makes it `stale`, and a live position makes alignment `cross-source`. Without
  a position the block carries a `Downgraded` note. `probe-cli` registers the reader without a
  provider. Hermetic tests cover all five formats, the caps, encoding fallbacks, the ZIP bounds
  and refusals, macro/formula notes, remote locators, provider save/position merging, package
  errors, cancellation and deadlines. No live editor position is claimed; macOS compiles and
  tests the same file paths.
  Refs #205 and #233.
