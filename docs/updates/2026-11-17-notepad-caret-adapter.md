- 2026-11-17 — **Notepad live-position adapter (#236)**: `protocols::NotepadPositionProvider`
  implements the document reader's `DocumentPositionProvider` seam for an already-open Windows
  Notepad document. It claims `notepad.exe` and the packaged Notepad AUMID for TXT, Markdown and
  unsaved buffers, and reads the focused text control's caret through a new read-only
  `OsDriver::text_caret` seam (`CaretRequest`/`TextCaret`). The Windows driver uses UI Automation
  TextPattern2 `GetCaretRange` when the provider supports it, and otherwise a collapsed
  selection (the insertion point) from a TextPattern provider; a non-collapsed selection names no
  active end and is never read as a caret. A request without an expected PID is refused. The
  foreground window is checked against the capture policy and the expected PID, and the focused
  element's PID, window ancestry and password state are checked again on the worker before any
  text is read, so a focus change cannot return another app's or dialog's caret. Find, replace
  and go-to-line fields are not treated as the document. The adapter reports a 1-based line and
  column and the current line without its terminator, capped at 300 characters. A longer line is
  a `Downgraded` note, as is a line number or column outside the bounded read: the text from the
  document start to the caret is capped at 1 Mi UTF-16 units and the line prefix at 65,536
  UTF-16 units, so a huge buffer degrades instead of being read in full. A provider failure on a
  field is a distinct `Downgraded` note, not a blank line or a size-limit explanation. A missing
  active caret — no accessibility tree, no TextPattern, or focus outside the document — is an
  `Unsupported` issue rather than an empty success. Range operations run on UI Automation's
  independent range clones, never on the live selection, and the driver never focuses, clicks,
  types, scrolls, writes the clipboard or changes the selection. Reads run on a bounded worker
  (2 s cap, caller deadline and cancellation), with a per-provider in-flight guard; failures,
  timeouts and cancellation are `Issue`s, never panics. `DocumentPosition` gained `line_text`,
  rendered as `position.line_text` by the document reader. `probe-cli` registers the provider in
  `LivePositionProviders` after Office and WPS. Other editors are out of scope, and macOS/Linux
  report `Unsupported` through the driver. Tests use a fake caret backend plus pure line-number,
  line-window, truncation and dialog-field helpers; CI does not start Notepad.
  Refs #205 and #236.
