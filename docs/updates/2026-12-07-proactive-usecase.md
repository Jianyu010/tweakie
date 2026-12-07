- 2026-12-07 — **Proactive look use cases (#480)**. `usecases/proactive/` adds the runner's
  first real-model proactive scenario: the harness starts the production look schedule before the
  case's steps, keeps the recorder's ring live, and after the steps polls the real `LookHost`
  until it is due. The poll and the call go through the same schedule, interval digest,
  `BubbleGate`, `Ledger` and `inference::judge` structured endpoint the app uses, then settle as
  shown so the decision is charged and deduplicated exactly as in production. The case asserts
  the structured verdict, not the model's choice, and records the decision in
  `metrics.look_spoke`, the spoken line in `answer` and the call's wall time in
  `answer_seconds`; an optional `line_contains` list checks wording when a case is pinned to a
  decision, accepted only with `expect = "spoken"`. A look case declares no `[expect]` or
  `[judge]`: the look path never evaluates them, and accepting them would hide an unchecked
  claim. Two runnable cases pin the look by platform (`look-verdict-macos`,
  `look-verdict-windows`), both probation and weekly because they need an interactive desktop
  with the recorder and a structured endpoint; a subscription login has none, so the attempt
  reports BLOCKED instead of failing. A third case stays documented: a fixed silent or spoken
  assertion would be a coin toss against the present prompt. The runner gains `--model` and
  `--base-url` so an API-key provider or a local OpenAI-compatible gateway can drive a live
  look, with the base URL redacted in `run.json` and the same plain-HTTP warning `eval` prints.
  `--model` and `--base-url` belong to the answering backend; a different `--judge` backend
  keeps its own endpoint and default, and `run.json` records the judge's effective model.
  A `--no-agent` run still polls to `Due` and only then reports BLOCKED, so the ring, schedule
  and gate plumbing is checkable without a model call; the judge's budget is clamped to the
  attempt's remaining wall limit. The use-case spec (§5.1, §6.2, §6.3, §8) and
  `scripts/ci_usecases.py` validate the step's shape. Unit tests cover the decision checks, the
  warning and the tree rules. A live run was recorded on 2026-12-07 (Windows, a local
  OpenAI-compatible gateway at loopback): the case passed, the judge chose silence
  (`look_spoke: false`) and the call took 1.46 s (#482).
  - Closes [#480](https://github.com/Jianyu010/tweakie/issues/480), part of
    [#210](https://github.com/Jianyu010/tweakie/issues/210); live evidence in
    [#482](https://github.com/Jianyu010/tweakie/issues/482).
