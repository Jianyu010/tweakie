# Multimedia readers: evidence block and capability manifest

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: implemented boundary (issue #224, part of #205). The PDF, web page, video, audio and
document-family readers are implemented, as are the Office COM (#234), WPS (#235) and Notepad
UIA (#236) live-position adapters; the capability statuses below say what is actually
verified.**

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
schema: tweakie.multimedia-reader/0.2
locator.type: file
locator.value: file:///tmp/paper.pdf
position.page: 3
position.pages: 12
attention.selection: the highlighted sentence
content.freshness: saved
content.chars: 182341
content.truncated: true
content.anchor: page:3
---
<page three text, bounded>
```

Rules:

- One line per metadata field. Only high-signal fields are rendered to the model (#589).
  `locator.type`/`locator.value` appear only when the reader named a locator (not `none`), and
  `locator.value` only when it is non-empty. `position.*` and `attention.*` lines appear only
  when the reader has such fields; an empty section is omitted rather than written as
  `unknown`.
- Every metadata value goes through `common::one_line` (control characters, U+2028/U+2029 and
  `<`/`>` become spaces), so captured text cannot forge a second field line or close a model
  fence. Dynamic field names are reduced to `[a-z0-9_.-]`.
- The machine-side fields stay on `ReaderReport` (and `provenance`) but are not rendered: the
  reader kind (the item's `provenance.tool` names it), `app.id` (the capture allowlist is
  applied before the reader runs; #417), `locator.confidence`, `source.saved` /
  `source.dirty_source` (they decide `content.freshness` and notes), `handle.live.*` (the live
  handle is validated internally), `content.origin`, `content.position_alignment`, the kept
  length and the token estimate. A consumer reading only the block takes its defaults from the
  rules below.
- `locator.type` is `url`, `file`, `unsaved` or `none`. `unsaved` carries a display name only;
  it is not a path the agent can open.
- The `---` delimiter ends the metadata and starts untrusted, possibly multiline content. The
  reader windows are physical character caps sized from `contracts::MAX_BODY_BUDGET` (8,000
  estimated tokens, 32,000 all-Latin characters), so none binds before the largest configured
  body budget; the helper still enforces a hard 64 Ki-character ceiling. The body itself is
  sliced to the caller's `TextBudget` with `common::tokens`. When the body is truncated, the
  block reports `content.chars` (the full window length) and `content.truncated: true`; an
  untruncated body is its own length and emits neither field. `content.tokens` is no longer
  emitted; consumers estimate the body with the shared token basis.
- `content.anchor` appears only when the slice used an anchor other than the head.
- Issue lines are `issue.<index>.<kind>: <message>`, so repeated kinds stay distinct and a
  line-oriented parser does not overwrite one with another.
- Content is truncated when the reader calls `content_window`, not at render time: the report
  keeps only the bounded window, while `content.chars` still counts the full input when the
  block is truncated.
- Line order and field names are stable within schema `0.2`. A consumer may reject another
  schema rather than guessing.

`ReaderReport::render()` exposes the block for tests; `ReaderReport::into_evidence(handle,
elapsed)` is the production path.

When a capture keeps no evidence at all but has notes, the observation seam and the Probe's
reader rung add one status block: the schema marker, up to three deduplicated `issue.*` lines
(plus `issues.more` when capped) and an empty body, with `provenance.tool: capture` (#581,
#589). The block is the model-visible copy of the notes the panel shows, so a miss is never
silence: the live-text reader names it `empty` (the app reports no document content) or
`unreadable` (no text channel, a failed range, a driver or COM error). The zero body means it
never counts as content for the fallback floor, the image reason or the hunt's stop rules, and
`tool: capture` names no reader, so it never becomes the payload's reader part.
A cancelled capture gets no status block: its observation is not published.

## 3. Freshness: a path is not the current screen

`content.freshness` is `live`, `saved`, `stale` or `unknown`; **the default is `unknown`**.

- A file path names the last saved bytes. If the opener reports unsaved changes, a file read is
  `stale` and carries an issue; if dirty state cannot be read, it stays `unknown`.
- Dirty state has two sources (#226): an opener's own saved flag, and the marker editors put in
  the window title (`*`, `●`, `•`, `[Modified]`, `[Unsaved]`, `已修改`, `未保存`). A marker
  upgrades a file-backed result to `stale` and records the dirty source as `title-marker`. An
  absent marker is not proof of a match, so a clean title stays `unknown`; the title is only a
  hint, never a live read. The heuristic applies only when the report has a saved copy or an
  unsaved document to be about: a file-backed PDF/web/document report, or an `unsaved` document.
  Audio/video titles routinely contain `•`, and a browser title for a URL or app-live page is
  ignored because there is no saved copy to be stale. An unsaved document keeps its marker in
  the report's saved flag even though app-live content stays `live`.
- An app-created unsaved document has `locator.type=unsaved` and no path. Its content and
  position can only come from a live channel; a reader must not invent a file path for it.
- The report's internal `origin` is `app-live`, `file` or `file-locator`; its
  `position_alignment` is `same-source`, `cross-source` or `unknown` (neither is rendered,
  #589). A page number from a live app plus text from the saved file is `cross-source`, not
  proof that they describe the same bytes.
- Live content is `live` even when the buffer is dirty: what the reader took from the app is
  current. A reader's raw `Live` or `Saved` claim without the evidence those words require (an
  `app-live` origin for live, a recorded saved flag of `true` for saved) is downgraded to
  `unknown`; only `stale` and `unknown` pass through without an opener flag. The registry applies
  the title heuristic and attaches the context's handle to an app-live report even when a reader
  forgets, so these rules do not depend on each adapter remembering them.
- A live result keeps its live handle (`pid`, `window` and process creation stamp) in the
  report; it is not rendered (#589). Before a later expand treats the cached content as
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
driver but has not been exercised; Linux is compile/test only. Chrome's CDP rows are `tested` on
Windows; Edge, Brave, Vivaldi and Arc remain `expected` until their own run. The shared
controlled-browser channel is compiled on macOS, but no live macOS Chrome run exists, so no
macOS Chrome row claims more than that mechanism. `CapabilityManifest::lookup` returns every
matching entry, and `find` returns the first match across kind, app, platform and access;
specific entries precede `any` entries so a dedicated adapter wins over the generic fallback.

A status is never upgraded by sharing a mechanism. Edge/Chromium, Firefox, Safari, Acrobat,
VLC and similar entries remain `expected` or `untested` until a run produces evidence.

## 5. Adapter order and degradation

From most specific to last resort:

1. specific app adapter (WPS/Office COM, Notepad UIA, platform video)
2. CDP on a controlled browser, or a browser extension
3. UIA/AX
4. SMTC media session (`protocols::media_sessions`, #228)
5. file parser for a known path
6. OCR/screenshot

Step 2's CDP half has an implementation: `protocols::ControlledBrowser` starts a Chromium-family
browser with a fresh private profile and an ephemeral loopback debug port, and `CdpPage` exposes
typed reads for the web, PDF, video and audio readers (#227). It never discovers or implicitly
attaches to a browser the user is already using and never scans for a debug port; an endpoint is
created only for a port Tweakie launched or a port the caller names explicitly. The channel
declares `SideEffect::MutatesShadowView`: it changes only its own shadow view, not the user's
tabs. Third-party browser extensions remain out of scope.

Step 3 has a generic implementation: `AccessibleTextReader` (`screen_text_reader`, kind
`screen-text`) reads the focused window's UIA/AX tree, bounded by depth and node count, and
renders it with the shared `ui_tree` text renderer (#240). It is a fallback reader, not a
specific one: `ReaderRegistry::capture` runs specific readers first and offers this reader only
when no specific reader produced evidence. When a specific reader did produce evidence, the
registry records one `Downgraded` note per skipped fallback instead of running it. A
`screen-text` report has `locator.type=unsaved` with the window title as its display name (a
trailing ` - <app name>` suffix stripped), or `locator.type=file` when the capture named a
document path; `content.freshness=live`, with internal `origin=app-live` and
`position_alignment=same-source`. The app and window title already ride on the sensors item, so
no `position.*` lines are rendered (#589); truncation lowers confidence. The dialogue body window
slices screen text from the tail (`content.anchor: tail`) because the newest part of a chat, log
or editor is at the end. The driver reads the document from its end, so a long document keeps its
newest characters rather than its oldest; a read that can only page forward from the start (WPS
COM, or a provider that cannot move a range) is labelled `head` instead of claiming a tail it
does not have. A selection still takes its own anchor. Windows reads through
UIA and macOS through the Accessibility tree; a platform without either returns an unsupported
issue. The read is bound to the context app's process id: a foreground change between context
capture and the tree read is refused rather than returning another app's text. A secure text
field's value is never read (macOS checks `AXSubrole` and fails closed when it cannot), an empty
tree is a `Downgraded` note rather than an empty live block, and a walk stopped by the depth,
node or time bound sets `content.truncated` and lowers confidence. The read is read-only and
never focuses, scrolls or activates an element.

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

## 5b. Controlled Chromium channel

`ControlledBrowser::launch` starts a Chromium-family browser that the process owns:

- `--user-data-dir` is a fresh directory under the OS temp directory, removed on drop after the
  child process is killed. The user's own profile, history and cookies are never opened, and no
  process is killed by image name.
- `--remote-debugging-port=0` and `--remote-debugging-address=127.0.0.1` bind an ephemeral
  loopback port. The port is read from the profile's `DevToolsActivePort`.
- Headless by default, with background networking, sync, component updates and default apps
  off. `--no-sandbox` is never used.
- The executable is Chrome, Edge, Brave or Vivaldi from its standard install location, or an
  explicit path; family status still follows the manifest (`Chrome` tested on Windows, the rest
  `expected`).

`CdpEndpoint` is always explicit: there is no port scan and no default port, so a normal user
browser is not discoverable. `ControlledBrowser::open` creates a new about:blank target and
`CdpPage` exposes three typed reads:

- `snapshot`: URL, title, selection, scroll fraction, viewport geometry, bounded main text,
  viewport text and links.
- `media_state`: the first `<video>`, else the first `<audio>`: source(s), `currentTime`,
  `duration`, paused/ended, ready state, mute/volume/rate and text tracks.
- `pdf_position`: Chrome's PDF viewer page and total from the `VIEWER-PAGE-SELECTOR` shadow DOM
  in the built-in viewer's extension target; polling is bounded and returns `None` for a page
  that is not a PDF. `pdf_position_with_timeout` bounds the whole probe, including target
  discovery and connect, by the caller's remaining budget instead of the default 8 seconds, for
  a caller that is only testing whether a tab is a PDF.

The transport is a synchronous loopback WebSocket implemented in the crate. It implements only
the subset Chrome uses (the handshake, masked text frames, fragmentation, ping/pong and close)
with bounded messages, so no async runtime or general WebSocket client is added. Only
`Runtime.evaluate` and `Page.navigate` are reachable, and navigation accepts `http`, `https`,
`file`, `data` and `about:blank` only; `javascript:`, `chrome://` and `devtools://` are refused.
A window title or target list cannot make the channel contact a non-loopback host. No third-party
extension is installed, and there is no input dispatch or clipboard API; the built-in PDF viewer
is used read-only. A caller can reach a user's tab only by explicitly naming that browser's
already-open debug port, which is the documented escape hatch, not discovery.

Every command has a hard deadline (3 s discovery/connect, 5 s evaluate, 15 s navigation and
launch, 8 s PDF viewer) and polls reads every 100 ms so `Cancel` is observed while the browser is
quiet. A failed read becomes a `Failed`, `OverBudget`, `Cancelled` or `Unsupported` `Issue`; a
closed browser is a note, never a panic. `cdp_manifest()` declares
`SideEffect::MutatesShadowView`. Linux returns `Unsupported`; macOS compiles the same mechanism
(including `--use-mock-keychain`, so a fresh profile does not touch the login keychain) but has no
live evidence yet. The optional live probe is an ignored Rust test:
`cargo test -p protocols live_chrome_reads_a_page -- --ignored`.

## 5c. Media-session sensor

`protocols::media_sessions` is the read-only SMTC sensor for the video and audio readers (#228).
On Windows it reads `GlobalSystemMediaTransportControlsSessionManager`; the result is a
`MediaSessions` with SMTC's current session and every listed session. Each `MediaSession` carries:

- `app_id` (SMTC's source app user model id), `title`, `artist`, `album`, bounded and sanitized
  through `common::one_line` like every other captured title;
- `playback_state`: `closed`, `opened`, `changing`, `stopped`, `playing`, `paused` or `unknown`;
- `start_seconds` and `end_seconds` from the SMTC timeline;
- `last_updated`, SMTC's `LastUpdatedTime` converted to `SystemTime`;
- `position` with an explicit `source`: `smtc` for the value as reported,
  `smtc-extrapolated` while playing when the sensor advances it by the time since
  `last_updated`; the `observed_seconds` field keeps the raw value and `detail` states the
  estimate, for example `position extrapolated 3.571 s past the last SMTC update`. The estimate
  is clamped only to a well-formed end (`EndTime > StartTime` and non-zero); a zero or
  behind-start end, common on live streams, is treated as unknown and never zeroes the position.
  Every non-playing state keeps its raw position; an update older than five minutes, a future
  stamp or a missing stamp is reported as `smtc` with an explanatory `detail` instead of
  inventing progress;
- a missing position is `None` plus a `Downgraded` issue, and per-field SMTC failures become
  `Failed` issues on the session while the rest of the session is kept.

The read has a default two-second hard deadline (`media_sessions_with_timeout` for a caller's
budget) and observes `Cancel`. WinRT runs on a worker thread that initializes an MTA, so a slow
shell cannot block the caller; if the caller gives up, that worker is detached and exits when its
OS call returns. At most four such workers may be in flight; a read that finds all four busy
waits on a condition variable until its deadline (a freed slot wakes it at once; a short slice
only bounds how long `Cancel` can go unnoticed) and returns `OverBudget` only if none frees up,
so repeated polling of a hung shell cannot accumulate threads. An unreasonably large
timeout that cannot form a deadline is an `OverBudget` issue, not a panic. At most 16 sessions
are returned, with a `Downgraded` truncation note; `current` is
selected from that list and never adds an extra session. The Windows adapter reuses a listed
session when SMTC's current session is one of them (COM identity) instead of reading it twice.

macOS has no stable, permission-safe system-wide Now Playing API: `MPNowPlayingInfoCenter`
describes only the calling app, and the private MediaRemote framework is not used. The sensor
returns `Unsupported` there rather than scraping a player's UI; Linux is unsupported too. The
sensor never plays, pauses, stops, seeks, changes volume or focuses an app, and
`media_session_manifest()` declares `SideEffect::ReadsUserState`.

## 5d. PDF reader

`protocols::PdfReader` is the first concrete reader (#229). It resolves a locator from exactly
two sources:

1. the focused app's `document_path` when it names a `.pdf`;
2. a `file://` PDF URL, or a public `http(s)` URL ending in `.pdf`.

A window title is never a locator. A PDF viewer can display the document's own `Info/Title`
metadata in its title, so a malicious PDF can put any absolute local path there and make the
reader open a different file or a network mount, however carefully the path is validated. Only
the app-reported document path and an explicit URL are trusted; a title that only mentions "PDF"
is likewise not a path. The reader keeps no list of trusted PDF openers, because an opener name
cannot make attacker-controlled title text safe.

A remote HTTP(S) PDF is returned as a URL locator and never downloaded. A missing or unreadable
local file is still a file locator plus a `Failed` issue. A local file is parsed with `lopdf`:

- page count and `Title`/`Author` metadata; a missing outline is normal and only a malformed
  outline becomes a note;
- at most [`PDF_OUTLINE_ENTRIES`] outline entries are counted, and a longer outline is noted;
- only the current page is inlined, capped at [`PDF_PAGE_CHARS`] (16 KiB);
- the full-text character count scans at most [`PDF_SCAN_PAGES`] pages and is marked
  `text_chars_lower_bound` when the scan stopped early; whitespace-only extraction counts as no
  text;
- files over [`MAX_PDF_BYTES`] are not opened, and each page's decompressed stream is bounded;
- encrypted PDFs are refused (`Unsupported`) instead of guessed at or retried with passwords;
- an image-only page yields no text and a `Downgraded` note naming OCR as out of scope.

The current page comes from an injected `PageProvider`; the WPS adapter implements one (#235)
and the Chrome CDP channel will add another (#227). Without a provider the page is unknown: the
block keeps the locator, page count, title/author and outline count, adds a note, and never
guesses page 1. A provider page outside `1..=pages` is a note too. `probe-cli` registers the
reader with the WPS provider; a PDF the context already names still yields its locator and page
text, and a contentless live report leaves the generic accessible-text fallback in place. A
provider may also recover the local path when the context names none: the WPS view reports its
file only on the process command line (`/prometheus /pdf "<path>"`), so `PageProvider` gained
`applies` and `document_path` defaults plus a `viewed_page` result that can carry the viewer's
own total. The default `applies` keeps a provider that predates the method working for a PDF the
context already names, and the reader asks `applies` before any page or path read. Deadline-aware
variants (`document_path_with_deadline`, `viewed_page_with_deadline`) carry the reader's
remaining budget into the provider. The recovered path is rooted and PDF-named, the report notes
that the context did not
name it, and the file's parsed page count remains authoritative over the viewer's total.
The report's internal `position_alignment` is `cross-source` when a live page hint is paired
with text parsed from the saved file (not rendered, #589). The outline is counted by the reader with an entry cap, a depth cap and a
visited set so a cyclic `/Next` chain cannot loop. The reader checks cancellation and the caller's
deadline between steps, opens only a regular file, and has a read-only
`SideEffect::ReadsUserState` manifest. A symlink is followed to its target, and the target must be
a regular file: a link to a FIFO, device or directory is refused like the path itself. The path is
checked before opening, then the opened handle is checked again and the bytes are read from that
same bounded handle, so a file replaced between the two steps cannot become a device or exceed
64 MiB; on Unix the open is non-blocking so a FIFO swapped in after the first check cannot stall
the open while it waits for a writer. A page whose text extraction returns an error is a `Failed`
issue naming the page, not evidence that the document is scanned; the scanned-PDF note requires
an error-free scan, and a scan that examined no page (the deadline expired first) makes no claim
about the document beyond the `OverBudget` note. `lopdf` cannot be interrupted inside one call; the 64 MiB file cap, a 4 MiB per-stream decompression
bound during load (covering eager object and cross-reference streams) and the per-page bound keep
that call bounded. Title and author metadata are capped and found whether `/Info` is an indirect
reference or an inline dictionary. A live page hint on a remote URL is reported as unverified.
Once the context names a PDF, an expired deadline returns the locator and whatever was read with
an `OverBudget` note rather than dropping the result; only a deadline or cancellation before the
locator is resolved discards everything. The `file://` conversion strips a query or fragment,
percent-decodes, accepts only an empty or `localhost` host, and refuses a UNC target on Windows.
That decision is made on the parsed `Path` component prefix (`UNC`, `VerbatimUNC`, `DeviceNS`, and
the catch-all `Verbatim`, which names the device namespace; `VerbatimDisk` stays a local drive),
not on string prefixes, so mixed separators (`/\`, `\/`), an encoded `%5C%5C` and
`\\?\GLOBALROOT\...` are refused too;
on Unix a leading `//` is normalised to `/` so the same URL cannot become a UNC path elsewhere.
Remote URLs and file parsing work on every platform; the live page providers are
platform-specific.

## 5e. Web page reader

`protocols::WebPageReader` (#230) resolves a URL locator first and then reads the best available
channel:

1. an injected live tab snapshot (the controlled Chromium channel, #227), when one is attached;
2. an anonymous `GET` for a public `http(s)` URL, or the file itself for a `file://` HTML
   document.

The locator is the URL in every case. A live snapshot is labelled `app-live` / `live` /
`same-source` and adds the tab's own selection, scroll fraction and a bounded viewport window. A
fetch is labelled `http`, a local file `file`, and its content `None` / `unknown`, so saved and
live evidence cannot be confused. When a live channel errors, the issue is kept and the fetch is
still tried.

The fetch is read-only: no cookies, no browser profile, at most 5 redirects, an 8-second timeout,
and a 5 MiB body cap. A redirect to a loopback, private, link-local or single-label intranet
destination is stopped rather than followed, so a public page cannot turn the daemon into an SSRF
proxy; the initial URL is the page the user is viewing and is fetched as given. The blocking
`send()` runs on a worker that the reader polls against `Cancel`, so cancellation returns
immediately while the request timeout still ends the worker. The body is decoded by its declared
charset, its `<meta charset>`, UTF-8, then Windows-1252. A small readability-style extractor
prefers an `article`/`main`/role=main container, drops navigation, footers, scripts and styles,
and emits clean text; an unclosed script or style consumes to EOF and is dropped, while a void
element such as `<embed>` is skipped before that rule so it cannot end the page early. `<br>` and
`<hr>` keep their line break, and attribute parsing always advances on malformed input. A raw
element closes only on a real end tag (`</scriptx>` does not end a script), while a literal `<` in
prose stays text and an unterminated tag marks the extraction truncated. A local `file://`
document is trusted by its HTML extension rather than re-sniffed by its first 1024 bytes. Class
and id noise hints match whole tokens (a candidate article is never dropped by a hint), and the
attribute budget is document-wide rather than per element. A header charset label that
`encoding_rs` does not know falls through to the `<meta charset>` instead of shadowing it. The inline
body is [`WEBPAGE_BODY_CHARS`] (64 KiB), links are capped at [`WEBPAGE_LINKS`] with 4 KiB reserved
for the link section, and a capped link list is marked `content.truncated` instead of being
presented as the whole page; viewport text is capped at [`WEBPAGE_VIEWPORT_CHARS`] (2 KiB).
Parsing is bounded by node, depth and attribute caps, and decoded entities are resolved without a
script engine; byte slices at the HTML-prologue and entity bounds are clamped to character
boundaries.

A local `file://` document is checked before opening, and the opened handle is checked again
(non-blocking on Unix) so a path swapped for a FIFO or device between the two checks is refused
rather than read without a bound.

Degradation is explicit. An HTTP 401/403/429 is a locator plus a `Downgraded` issue; another
non-success status is `Failed`. A body that is not HTML is not extracted. A login, captcha or
anti-bot wall is detected by a wall marker anywhere, or by a password/CAPTCHA field or a sign-in
phrase only when the page has little text (an ordinary article may embed such a form); it becomes
a locator plus an issue with no content, never an empty success. The same wall and empty-content
rules apply to a live snapshot. Tweakie never bypasses the wall, uses the user's cookies or drives
the user's browser. A `.pdf` URL belongs to the PDF reader instead. The reader checks cancellation
and the caller's deadline, and declares `SideEffect::ReadsUserState`; `probe-cli` registers it
without a live provider. The registry keeps the locator-only report but still runs the generic
accessibility fallback when no specific reader produced content, so a login wall, a JS-only page
or a failed fetch does not lose the visible text the fallback can read; the block's `---`
separator is matched as a whole line so a metadata value ending in dashes cannot be mistaken for
content.

## 5f. Video reader

`protocols::VideoReader` (#231) resolves a locator from the focused app's `document_path` when it
names a local video, a `file://` video URL, or a public `http(s)` URL whose path ends in a known
video extension. A page URL without such an extension is left to a platform adapter, which is out
of scope. `ts`/`mts` are deliberately not treated as video extensions because they also name
TypeScript sources. The reader then reports an explicit position and a bounded caption window:

1. position from an injected `VideoStateProvider` (the controlled Chromium channel, #227) when it
   sees the tab's `<video>`, labelled `cdp`;
2. otherwise the OS media session (#228) for the focused app, labelled `smtc`, with the sensor's
   extrapolation and a `detail`; a session that belongs to another app is refused rather than
   borrowed, and without an app match only an exact normalized title match to the local file
   stem is accepted (a substring or a common stem such as `video` is not);
3. a caller-supplied provider may report a stored position as `file`;
4. when none answers, `position.position_source: none` and the timestamp is `unknown`.

No position source is inferred from the locator. The block always carries `position_s`,
`duration_s` and `position_source`, plus `state`, and an SMTC estimate also carries `estimated`
and `observed_s`. A CDP player that reports 0 s while `readyState <= 1` is still loading: that may
be a seek reset on a source without Range support, so it is reported as `none` with `buffering`
and an issue, never as an exact `0.000`. A stored `file` position is trusted as reported. An
SMTC fallback keeps a primary channel's observed timestamp (including the reset's 0 s) and drops
its buffering flag. A `mediaKeys` element is DRM: the reader records `encrypted`, reports
`Unsupported`, and never parses protected content or extracts its frames.

Captions are decoupled from the player. The candidates are the page's caption/subtitle `<track>`
source, then sidecars next to a local video (`<stem>.vtt`/`.srt` and
`<stem>.<language>.vtt`/`.srt`, found with one flat, bounded directory listing). A page-supplied
`file://` track is accepted only when the locator is a local video and the track is a regular file
in that video's own directory; it is read with the same non-blocking open and handle re-check as
the web reader. An `http(s)` track must be a public destination (a literal loopback, private,
link-local or single-label host is refused before any request, with trailing root dots
normalized first), then it is one anonymous `GET` with the web reader's timeout, redirect policy
and 5 MiB cap, bounded to 1 MiB. A refused track is a note and the sidecar is still tried. Local
VTT/SRT bytes are decoded as UTF-8 then Windows-1252 (never lossy UTF-8 and never through the
HTML `<meta charset>` prologue scan), and a BOM is stripped before parsing. When the local byte cap
cut the file and the cut lands inside a multi-byte sequence, that incomplete tail is truncation,
not another encoding: the valid UTF-8 prefix is kept instead of decoding the whole buffer as
Windows-1252. VTT and SRT cues are parsed without a
browser; a malformed timestamp or a cue that ends before it starts is skipped, and cue text is
capped per cue. The window is ±30 s around the position
(anchor 0 when the position is unknown, with `anchor_source: none`), in time order, at most 40
cues and 8 KiB; a clipped window is `content.truncated`. The block records the caption source,
channel, kind, total cue count, window cue/character counts, anchor and language/label. A missing
caption source does not suppress the locator/position report; the generic accessibility fallback
can still supply visible text.

The report's internal `position_alignment` is `same-source` for a CDP position and a page track,
or for a CDP position whose `src` names the same local file as the sidecar; an SMTC position with a sidecar is
`cross-source`; an unknown position is `unknown`. The position providers receive the caller's
deadline, and the position and caption fetches observe `Cancel` and that deadline; once the
locator is resolved an expired deadline returns what was read with an `OverBudget` note rather
than dropping it.

A keyframe is optional and never a screen capture. An injected `KeyframeProvider` receives the
local file, position and caller deadline; `FfmpegKeyframes` runs `ffmpeg -ss <position> -i <file>
-frames:v 1` with a hard deadline of the smaller of 30 seconds and the caller's remaining budget,
kills it on cancellation, and writes one JPEG to a caller-owned managed directory. A missing ffmpeg is an `Unsupported` note and writes nothing; an encrypted
element is never extracted. `probe-cli` registers the reader without a CDP media-state or
keyframe provider, so a local sidecar (and a caption `<track>` it can reach over HTTP) and the
Windows SMTC fallback work out of the box; a browser position or keyframe joins when a caller
injects the channel. The reader is
`SideEffect::ReadsUserState`; its only write is the provider's managed keyframe, never the user's
window or a screenshots/history path. macOS compiles and tests the same local-file, caption and
ffmpeg paths; the SMTC fallback is `Unsupported` there, and live macOS browser position remains
untested.

## 5g. Audio reader

`protocols::AudioReader` reads a local audio file, a local video file's audio track, an
`http(s)` audio URL, or a streaming app with no file source (#232). It reports the locator,
state, position, duration, the position source (`cdp`, `smtc`, `file` or `none`), the media
element and the CDP `src`. Position follows the video reader's rules: CDP first with the
seek-reset guard, SMTC as a fallback for the focused app (an exact file-stem title match only
when the app id does not match), and a stored `file` position trusted as given. A remote stream
is metadata only: the reader never fetches or records it, and loopback capture remains out of
scope. A streaming app is recognized when the context has no file or audio-extension URL but
the focused app owns an OS media session; it yields a `none` locator, the session's
state/position/duration/title and a `Downgraded` note that content capture is loopback. The
`applies` probe bounds the session enumeration to 500 ms; the read itself uses the caller's
deadline. A successful snapshot is cached per normalized focused app: `applies` may reuse it
for 2 seconds, and a streaming read may reuse the `applies` snapshot only within 1 second;
a later read re-enumerates, so its state and position are current. An app change always
re-enumerates. `applies` and `read` share the same eligibility rule: a document path (blank
counts as absent) or a missing focused app never becomes a streaming source, even on an
explicit read, an `http(s)` URL with a video extension stays with the video reader, an
`http(s)` PDF URL stays with the PDF reader, and a `file:` URL that names no audio or video
stays with whichever reader owns that file.

Transcription is an injected `TranscriptionPort`; this crate bundles no model, starts no
process and never picks an engine silently. Without a port the block still carries the locator
and position plus an `Unsupported` note. A local video needs a separate injected
`AudioExtractionPort`; the built-in `FfmpegAudio` runs `ffmpeg -i <file> -vn -ac 1 -ar 16000 -f
wav -fs <32 MiB>` under the smaller of 30 seconds and the caller's remaining budget, kills it
on cancellation, and removes the temporary WAV after the transcription attempt. It never
removes the source file: canonical-path identity decides, so an extractor returning the video
itself, including a verbatim, symlinked, relative or differently-cased spelling, cannot delete
user media; when identity cannot be proven the file is kept. A track above the 32 MiB cap,
empty or not a regular file is rejected and removed,
so an unusable intermediate does not accumulate. A missing ffmpeg is `Unsupported` and writes
nothing. Encrypted media is detected and never transcribed. Engine segments are validated
(finite, non-negative, ordered times; non-empty text), sorted and capped at 4000; over the cap,
the segments nearest the anchor are kept (the earliest when the anchor is unknown) so a late
position still has a window, and a malformed batch is a `Downgraded` note. The inline window is ±30 s around the
position (anchor 0 with `anchor_source: none`), in time order, at most 60 segments and 8 KiB;
clipping is `content.truncated`. A single segment longer than 2000 characters is clipped, and
that per-segment clip also sets `transcript.truncated` and `content.truncated`, so the block
never claims completeness when text was dropped. The block records the transcript source, channel (`file` or
`extracted`), segment and character counts, window counts, anchor, language and engine detail.
An engine-reported transcript duration fills an absent channel duration. The inline block is
the locator-plus-anchor reference: the full transcript is not inlined and stays behind the
caller's evidence handle (the L4 seam). All provider seams receive the caller's deadline and
observe `Cancel`. The report's internal `origin` is `file`; its `position_alignment` is
`same-source` for a `file` position or a CDP position whose
`src` names that file, `cross-source` for SMTC or an unmatched CDP source, otherwise `unknown`.
`probe-cli` registers the reader without a media-state, transcription or extraction provider,
so it reports metadata and the no-engine note for audio until a caller injects them, and leaves
a local video to the video reader (the audio reader claims a video only when both an engine and
an extractor are injected). macOS compiles the
same local-file, extraction and transcript paths; SMTC is `Unsupported` there.

## 5h. Document reader

`protocols::DocumentReader` reads a TXT, Markdown, DOCX, XLSX or PPTX document named by the
focused app's `document_path` or a `file://` URL, or an `http(s)` URL with one of those
extensions (#233). It reports the locator, the format (`position.format`), a bounded content
window and the structure the file itself carries:

- TXT: the text window, `line_count` and the detected `encoding` (BOM-aware UTF-8/UTF-16, else
  UTF-8, else Windows-1252).
- Markdown: the same, plus an ATX/setext heading outline of at most 200 entries rendered as
  `position.outline.N` values under an 8 KiB total, and the first H1 as `title`.
- DOCX: paragraph text with heading depth from `pStyle`/`outlineLvl`, the paragraph count, an
  outline, and `docProps/core.xml` title/author.
- XLSX: sheet count, and per sheet its name, hidden flag and dimension; the first three sheets
  are previewed for at most 20 rows and 8 columns. Shared strings are resolved; formulas are
  never evaluated, only cached values are shown, with a note.
- PPTX: slide count in presentation order from `ppt/presentation.xml` relationships (falling
  back to numeric part order), slide text and speaker notes, and `slides_read`.

A package is read only from the saved file. The reader opens the bounded regular file (64 MiB
cap) once, re-checks the handle, and parses the ZIP in memory. Package limits are a 16 MiB
decompressed part, 48 MiB decompressed per read, and 10,000 entries; only stored and deflate
entries are accepted, encrypted and ZIP64-size entries are refused, the local header name must
match the central directory, and a size mismatch or an over-declared expansion is a failure.
DOCX/XLSX/PPTX macros are reported by the presence of `vbaProject.bin` and never run; external
relationships are never followed and embedded objects are never extracted. A remote document
URL is a locator only — the reader does not download it. Non-package formats are decoded from
the bounded bytes without a parser library, and a malformed package or missing required part is
a locator plus a `Failed` issue rather than content.

The live position belongs to the running editor, not the file. The seam is
`readers::position::DocumentPositionProvider`, which lives apart from this reader so an adapter
implements it without importing the document-family module. A provider report is merged as
`page`, `pages`, `sheet`, `sheets`, `slide`, `slides`, `line`, `column`, `selection`,
`used_range` and `position_source`; its saved flag sets the report's saved state, and a false
flag makes the file content `stale`. File content is never reported `live`. A provider's `live_format` is
a cheap syntactic check of the focused app: when the context names no path or URL but the app is
a known editor, the reader asks for the live state and uses a `url` or rooted `path` when the
state reports one. A rooted path whose extension the reader parses becomes a normal bounded
file read, with the live position merged as `cross-source`; a path with an extension outside
the parsed set (a macro-enabled or legacy file) stays metadata-only, reports the actual
extension rather than the app's package format, and notes that no content was read. Only
`DocumentLiveState.unsaved` produces an `unsaved` locator with the display name; a provider
that reports neither a location nor `unsaved` yields a `none` locator and a neutral note, so a
provider's missing identity is never called "never saved". A URL source merges a live state
only when the state names the same URL or no identity; a different URL or a local path is a
different document. `notes` carry non-fatal findings such as several open documents. The
reader never fabricates a path.
Without a position the block carries a `Downgraded` note that the live position is unknown, and
the report's internal `position_alignment` is `unknown`; with a position it is `cross-source`,
because the file bytes and the editor's cursor are not proof of the same state (neither is
rendered, #589).

The Office COM adapter (#234) is `adapters::office::OfficePositionProvider`; `probe-cli`
registers it, the WPS provider and the Notepad provider through `LivePositionProviders`, a small
ordered set that asks each adapter and returns the first state. It attaches only through `GetActiveObject` to an
already-running Word, Excel or PowerPoint, reads `FullName`/display name/`Saved`, Word's current
page and page count, Excel's active sheet, sheet count, selection and used range, and
PowerPoint's current slide, slide count and selection size. It never starts, opens, saves,
closes, activates or modifies a document and never reads text or cell contents. The focused
path is preferred among several open documents, then the active one, then the first; each
multi-document choice is a note. A non-rooted `FullName` is unsaved and becomes an `unsaved`
locator with the display name, unless it is an `http(s)` web location: an online
SharePoint/OneDrive document is saved but has no local path, so it is reported as a `url`
locator with the display name and no fabricated path. A current page beyond the reported page
count, or a selection that is not a cell range, is withheld with a note rather than reported
as evidence. Word's page count uses `ComputeStatistics`, which can force repagination on a
large or dirty document; the 2 s bound and the per-app guard keep a slow count from stalling
another app's live position and turn a timeout into a note. Reads run on a short-lived STA
thread; the caller's deadline
(capped at 2 s) and cancellation bound the wait, a timed-out worker is detached, and a per-app
busy flag prevents a second worker for that app until it finishes without gating the others. COM failures, timeouts and cancellation are
`Issue`s, never panics. macOS Office is `Unsupported` until a separate AppleScript/accessibility
adapter exists, and Linux is unsupported.

The WPS adapter (#235) is `adapters::wps::WpsPositionProvider`. For an already-running WPS Writer,
Spreadsheet or Presentation it resolves `KWPS.Application`, `KET.Application` or `KWPP.Application`
to a CLSID and attaches with `GetActiveObject`, exactly like the Office adapter: it reads
`FullName`/`Path`/`Name`, `Saved`, Writer's current page/page count and selection range with its
length, Spreadsheet's active sheet, sheet count, selection and used range, and Presentation's
current slide, slide count and selection size. It never starts, opens, saves, closes, activates or
modifies a document and never reads text or cell contents. An empty or non-rooted `FullName` is
unsaved: the locator carries the display name and the `Path` property is never used as a path,
while an empty `FullName` with a rooted `Path` and a name forms the file path. The same focused,
active, first-document choice and the same per-app worker guards as Office apply; a Writer
document that is not the active one withholds its window-scoped page and selection with a note,
as Spreadsheet and Presentation already do. WPS Office 12 runs all three modules through one
`wps.exe`, so a `wps.exe` window's module comes from the document name the focused context shows
(its path, URL or window title, including WPS's numbered unsaved names such as `工作簿1` or
`演示文稿1`), then from a module-specific app name, and falls back to Writer only when none names
a WPS module. A WPS live position or Writer content read refuses a COM document whose absolute
location (path or URL) or, failing that, whose name differs from the focused window's document; a
titled WPS window whose title names no document is refused, while a context with no document
path, URL or title passes. The WPS PDF view has no COM server: its path comes
from the process command line and its page/total from the UI Automation tree, and the two reads
have separate busy guards so a hung tree read cannot block the cheap path read. The PDF seam
applies only when the focused context itself names a PDF (a `.pdf` path, URL or window-title
token), not merely because the process was launched with `/pdf`; a Writer tab in the same process
is not claimed, and a title-only second PDF tab does not borrow the launch file's path unless its
file name matches. That title-only match is by file name and cannot distinguish two same-named
PDFs in different folders, so the recovered locator is medium confidence and carries a note. The
reader's remaining budget bounds both reads as well as the 2 s cap. The adapter recognises a
`current/total` label (`3/10`, `Page 3 of 10`, `第 3 页/共 10 页`), prefers a label that names a
page over a bare ratio, and refuses to choose between several distinct ratios. If the recovered
path cannot be attributed to the focused view, the reader still reports the live page with no
locator and a note instead of failing. A
bare ratio is accepted only inside the status-bar subtree; document content is skipped, so page
text, a form value or a date (`11/2026`) cannot become a viewer position. A missing label, an
ambiguous tree or a truncated tree is a `Downgraded` issue; a different UIA tree thus yields no
page rather than a guess. The tree is read through the injected driver, which never sets focus;
the command line is opened with query access only. A WPS app on macOS or Linux is still
recognised and reports `Unsupported` rather than no live position; a WPS version with a different
UIA tree is recorded as unverified.

The Notepad adapter (#236) is `adapters::notepad::NotepadPositionProvider`. It claims
`notepad.exe` (or the packaged Notepad AUMID) for TXT, Markdown and unsaved buffers, and reads
the focused text control's caret through the driver's read-only `text_caret` seam: UI Automation
TextPattern2 `GetCaretRange` when available, otherwise a collapsed selection (the insertion point)
from a TextPattern provider; a non-collapsed selection names no active end and is never read as a
caret. The line and column are 1-based; the line number counts line breaks from the document start
to the caret and the column counts characters from the line start. The current line is reported
without its terminator and capped at 300 characters; a longer line is a `Downgraded` note, and so
is a line number or column that the bounded read could not reach (the text before the caret is
capped at 1 Mi UTF-16 units and the line prefix at 65,536 UTF-16 units). A provider failure on one
field is a distinct `Downgraded` note instead of a blank line or a size-limit explanation. A
Notepad window without an active caret — no accessibility tree, no TextPattern, or focus outside
the document — produces `Unsupported` and no position rather than an empty success. The adapter
never focuses, clicks, types, scrolls, writes the clipboard or changes the selection: the driver
only reads the focused element and operates on UI Automation's independent range clones, with a
required PID, a per-window PID and ancestry check, a refusal of find/replace/go-to fields and a
password-field refusal. A read runs on a bounded worker (2 s cap, caller deadline and
cancellation); a timeout, a driver failure and a missing caret are `Issue`s.
The `DocumentPosition` seam gained `line_text` for this adapter and the reader renders it as
`position.line_text`; other document adapters leave it unset. Another platform that reports
`notepad.exe` gets `Unsupported` from the driver.

Hermetic tests cover all five formats, the outline/window caps, encoding fallbacks, the package
bounds and refusals, macro/formula notes, remote locators, provider save/position merging,
live-only unsaved locators, Office and WPS snapshot/path/multi-document selection, Notepad caret
mapping and line capping, timeout and cancellation, the provider set, the WPS command-line and
page-label parsing, and the reader's deadline handling. The COM binding itself is compiled on
Windows and exercised only against a running app by a manual probe; CI's synthetic files cannot
start Office by design. The Notepad adapter and its UI Automation caret helpers have unit tests
and an ignored live probe; CI does not start Notepad. macOS compiles and tests the same
cross-platform paths with `Unsupported` for the live COM and caret channels.

## 6. Out of scope for the boundary

The macOS Office accessibility/AppleScript surface and macOS WPS (follow-ups to #234–#235) and
editors other than Notepad, macro-enabled OOXML
mirrors (`.docm`/`.xlsm`/`.pptm`) and legacy `.doc`/`.xls`/`.ppt` formats as *parsed* formats (the
document reader only parses the formats in #233's scope; when a live state names one, it reports
the locator, the real extension and live metadata without content), OCR fallback, browser
extensions, platform video adapters (Bilibili, YouTube),
concrete transcription engines and models (the port is the boundary), loopback audio capture,
meeting-app integrations, and platform-specific Feishu-class integrations are separate child
issues. The boundary and manifest must not claim their capabilities as implemented. The generic accessible-text reader (#240) covers step 3 only; it
is not a per-app adapter and does not replace any of the specific readers above. The CDP
channel (#227) is a transport and typed probe surface; the PDF and web page readers can consume
it through an injected page provider, but the Probe does not discover or attach to a browser
debug port.
