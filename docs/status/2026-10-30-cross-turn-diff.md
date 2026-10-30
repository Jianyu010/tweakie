- 2026-10-30 — **A follow-up sends only what changed (#4)**: the session keeps the previous
  finished turn's context description, app/window/URL, capture time and clipped flag in memory
  only; after the hunt the runtime replaces the `sensors` and `selected_text` items with one
  untrusted `tool="diff"` item when the view is the same, the capture is at most 120 s later,
  the previous description was not clipped, and the line diff is under 60% of the full text and
  smaller than the text it replaces. Images are always resent; a new conversation, a resume, a
  changed app/window/URL, a long gap or a big diff sends the full text. The diff item is cached
  like any other, so `context.expand` works on it, and the trace carries a summary plus one
  "unchanged, omitted" note per replaced item. The system prompt explains a `diff` item.
