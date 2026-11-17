- 2026-11-17 — **WPS live-position adapter (#235)**: `protocols::WpsPositionProvider` implements
  the document reader's `DocumentPositionProvider` seam for an already-running WPS Writer,
  Spreadsheet or Presentation, and the PDF reader's `PageProvider` seam for the WPS PDF view.
  The document apps are attached through the `KWPS.Application`, `KET.Application` and
  `KWPP.Application` ProgIDs (resolved to a CLSID, then `GetActiveObject`) using shared late
  `IDispatch` helpers; there is no `CoCreateInstance`, Open, Save, Close or Activate call, and
  only properties and read-only methods are read. Writer reports the current page, page count
  and selection range with its length; Spreadsheet the active sheet, sheet count, selection and
  used range; Presentation the current slide, slide count and selection size. Each snapshot
  carries `FullName`/`Path`/`Name` and `Saved`. An empty or non-rooted `FullName` is unsaved: the
  locator carries the display name and the `Path` property is never used as a path; an empty
  `FullName` with a rooted `Path` and a name forms the file path. A web `FullName` is a saved
  location with a URL locator, and the focused/active/first document choice and the per-app
  worker guards match the Office adapter.
  The PDF view has no COM server. Its file is the argument after `/pdf` on the WPS command line,
  recovered by opening the process for query and reading the command line; its current page and
  total come from the `current/total` label in the PDF window's UI Automation tree, read through
  the injected driver without setting focus. `PageProvider` gained `applies`, `document_path` and
  `viewed_page` defaults, so the PDF reader can obtain a path the context did not name and a
  viewer-reported total while keeping the parsed file's page count authoritative. The recovered
  path must be rooted and `.pdf`-named, and the report notes that the context did not name it. A
  label naming a page (`Page 3 of 10`, `第 3 页/共 10 页`) is preferred over a bare ratio; a bare
  ratio is only trusted inside the status-bar subtree, document content is skipped, and several
  distinct ratios, a missing label or a truncated tree is a `Downgraded` issue, so a different
  WPS UIA tree yields no page rather than a guess. The reader asks `applies` before any page
  read (the default applies keeps a provider that predates the method working for a named PDF),
  and the command-line and UIA reads have separate guards, so a hung tree read cannot block path
  recovery. The PDF seam applies only when the focused context names a PDF, not merely because
  the process was launched with `/pdf`; a Writer tab is not claimed, and a title-only second PDF
  tab does not borrow the launch path unless its file name matches. That name-only match cannot
  tell apart two same-named PDFs in different folders, so the recovered locator is medium
  confidence and carries a note. The title match uses the full file name (spaces and brackets
  included) before the ` - WPS Office` suffix, and when the launch path cannot be attributed the
  reader reports the live page with no locator and a note rather than failing. The reader's
  remaining budget reaches these reads via deadline-aware provider methods, in addition to the
  2 s cap. A Writer document that is not the
  active one withholds its window-scoped page and selection, matching Spreadsheet and
  Presentation. Reads run on bounded workers (2 s cap, caller deadline and cancellation, one
  in-flight guard per app plus separate PDF path and page guards); failures, timeouts and
  cancellation are `Issue`s. `probe-cli` registers the PDF
  reader with the WPS page provider and asks Office and WPS through `LivePositionProviders` for
  document positions. A WPS app on macOS or Linux is still recognised and reports `Unsupported`;
  WPS versions with a different UIA tree are recorded as unverified. Tests use fake
  COM/UIA/command-line backends; CI does not start WPS by design.
  Refs #205 and #235.
