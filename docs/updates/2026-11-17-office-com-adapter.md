- 2026-11-17 — **Office COM live-position adapter (#234)**: `protocols::OfficePositionProvider`
  implements the document reader's `DocumentPositionProvider` seam for an already-running Word,
  Excel or PowerPoint. It attaches through `GetActiveObject` on the Windows ROT using late
  `IDispatch` binding; there is no `CoCreateInstance`, Open, Save, Close or Activate call, and
  only properties and read-only methods are read. Word reports the current page, page count and
  selection range; Excel reports the active sheet, sheet count, selection address or area count
  and the used range; PowerPoint reports the current slide, slide count and the number of
  selected slides or shapes. Each snapshot carries `FullName`, the display name and `Saved`.
  A non-rooted `FullName` means the document has never been saved: `DocumentLiveState.unsaved`
  is set, the rooted `path` stays `None`, and the reader renders an `unsaved` locator with the
  display name instead of a fabricated path. An `http(s)` `FullName` is instead a saved web
  document: it sets `DocumentLiveState.url`, keeps `unsaved` false and renders a `url` locator,
  since there is no local path to read. An undefined Word page (`wdUndefined`) or a page beyond
  the reported page count is withheld with a note, and an Excel selection that is not a cell
  range is noted without failing the sheet metadata. When the provider finds the saved file
  behind a window whose path the context did not carry, the reader switches to a normal bounded
  file read; an extension it does not parse stays metadata-only and reports the real extension.
  A URL source merges a live state only for the same URL or an identity-less state. Among
  several open documents the adapter prefers the one named by the focused window, then the
  active one, then the first, and records the choice as a note; it inspects at most 64
  documents. Reads run on a short-lived STA thread; the caller's deadline (capped at 2 s) and
  cancellation bound the wait, a timed-out worker is detached, and a per-app busy flag prevents
  a second worker for the same app until it finishes without gating the other two, so a wedged
  Office cannot grow threads. COM failures, timeouts and cancellation become `Issue`s, never
  panics.
  macOS Office returns `Unsupported` pending a separate AppleScript/accessibility adapter; the
  WPS and Notepad adapters remain #235–#236. `DocumentPositionProvider` now lives in
  `readers::position` so an adapter implements it without importing the document-family reader,
  and its state can carry a rooted path, an unsaved marker, a display name and notes.
  `probe-cli` registers the adapter with the document reader. Tests cover snapshot mapping,
  unsaved and drive-relative names, format/app mismatches, multi-document selection, backend
  failure, deadline/cancellation, the cap and the reader's live-only locator. The COM binding is
  compiled on Windows; a live run needs a running Office and is not started by CI by design.
  Refs #205 and #234.
