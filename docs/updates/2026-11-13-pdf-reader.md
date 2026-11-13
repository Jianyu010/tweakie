- 2026-11-13 — **PDF reader (#229)**: `protocols::PdfReader` returns a locator first and only
  then reads a local file. It resolves the focused app's `.pdf` document path, a `file://` PDF URL,
  a public `http(s)` URL ending in `.pdf`, or an existing PDF path in the window title; a remote
  URL is never downloaded, and a missing or unreadable file is still a locator plus an issue.
  A local file is parsed with `lopdf` (no shell-out): page count, `Title`/`Author`, outline count
  (200-entry cap), and only the current page's text (16 KiB inline). The full-text character count
  scans at most 64 pages and is marked as a lower bound when it stops early; whitespace-only
  extraction is treated as no text, and an image-only page is a `Downgraded` note naming OCR as
  out of scope. Files over 64 MiB and per-page decompressed streams are bounded, encrypted PDFs
  are refused, and cancellation is checked between steps. The current page comes from an injected
  `PageProvider` (the CDP and WPS adapters will supply one, #227/#235); without one the page is
  unknown and the locator/page count/title/outline survive with a note instead of a guessed page
  1. A live page hint paired with saved-file text is labelled `cross-source`. The reader is
  `SideEffect::ReadsUserState`. A provider-less instance is exported but not yet registered in
  `probe-cli`: it would return locator-only evidence and replace the generic accessibility
  fallback that still supplies visible PDF text, so it joins the registry with a CDP/WPS page
  provider (#227/#235). Title-derived paths are accepted only from a known PDF opener and only as
  absolute local paths (no UNC, no relative names), and are probed in `read` rather than in
  `applies`. Hermetic tests build synthetic PDFs for page text, locator forms (file, `file://`,
  remote URL, title), missing, encrypted and oversized files, out-of-range hints, scanned pages,
  cancellation and the read-only manifest. Review hardening: a title-derived path must be on a
  local volume (mapped Windows drives and Unix network mount roots are refused), a decoded
  leading `//` in a `file://` URL cannot become a UNC path, `lopdf` loads with a 4 MiB
  per-stream decompression bound covering eager object/xref streams, title/author metadata is
  capped, a live page hint on a remote URL is reported as unverified, and a post-parse deadline
  returns the collected report with an `OverBudget` note instead of dropping it. No live PDF
  viewer evidence is claimed, and the capability manifest keeps its existing statuses. Refs #205
  and #229.
