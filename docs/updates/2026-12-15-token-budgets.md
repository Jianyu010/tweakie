- 2026-12-15 — **Every model-bound text limit is sized in estimated tokens (#585)**. A character
  count means different things by script: 3,000 CJK characters cost about 3,000 tokens, while
  3,000 Latin characters are roughly 750. The same setting therefore carried less information for
  Latin text. The shared basis already existed in `common::tokens` (ASCII 1/4 token, non-ASCII 1
  token, calibrated on the evaluation set); this change makes it the only unit for semantic text
  limits and leaves character counts to physical safety caps.

  `contracts::TextBudget` is a transparent newtype over an estimated token count, so a settings
  value, a reader budget and a physical character window cannot be mistaken for one another. The
  five `[proactive]` settings keep their numbers and ranges but are now
  `body-tokens` (400, 200–2000), `dialogue-body-tokens` (3000, 300–6000), `text-span-tokens`
  (400, 200–800), `digest-span-tokens` (250, 100–500) and `text-floor-tokens` (200, 0–600); their
  ranges come from one `TEXT_LIMITS` table. The settings card and its translations say
  "estimated tokens". A data file that still contains `body-chars`, `dialogue-body-chars`,
  `text-span-chars`, `digest-span-chars` or `text-floor` loads without error: `REMOVED_KEYS`
  strips them and the new defaults apply. There is no alias and no conversion, because the old
  number was a character count and reinterpreting it as tokens would silently change its size.

  `ReaderReport::slice_body(anchor, TextBudget)` is the single slice implementation; the dialogue
  ask, the proactive look and the recorder text ring all pass a token budget, and selection
  centring and the screen-text tail spend it with the shared `window_around`/`window_backward`
  helpers. The reader block keeps `content.chars` and `content.included_chars` exact and adds
  `content.tokens`, so the image fallback floor, the reader ranking, usage recording and digest
  excerpts compare the same estimate without measuring the body again. A body at the floor is
  equal in both scripts: 200 CJK characters and 800 Latin characters are both 200 tokens.

  Reader windows remain physical character caps, but they no longer bind before the largest
  configured body budget: `contracts::MAX_BODY_BUDGET` (8,000 estimated tokens, 32,000 Latin
  characters) sizes the screen-text/document UIA window, the PDF page, the audio transcript, the
  video caption window and the live web viewport. The 64 KiB inline and web/document extraction
  bounds stay. The selected-text field keeps its own 2,000-token budget rather than the body cap,
  and the history description and the payload clip it by that budget (8,000 Latin or 2,000 CJK
  characters): it shares the quick lane with the current screen, and a body-sized selection
  would let one field evict that screen from the bundle.

  Tests cover the transparent `TextBudget` and the shared basis, the five ranges and the removed
  key load, a CJK/Latin/mixed slice and floor, boundary rounding, tail and selection anchors, and
  the reader-window coverage of the largest budget. The local gates pass: `cargo fmt --all
  --check`; `cargo clippy --workspace --all-targets --locked -- -D warnings`; `cargo test
  --workspace --locked` (2,631 passed, 19 ignored); and, with `PYTHONUTF8=1 py -3.12`,
  `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py` (7 scenarios, 63 cases) and the
  script tests (382 passed).
  - Closes [#585](https://github.com/Jianyu010/tweakie/issues/585), part of #205.
