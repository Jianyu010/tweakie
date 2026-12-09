- 2026-12-09 — **An action reports what it observed, and verifies only what that proves (#516)**.
  An action receipt now carries an observation of the target: whether the target was still
  present after the action, whether the bound window still existed, whether the target held
  keyboard focus, the target's value after the action, and the verb's postcondition. An
  observation is UI- and audit-only; the model-facing summary keeps `dispatched`, `verified` and
  the effects and never carries the observation, the value or the verb's arguments.

  Verification is the verb's postcondition over that observation: `toggle` requires the toggle
  state to change against the state in the snapshot the action was resolved from, `select`
  requires the node to be selected, `expand` requires an expansion state other than collapsed,
  `collapse` requires collapsed, and `set-value` requires the re-read value to equal the written
  value below the 2 048-character read cap. `invoke` has no generic postcondition and is never
  verified. Today the quiet engine can dispatch `invoke` and `set-value`; the four state verbs
  and their conditions arrive with the verb set that can dispatch them, and a request for one
  still reports `Unsupported`. A re-read at the cap may be a prefix of a longer value, so the
  equality is undecided: the action stays unverified with the existing note, and the audit
  records the postcondition as unknown rather than false. An observation that fails or runs out
  of time leaves its facets unknown, which can only leave the action unverified; it is never
  upgraded to success, the action is not retried because its observation failed, and
  `dispatched` stays separate from `verified`.

  After dispatch the driver observes the target only: the window check is local, one provider
  read answers presence and focus, and `set-value` reads its value through the value pattern.
  The action's result is reported to the caller before the observation runs, and the observation
  gets its own short wait, so a slow or wedged read can only lose facets — it can never turn an
  applied action into an error or change `dispatched`; a missed observation keeps a live
  worker for reuse — the wait is far shorter than the provider's own timeouts — so a merely
  slow read cannot cascade into a failed later request; a worker that never returns is still
  reclaimed by the next request's timeout. The observation checks its own 500 ms budget before
  every remaining read and skips the rest once spent, and `set-value` reuses the value pattern
  the action already held, so an overrunning observation stops its provider work instead of
  occupying the worker through the next request. There is no whole-tree re-read, no
  screenshot and no focus change, and no text or value reaches a log. Unit tests cover every
  verb's condition, the cap boundary, an undecided
  observation and the receipt/summary split; the local format, lint, workspace test, layer, i18n
  and use-case gates pass. A Windows live run against a real window reports, for a button,
  `target_present=true`, `window_exists=true`, no postcondition and `verified=false`; for a text
  field, `set-value` reports the same presence and window facts with a matching bounded
  `value_now` and `verified=true`.
  - Closes [#516](https://github.com/Jianyu010/tweakie/issues/516), part of #425, #210.
