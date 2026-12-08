- 2026-12-08 — **`content.edit(mode=propose)` returns a proposal id and a bounded diff and
  changes nothing (#498)**. The model asks to `replace` or `insert` at a node it read; the tool
  re-reads that node through the bounded read path, passing the model's ref unchanged, so a ref
  this build did not issue, a ref whose target no longer resolves, and a target the read refuses
  all refuse the proposal before any diff exists. The document is never touched: proposal mode
  takes no write path and offers no action, so answering a proposal never produces an
  authorization card and spends no write budget.

  The proposal binds the ref the read resolved, the op, the full new value and the target
  version the read returned, so the stored binding, its version and the receipt name one slice. A node that does not declare the op is refused, an insert with an empty value and a
  replacement identical to the target are refused, and a caller-supplied `expected_version` is
  checked against the fresh read — a stale one is refused with a note to read again and propose
  again. `EditOp` gains `as_str` and `action`, and `EditMode` gains `as_str`, so the receipt
  spells protocol values exactly as they serialize.

  The receipt is one untrusted text block: proposal id, mode, op, document id, ref, anchor,
  version hash, source and `effects: none`, then a diff of only the changed part — the common
  start and end are trimmed — with removed lines marked `- ` and added lines `+ `. Each side is
  cut at half of 2,000 characters with an explicit `[...]` marker and a `Downgraded` issue, while
  the held proposal keeps the full value. When the re-read masked text, the receipt carries the
  same applied redaction rule a read receipt does.

  Proposals live in the run, not in the model: ids come from one counter, each entry expires
  after ten minutes on a monotonic clock so a wall-clock step cannot expire a fresh proposal or
  keep an old one, and the store keeps at most 32, dropping the oldest. The value an apply would
  write is capped at 4,000 characters, and an oversized one is refused before the target is
  read. Lookup prunes expired entries, so the apply path (a later slice) can refuse an unknown or
  expired id instead of writing. Proposing again is always allowed and yields its own id, so a rejected proposal is
  simply replaced.

  `content.edit(mode=apply)` remains an `Unsupported` note naming the missing write adapter; an
  apply that names neither `expected_version` nor `proposal_id` is still refused first, so the
  model learns the real reason. Acceptance is pinned by unit tests for the receipt and diff,
  ref pass-through, unique ids, version match and staleness, undeclared actions, no-op
  refusals, diff bounding, the four read outcomes, and the store's expiry and bound, plus the
  local format, lint, workspace test, layer, i18n and use-case gates.
  - Refs [#498](https://github.com/Jianyu010/tweakie/issues/498), part of #205.
