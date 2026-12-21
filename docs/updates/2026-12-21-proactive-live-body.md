- 2026-12-21 — **A proactive look reads its selection and body from any allowed app (#621)**.
  The work packet now carries a selection and a body read from the frontmost allowed app through
  the local readers, not only a Word selection and paragraph window. `WorkPacket.body` replaces
  `local_window` and `SliceKind::Body` replaces `SliceKind::Paragraph`, so a slice is fenced as
  `selection-com`, `body-com`, `selection-ax` or `body-ax` and named as the reader's body.

  `ui::proactive` builds a packet from a `PacketRead` (the driver, the captured front's
  `ReaderContext`, the `proactive.body-tokens` budget and the privacy policy's `include_selection`).
  On Windows, Word stays on its COM reader; WPS Writer tries its COM reader and falls back to
  the live-text reader; any other allowed app (and any app on another platform) reads through
  `LiveTextContentReader::read_body`, which returns
  the selection and a body window around a unique selection anchor (half the budget before it, the
  rest after it, capped to one node; the document head without a unique anchor or with the
  selection withheld). Word's COM paragraph window now starts at most half a node before the
  selection so the caret stays inside the capped slice. Only local readers run: no fetch chain,
  web request or file read. The existing app allowlist, capture pause and policy revision checks
  still gate the read; the live-text channel is skipped when Accessibility is reported denied,
  password fields are refused by the reader, text is masked, and the reader's deadline and cancel
  travel through.

  When the body already carries the selection, the selection slice is omitted so the text
  appears once; the readers decide that on the raw range, not the masked text, so distinct
  secrets that mask to the same token or an ambiguous selection are never dropped by mistake.
  Word's COM window read reports the caret's character offset in the slice, so a bare-caret
  body window centres on the caret rather than the slice midpoint; the selection's version still
  decides the packet's target, and the body's version stands in for a bare caret. Versions and
  the settle-time re-read cover non-Word sources too: the live-text channel's workspace id
  (`web` or `live`), document id, `selection:<chunk>` / `body:<chunk>` anchor and slice hash,
  read through the same context and live handle as the packet.

  Unit tests cover the body read's unique and ambiguous anchors, withheld selection, password
  refusal, node cap, masking, raw-range dedup and missing handle; the selection/body dedup,
  fence names, live workspace versions, Word caret anchor and Accessibility permission gate.
  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,767 passed, 17 ignored); and,
  with `PYTHONUTF8=1 py -3.12`, `scripts/tests` (407 passed), `scripts/ci_layers.py` (19
  crates), `scripts/ci_usecases.py` (7 scenarios, 64 cases) and `scripts/ci_i18n.py` (636 keys).
  The live macOS path and a live non-Word desktop recording were not run on this Windows
  machine.
  - Closes [#621](https://github.com/Jianyu010/tweakie/issues/621).
