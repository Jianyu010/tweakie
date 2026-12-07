- 2026-12-07 — **A first write with no grant now asks for a bounded authorization (#488)**.
  Guard answers `NeedsAuthorization` instead of a flat denial when no grant names the app and
  verb; a request in a mode the grant does not cover stays `PermissionDenied`. The panel's action
  card offers **This conversation** and **Always**, plus Dismiss, and states the budget the
  choice carries: three actions in the conversation and fifteen per hour. For an irreversible
  verb the card is one confirmation instead: it names no standing choice, and the click grants
  for this conversation and consumes the action's confirmation ticket in the same step, so the
  user never gets an authorization card followed by a second confirmation card. Every
  authorization is a real `ActionGrant` with its own budget, so a zero policy-wide budget can no
  longer refuse the first write after the user says yes; per-grant counters are separate from the
  global budget, and a hand-written grant without a budget keeps falling back to the policy
  budget.

  Session grants live in Guard's book: the e-stop and a new or resumed conversation clear them
  along with the conversation's budget share and pending tickets, while the persisted "always"
  grant survives. Re-authorizing refills the grant's session count but keeps its hourly count, so
  clicking the card again cannot lift the rate limit. `Always` is written through the policy port
  (atomically, replacing only the granted verb in that app and mode) and must carry a non-zero,
  bounded budget; an unbounded stored authorization is refused before the file is touched. An
  irreversible verb's ticket is issued and consumed inside the same authorization click, so one
  card authorizes, confirms and runs. The model's ticket-free `ActionSummary` gains
  `needs_authorization`, and the new `authorize_action` command is the only path that writes a
  grant from the UI.
  - Refs [#488](https://github.com/Jianyu010/tweakie/issues/488), part of #205 and the
    prerequisite for the Word end-to-end apply step.
