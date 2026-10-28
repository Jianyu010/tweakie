- 2026-10-28 — **The context compiler costs non-Latin text honestly (#109)**: the assembler
  measures text in quarter-tokens — Latin at four characters per token, every non-ASCII character
  at about one token — and one helper drives both the estimate and the truncation, so CJK or
  emoji-heavy evidence no longer overshoots `Budget::tokens` by 3–4× and the trace agrees with the
  bundle it describes. The ratios are still placeholders until they are calibrated against the
  evaluation set (#15).
