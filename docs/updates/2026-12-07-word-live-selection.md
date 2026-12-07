- 2026-12-07 — **Word's live selection can be read, hashed and told apart from "no document"
  (W0.0/#486)**. `protocols` gains a read-only `WordSelectionReader` beside the metadata-only
  Office position adapter: it attaches to an already-running Word through the ROT and reads
  `ActiveDocument` identity (`FullName`/`Path`/`Name`/`Saved`) and `Selection.Range`'s `Start`,
  `End` and `Text`. It never starts, activates, saves or closes Word and never moves the
  selection or writes; the COM binding has no property put and no Open/Activate path. One read
  returns one of four explicit outcomes: a non-empty `Selected` selection carrying the document
  id, the range, at most 16K characters of text and a stable `sha1:` content hash; an
  `EmptySelection` for a collapsed range; `NoDocument` when Word is closed or has no open
  document; and `NotWord` for another app, with no COM call made. The read runs on a bounded STA
  worker with the caller's deadline and cancellation, so a wedged Word is abandoned and cannot
  stack workers. This is observation only — no Guard and no write tool — and it is the channel
  W0.1's read → hash → proposal → accept → apply → undo gate builds on.
  - Closes [#486](https://github.com/Jianyu010/tweakie/issues/486), part of #205; design:
    `中间产品/127/W-Workspace与工作搭档-设计-2026-12-07.md` W0.0.
