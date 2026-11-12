# Multimedia readers: evidence block and capability manifest

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: implemented boundary (issue #224, part of #205). Readers and live adapters are
in-flight child issues; the capability statuses below say what is actually verified.**

Stream 1 reads the long content a user is looking at: PDF, web page, video, audio, and the
document family (TXT/MD/DOCX/XLSX/PPTX). The reader boundary is deliberately locator-first: a
URL or file path is already a useful result, and content text is a bounded window that can be
expanded through the evidence handle.

## 1. One `Evidence` item, no parallel contract

A reader returns `contracts::Evidence` with:

| Field | Reader value |
|---|---|
| `tier` | `Tier::Text` |
| `content` | `EvidenceContent::Text(block)` |
| `trust` | `Trust::Untrusted` |
| `provenance.tool` | `pdf_reader`, `webpage_reader`, `video_watcher`, `audio_analyzer`, `document_reader`, `screen_text_reader` |
| `provenance.source` | the locator (URL, file path or unsaved display name), sanitized and bounded like the block, when there is one |
| `provenance.method` | `CaptureMethod::Adapter` |
| `provenance.confidence` | how sure the reader is, not the app's trust |
| `handle` | the caller's `context.expand` handle |
| `cost.time` | what the read spent |
| `redaction` | what the producer removed, with the rule name |
| `estimate_tokens` | `None`; the assembler prices text itself (#109) |

`protocols::ReaderReport` builds this item. The metadata block is the cross-component surface;
there is no new `contracts` type and no new IPC field.

## 2. Block format

```text
schema: tweakie.multimedia-reader/0.1
kind: pdf
app.id: chrome.exe
source.saved: true
source.dirty_source: none
locator.type: file
locator.value: file:///tmp/paper.pdf
locator.confidence: high
position.page: 3
position.pages: 12
attention.selection: the highlighted sentence
content.freshness: saved
content.origin: file
content.position_alignment: same-source
content.chars: 182341
content.included_chars: 16384
content.truncated: true
---
<page three text, bounded>
```

Rules:

- One line per metadata field. Fixed fields are always present; `position:` and `attention:`
  read `unknown` when the reader has no such value. `app.id` is optional: the registry writes
  the focused app's stable id when it has one, so a subscriber can apply its own `denied_apps`
  list and drop the whole reader item; a consumer must not require it.
- Every metadata value goes through `common::one_line` (control characters, U+2028/U+2029 and
  `<`/`>` become spaces), so captured text cannot forge a second field line or close a model
  fence. Dynamic field names are reduced to `[a-z0-9_.-]`.
- `source.saved` is `true`, `false` or `unknown`; `source.dirty_source` names where that came
  from (`title-marker`, an opener's saved flag such as `office-com.Saved`, or `none`). Both are
  always present. `handle.live.*` lines appear only when the result came from a live app: `type`
  is `live`, `pid` and `window` are opaque platform ids, and `process_started_at` is the creation
  stamp used to detect PID reuse (`unknown` when the platform cannot report it).
- `locator.type` is `url`, `file`, `unsaved` or `none`. `unsaved` carries a display name only;
  it is not a path the agent can open.
- The `---` delimiter ends the metadata and starts untrusted, possibly multiline content. The
  content window keeps a per-kind cap (PDF page 16 KiB, web body 64 KiB, transcript 8 KiB) and
  the helper enforces a hard 64 Ki-character ceiling. `content.chars` is the full window length;
  `content.included_chars` is what was emitted. Truncation is explicit.
- Issue lines are `issue.<index>.<kind>: <message>`, so repeated kinds stay distinct and a
  line-oriented parser does not overwrite one with another.
- Content is truncated when the reader calls `content_window`, not at render time: the report
  keeps only the bounded window, while `content.chars` still counts the full input.
- Line order and field names are stable within schema `0.1`. A consumer may reject another
  schema rather than guessing.

`ReaderReport::render()` exposes the block for tests; `ReaderReport::into_evidence(handle,
elapsed)` is the production path.

## 3. Freshness: a path is not the current screen

`content.freshness` is `live`, `saved`, `stale` or `unknown`; **the default is `unknown`**.

- A file path names the last saved bytes. If the opener reports unsaved changes, a file read is
  `stale` and carries an issue; if dirty state cannot be read, it stays `unknown`.
- Dirty state has two sources (#226): an opener's own saved flag, and the marker editors put in
  the window title (`*`, `●`, `•`, `[Modified]`, `[Unsaved]`, `已修改`, `未保存`). A marker
  upgrades a file-backed result to `stale` and records `source.dirty_source=title-marker`. An
  absent marker is not proof of a match, so a clean title stays `unknown`; the title is only a
  hint, never a live read. The heuristic applies only when the report has a saved copy or an
  unsaved document to be about: a file-backed PDF/web/document report, or an `unsaved` document.
  Audio/video titles routinely contain `•`, and a browser title for a URL or app-live page is
  ignored because there is no saved copy to be stale. An unsaved document keeps its marker in
  `source.saved` even though app-live content stays `live`.
- An app-created unsaved document has `locator.type=unsaved` and no path. Its content and
  position can only come from a live channel; a reader must not invent a file path for it.
- `content.origin` is `app-live`, `file` or `file-locator`; `content.position_alignment` is
  `same-source`, `cross-source` or `unknown`. A page number from a live app plus text from the
  saved file is `cross-source`, not proof that they describe the same bytes.
- Live content is `live` even when the buffer is dirty: what the reader took from the app is
  current. A reader's raw `Live` or `Saved` claim without the evidence those words require (an
  `app-live` origin for live, a recorded `source.saved: true` for saved) is downgraded to
  `unknown`; only `stale` and `unknown` pass through without an opener flag. The registry applies
  the title heuristic and attaches the context's handle to an app-live report even when a reader
  forgets, so these rules do not depend on each adapter remembering them.
- A live result emits `handle.live.*`. Before a later expand treats the cached content as
  current, it rechecks the handle: process exit, PID reuse (a different creation stamp for the
  same pid) and window loss each make the handle invalid. An exited process object that another
  handle keeps alive counts as gone, and a recycled window id is accepted only while it still
  belongs to the handle's pid. A UWP app's window belongs to its frame host rather than the
  reported process, so such a handle carries no window and validates by pid and creation stamp.
  Both creation stamps are required to
  claim `live`; a missing stamp leaves PID reuse possible and is `unverified`. A platform or
  driver that cannot answer is `unverified` too, and that is never treated as live. Dead handles
  carry an `Expired` note, unverifiable ones a `Downgraded` note.
- The check is available at the protocol layer; the live adapters (#234–#236) attach the handle
  when they produce live content. `context.expand` currently serves the session's evidence cache,
  so a live re-read is what calls `validate`; until then a stored live item is not refreshed.

## 4. Capability manifest

`protocols::capability_manifest()` parses the embedded `capabilities.json` once and returns the
manifest or an `Issue`. It is the connector's answer to “what can be expected here?”.

Axes:

```
content kind × opener × access mode × field level (L1–L4) × platform × status
```

- **Kinds:** `pdf`, `webpage`, `video`, `audio`, `document`, `screen-text`.
- **Openers:** process or family name (`chrome.exe`, `Acrobat.exe|AcroRd32.exe`, `any`), or the
  human-readable name in `name` for callers that have only a window/display name.
- **Access modes:** `cdp`, `extension`, `uia`, `ax`, `file`, `http`, `http-locator`, `smtc`,
  `loopback`, `ocr`, `com`, `title`, `apple-script`, `project-connector`.
- **Levels:** L1 locator; L2 position/attention; L3 bounded content window; L4 expandable full
  content. `ContentCapability::fields` is the kind's general table; each opener's `provides`
  narrows it to what that combination actually returns.
- **Platforms:** `windows`, `macos`, `linux`, `other`, `any`; `any` applies to every platform.
  `lookup`/`find` drop an entry when none of its channels exist on the current platform, and an
  explicit `find` access mode must be supported there.
- **Statuses:** `tested` (end-to-end), `partial` (tested with a degraded channel), `expected`
  (shared mechanism, not validated), `untested` (no evidence), `unsupported` (refused).

The seed is the exploration's opener combinations (46 entries after splitting the mixed
Firefox/Safari audio row by platform, plus the generic `screen-text` rows). Windows is the only
platform with live exploration evidence. macOS is expected through the existing Accessibility
driver but has not been exercised; Linux is compile/test only. `CapabilityManifest::lookup` returns every matching entry, and `find`
returns the first match across kind, app, platform and access; specific entries precede `any`
entries so a dedicated adapter wins over the generic fallback.

A status is never upgraded by sharing a mechanism. Edge/Chromium, Firefox, Safari, Acrobat,
VLC and similar entries remain `expected` or `untested` until a run produces evidence.

## 5. Adapter order and degradation

From most specific to last resort:

1. specific app adapter (WPS/Office COM, Notepad UIA, platform video)
2. CDP on a controlled browser, or a browser extension
3. UIA/AX
4. SMTC media session
5. file parser for a known path
6. OCR/screenshot

Step 3 has a generic implementation: `AccessibleTextReader` (`screen_text_reader`, kind
`screen-text`) reads the focused window's UIA/AX tree, bounded by depth and node count, and
renders it with the shared `ui_tree` text renderer (#240). It is a fallback reader, not a
specific one: `ReaderRegistry::capture` runs specific readers first and offers this reader only
when no specific reader produced evidence. When a specific reader did produce evidence, the
registry records one `Downgraded` note per skipped fallback instead of running it. A
`screen-text` report has `locator.type=none`, `position.window=<window title>` (falling back to
the context title), `content.origin=app-live`, `content.freshness=live` and
`content.position_alignment=same-source`; truncation lowers confidence. Windows reads through
UIA and macOS through the Accessibility tree; a platform without either returns an unsupported
issue. The read is bound to the context app's process id: a foreground change between context
  capture and the tree read is refused rather than returning another app's text. A secure text
  field's value is never read (macOS checks `AXSubrole` and fails closed when it cannot), an
  empty tree is a `Downgraded` note rather than an empty live block, and a walk stopped by the
  depth, node or time bound sets `content.truncated` and lowers confidence. The read is
  read-only and never focuses, scrolls or activates an element.

A failed adapter is an issue, not a fatal error: the reader keeps what it has, adds
`Issue::downgraded` for the channel it had to skip, and reports lower confidence. It never
scrolls, focuses, clicks, types or writes the clipboard. COM adapters only attach to an
already-running app and never start, save, close or read document text.

## 5a. Probe seam

`protocols::ReaderContext` is the only input a reader sees besides its own budget: the focused
app's id/name/pid/title, browser URL, document path, selection and platform. It is read under the
driver's default-deny allowlist and the request's privacy policy, and it never takes a screenshot.
`ReaderRegistry::capture` runs each applicable read-only reader once and returns evidence plus
notes; `probe::capture_readers_from` reads that context after the Recorder snapshot and applies
the request's deadline and remaining time budget. `probe-cli`'s daemon appends the result to the
observation. The Connector still owns admission, debounce, dedup and leases; dropped requests
never reach a reader, and an empty registry never touches the driver.

## 6. Out of scope for the boundary

Actual PDF/web/video/audio/document readers (#229–#233), CDP/COM/UIA/AX/media-session adapters
(#227/#228/#234–#236), OCR fallback, browser extensions, and platform-specific Feishu-class
integrations are separate child issues. The boundary and manifest must not claim their
capabilities as implemented. The generic accessible-text reader (#240) covers step 3 only; it
is not a per-app adapter and does not replace any of the specific readers above.
