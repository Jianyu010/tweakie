- 2026-12-17 — **Text ring: one reader body-acquisition path, app display name, derived item
  interface (#599)**. The text ring was the only consumer of the reader seam that did not take
  its body from the structured report: the sampler captured through `ReaderRegistry::capture`
  with the ring's `text-span-tokens` budget, then parsed the rendered block back and applied a
  head-first `take_prefix` on top of the reader's anchor-aware slice. A tail-anchored screen
  text (the newest text sits at the end) was therefore restarted at its head.

  `ReaderReport::part()` now builds the structured `ReaderPart` (tool, locator,
  position/attention, freshness, current body, source length only when truncated, slice anchor)
  directly from the report, and `ReaderCapture` carries `parts` beside `evidence` with
  `first_body_part()`. The text sampler reads that part as-is, with no second cut; the ask path
  still slices the same report at `dialogue-body-tokens` (3 000). Anchor-aware truncation also
  applies to the Recorder's re-cap (`TextRing::record` / `set_max_tokens`) and the proactive
  digest's excerpts: a tail-anchored body keeps its end, with the ellipsis moved to the cut
  side.

  `TargetKey` gains `app_name` (the driver's app display name, `#[serde(default)]` so older
  payloads load) beside `app_id`, which stays the identity/dedupe key: `TextRing::record`
  compares only `app_id`, `host` and `document` plus the hash, so a display name that appears
  or changes between samples neither duplicates an entry nor is lost on refresh. A budget change
  moves the reader's slice of the same page: `set_max_tokens` marks the held entries stale (and a
  sample `record` has to cap on arrival is stored stale too), and the next sample of the same
  target and anchor replaces one whatever its body says, so shrink and grow refresh one entry
  and its hash. The app name is not shown in labels as an identity; `ambient_rt::text_ring::ring_items` derives model-facing
  `RingItem`s for spans in `(since, at]`, newest first, up to a count and token budget: a short
  source label (host, then document, then app display name; empty when none is known, never the
  raw app id), the anchor, an anchor-aware excerpt, and the source length only when the excerpt
  is shorter. `RingItem::render()` prints one line
  (`HH:MM (source, anchor): "text" [N chars in all]`, head anchor omitted) and never carries the
  hash. The shared anchor label also fixes the viewport ratio: `scroll_pct` is a 0..=1 fraction,
  so it now renders as `scroll 40%` rather than `scroll 0%`. The interface has no callers yet;
  how and when it reaches a prompt is decided later. Spec §2.2 and `docs/current-status.md`
  describe the shape; `usecases/` needs no change (the `page-text` case reads the ask timeline
  and does not inspect ring targets).

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,695 passed, 19 ignored); and,
  with `PYTHONUTF8=1 py -3.12`, `scripts/tests` (382 passed), `scripts/ci_layers.py` (19 crates)
  and `scripts/ci_usecases.py` (7 scenarios, 64 cases).
  - Closes [#599](https://github.com/Jianyu010/tweakie/issues/599).
