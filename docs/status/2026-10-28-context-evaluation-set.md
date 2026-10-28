- 2026-10-28 — **The context-quality evaluation has a fixed design and fixtures (#15)**: five
  synthetic scenarios (video transcript, PDF figure, long page, injected instruction, CJK page)
  under `docs/research/fixtures/context-quality/`, each with a raw `ContextPacket` (screenshot and
  metadata) and the evidence a grabber should return, plus the judge's required facts and
  forbidden claims. The design compares the raw screen against the compiled context on quality and
  input tokens, with a pinned third-model judge, three repeats and two models; the compiled arm is
  an ideal ceiling until #4 wires the Hunter. The baseline run itself is still to come, with the
  Windows-capable use-case runner.
