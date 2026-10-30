- 2026-10-30 — **A follow-up sends only what changed (#4)**: the session keeps the previous
  finished turn's context description, app/window/URL, capture time and clipped flag in memory
  only; after the hunt the runtime replaces the `sensors` and `selected_text` items with one
  untrusted `tool="diff"` item when the view is the same, the capture is at most 120 s later,
  the previous description was not clipped, the shared lines are still in the same order, and the
  line diff is under 60% of the full text and cheaper than the text it replaces, both measured in
  the assembler's tokens (#109). Images are always resent; a new conversation, a resume, a changed
  app/window/URL, a long gap, a reordered description or a big diff sends the full text. The diff
  item is cached through `insert_keeping`, which never evicts a handle the bundle keeps or one an
  issue advertises (`Issue::handle`), and leaves the cache untouched when it cannot fit, so
  `context.expand` works on the diff and every handle the turn emitted stays resolvable; the trace carries a
  summary plus one "unchanged, omitted" note per replaced item. The system prompt explains a
  `diff` item. The app still sends the packet captured when the panel opened, so a follow-up
  normally reports the context unchanged; per-turn re-capture is not built.
