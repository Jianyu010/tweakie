- 2026-12-21 — **Live-text proactive selections keep up to 4,000 characters (#626)**. The look
  packet's selection slice allows 4,000 characters and the Word/WPS reader honoured it, but the
  live-text reader for other apps cut the selection at the 1,500-character body node cap. The
  live-text selection slice now uses its own `MAX_LIVE_TEXT_SELECTION_CHARS` (4,000), while the
  body window stays at `MAX_LIVE_TEXT_NODE_CHARS` (1,500).
  - Closes [#626](https://github.com/Jianyu010/tweakie/issues/626).
