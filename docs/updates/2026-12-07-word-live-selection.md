- 2026-12-07 — **Word's live selection can be read, hashed and told apart from "no document"
  (#486)**. `protocols` gains a read-only `WordSelectionReader` beside the metadata-only
  Office position adapter: it attaches to an already-running Word through the ROT and reads
  `ActiveDocument` identity (`FullName`/`Path`/`Name`/`Saved`) and `Selection.Range`'s `Start`,
  `End` and `Text`. It never starts, activates, saves or closes Word and never moves the
  selection or writes; the COM binding has no property put and no Open/Activate path. One read
  returns one of four explicit outcomes: a non-empty `Selected` selection carrying the document
  id, the range, at most 16K characters of text and a stable `sha1:` content hash; an
  `EmptySelection` for a collapsed range; `NoDocument` when Word is closed or has no open
  document; and `NotWord` for another app, with no COM call made. A longer selection is fetched
  as a bounded subrange of the selection's own range (one character past the cap), so a
  whole-document selection is never marshaled across processes and a header, footnote or text
  box selection is not read from the body; `End` still reports the full length and `truncated`
  says the text is not the whole selection. The selection is read through the resolved
  document's own active window, so the identity and the text cannot come from two documents, and
  identity-read failures are issues rather than a silent "no document". The hash covers the
  document id, the range bounds and the truncation flag as well as the retained text, with every
  variable-length field length-prefixed so an id or a text that contains separators cannot
  absorb the next field; an edit past the cap that shifts the range still changes it and the
  same offsets in another document do not collide. `truncated` combines Word's UTF-16 position
  span with the fetched text: a span past the read bound means the tail was not fetched, and a
  fetched text longer than the cap is cut to it; a selection of exactly the read bound that a
  non-BMP character keeps within the character cap is read whole and is not flagged.
  The read runs on a bounded STA worker with the caller's deadline and cancellation, so a wedged
  Word is abandoned and cannot stack workers. This is observation only — no Guard and no write tool — and it is the channel
  the later read → hash → proposal → accept → apply → undo gate builds on.
  - Closes [#486](https://github.com/Jianyu010/tweakie/issues/486), part of #205.
