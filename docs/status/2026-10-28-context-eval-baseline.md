- 2026-10-28 — **The context-quality set has a baseline (#15)**: `tweakie-usecase eval` runs the
  five fixture scenarios in a raw arm (the committed screenshot and page metadata) and an ideal
  compiled arm (the scenario's evidence in the prompt's text tier), judges every answer with a
  pinned third model, records quality, tokens and latency, and writes `run.json`. The first
  one-repeat baseline on DeepSeek-V4.1-Flash-1017 and Qwen3.8-Flash (judge GLM-5.3-Flash) is in
  `docs/research/2026-10-28-context-quality-evaluation.md` §9: the compiled arm scored 1.00
  against raw's 0.00 on four scenarios and cut median input tokens by 58% and 64%. The
  injection scenario passed in both arms, so it does not yet show a need for #12's fencing.
