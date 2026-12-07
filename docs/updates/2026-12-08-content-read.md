- 2026-12-08 — **`content.read` returns one bounded slice and never a whole document (#496)**.
  The shared `common::redact` module masks recognized secrets (private-key blocks, token prefixes,
  `name=value`/`name: value` assignments, including underscore-separated compound names such as
  `DB_PASSWORD`; a colon form is masked even for an all-letter value when the name is a credential
  by itself) before any text leaves the adapter, and the same module will serve the context
  packet. The model chooses the part with `target` — the selection by default,
  or its paragraph or the current page — and a target that contradicts a ref or cursor is refused.
  The Word adapter reads the chosen target through the existing bounded STA worker, clamps a
  requested position into the target's bounds and fetches at most `MAX_CONTENT_NODE_CHARS` (1,500)
  characters; the reader then cuts at the character boundary so a fetch never splits a surrogate
  pair, trims a trailing replacement character, reports a fetch that made no progress instead of
  offering a cursor that would loop, and offers a cursor (`<target>:<position>`) when the target
  continues. A slice that would end inside a private-key block is refused rather than returned,
  because masking needs both markers in one string and the body would otherwise travel in clear
  text; the refusal holds whether or not the slice was cut, the node bound is pulled back so it
  never lands inside a PEM marker or header (a later slice would otherwise start mid-marker with
  nothing to recognize), and certificate or PGP blocks read normally — masking parses each PEM
  label and leaves a certificate that precedes a key in place. A slice that begins inside a key
  is refused as well: the backend reads a bounded lookback window from the target range's own
  story, just before the slice start (never shown to the model), to see whether the block is open
  there, a header the window cuts at the slice start is judged together with the slice's first
  characters, a window that starts inside a private-key header with no END after it is refused
  (the window may start inside the label itself — a suffix of `PRIVATE KEY-----` including its
  final dashes — and the refusal
  requires key-body evidence in the rest of the window, so a prose line that merely mentions the
  label is not refused, while a blank rest stays conservatively refused),
  and a slice carrying a key END with no BEGIN is refused. The shared masking now fails closed:
  an unterminated private-key block is masked to the end of the text, never returned raw. A window that is nothing
  but key body without reaching the story start is refused too, so a key longer than the window
  cannot hide its header beyond it; the window counts as key body only when it holds a long
  mixed-case base64 line, so a blank page or a numeric column does not refuse the read. A ref or cursor is only accepted at a position this reader handed out, so
  a caller cannot invent an offset that starts inside a key body where no header identifies it.
  A ref
  (`word:<sha1 of document id>:<target>:<start>`) names the document without carrying its path, so
  a ref from another document is refused rather than guessed at. The version hash covers the raw
  text and bounds, never the masked text, so a later edit compares against what Word holds.

  Each node carries its ref, kind, text, the actions it supports (`read`, plus `replace` and
  `insert` only when the selection is in the body text and the document is neither protected nor
  read-only), a version and `source: com`. The model receives one untrusted text evidence block
  with the workspace and document ids, kind, ref, anchor, version hash, actions, source, unsaved
  state and `freshness: live`, capped at 2,000 tokens with a `truncated: yes (token limit)` marker
  and a `Downgraded` issue when a later node was dropped. The continuation cursor and its
  `more: yes` line are withheld when a node was dropped, because that cursor skips the node the
  model never saw. Four outcomes stay distinguishable — a slice,
  an empty selection, no open document and a capture that is not a document workspace — and none
  of them fabricates content or triggers an authorization card. An unreadable app keeps its
  `Failed` issue.

  `probe-cli content-gate [--runs N]` measures the selection read's p50/p95, follows a returned
  cursor once, reads the current page through a ref and checks the non-Word answer once; it prints
  bounds, counts, flags and timings only, never the document path, name or text. Acceptance is
  pinned by unit tests for bounded paging, ref and cursor parsing, cross-document refusal,
  redaction with raw-text hashing, the edit-capability gate, the token cap and all four states,
  plus the local format, lint, workspace test, layer, i18n and use-case gates.
  - Refs [#496](https://github.com/Jianyu010/tweakie/issues/496), part of #205.
