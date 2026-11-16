- 2026-11-13 — **PDF reader (#229)**: `protocols::PdfReader` returns a locator first and only
  then reads a local file. It resolves the focused app's `.pdf` document path, a `file://` PDF URL,
  or a public `http(s)` URL ending in `.pdf`; a remote URL is never downloaded, and a missing or
  unreadable file is still a locator plus an issue. A window title is deliberately not a locator:
  a viewer can show the PDF's own `Info/Title` there, so a malicious file could name any local
  path or network mount. A local file is parsed with `lopdf` (no shell-out): page count,
  `Title`/`Author` (indirect or inline `/Info`), outline count (200-entry cap), and only the
  current page's text (16 KiB inline). The full-text character count scans at most 64 pages and is
  marked as a lower bound when it stops early; whitespace-only extraction is treated as no text,
  and an image-only page is a `Downgraded` note naming OCR as out of scope. Files over 64 MiB and
  per-page decompressed streams are bounded, encrypted PDFs are refused, and cancellation is
  checked between steps. The current page comes from an injected `PageProvider` (the CDP and WPS
  adapters will supply one, #227/#235); without one the page is unknown and the locator/page
  count/title/outline survive with a note instead of a guessed page 1. A live page hint paired
  with saved-file text is labelled `cross-source`. The reader is `SideEffect::ReadsUserState`. A
  provider-less instance is exported but not yet registered in `probe-cli`: it would return
  locator-only evidence and replace the generic accessibility fallback that still supplies visible
  PDF text, so it joins the registry with a CDP/WPS page provider (#227/#235). Hermetic tests
  build synthetic PDFs for page text, locator forms (document path, `file://`, remote URL, and a
  title that must not resolve), missing, encrypted and oversized files, out-of-range hints,
  scanned pages, symlinked targets, inline `/Info`, cancellation and the read-only manifest.
  Review hardening: `lopdf` loads with a 4 MiB per-stream decompression bound covering eager
  object/xref streams, title/author metadata is capped, and a live page hint on a remote URL is
  reported as unverified. Once the locator is known, an expired deadline returns the collected
  report with an `OverBudget` note instead of dropping it, and a symlink is followed to its target,
  which must still be a regular file. The `file://` conversion rejects a non-`localhost` host and
  detects a UNC target from the parsed `Path` prefix (`UNC`, `VerbatimUNC`, `DeviceNS`) rather than
  string prefixes, so mixed separators and an encoded `%5C%5C` are refused; the catch-all
  `Verbatim` prefix is refused as well, which keeps `\\?\GLOBALROOT\...` out while
  `\\?\C:\...` stays a local drive. The path is checked before opening and the opened handle is
  checked again, and the bytes are read from that same handle under a 64 MiB cap, so a file
  replaced between the checks cannot become a device or grow past the bound; on Unix the open is
  non-blocking so a FIFO swapped in after the metadata check cannot stall it. A page whose text
  extraction fails is reported as a `Failed` issue naming the page instead of the scanned-PDF
  note, which now requires an error-free scan; a scan that examined no page (deadline expired
  first) says nothing about the document. No live PDF viewer evidence is claimed, and the
  capability manifest keeps its existing statuses. Refs #205 and #229.
