- 2026-11-17 — **Notepad live-position adapter (#236)**: `protocols::NotepadPositionProvider`
  implements the document reader's `DocumentPositionProvider` seam for an already-open Windows
  Notepad document. It claims `notepad.exe` and the packaged Notepad AUMID for TXT, Markdown and
  unsaved buffers, and reads the focused text control's caret through a new read-only
  `OsDriver::text_caret` seam (`CaretRequest`/`TextCaret`). The Windows driver uses UI Automation
  TextPattern2 `GetCaretRange` when the provider supports it, and otherwise the insertion point
  that a TextPattern provider reports as its first selection. The foreground window is checked
  against the capture policy and the expected PID, and the focused element's PID and password
  state are checked again before any text is read. The adapter reports a 1-based line and column
  and the current line without its terminator, capped at 300 characters. A longer line is a
  `Downgraded` note, as is a line number or column outside the bounded read: the text from the
  document start to the caret is capped at 1 Mi characters and the line prefix at 65,536
  characters, so a huge buffer degrades instead of being read in full. A missing active caret —
  no accessibility tree, no TextPattern, or the find bar holding focus — is an `Unsupported`
  issue rather than an empty success. Range operations run on clones, and the driver never
  focuses, clicks, types, scrolls, writes the clipboard or changes the selection. Reads run on a
  bounded worker (2 s cap, caller deadline and cancellation), with a per-provider in-flight
  guard; failures, timeouts and cancellation are `Issue`s, never panics. `DocumentPosition`
  gained `line_text`, rendered as `position.line_text` by the document reader. `probe-cli`
  registers the provider in `LivePositionProviders` after Office and WPS. Other editors are out
  of scope, and macOS/Linux report `Unsupported` through the driver. Tests use a fake caret
  backend plus pure line-number, line-window and column-boundary helpers; CI does not start
  Notepad.
  Refs #205 and #236.
