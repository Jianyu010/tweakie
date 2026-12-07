- 2026-12-07 — **A first write with no grant now asks for a bounded authorization
  (A1.6/#488)**. Guard answers `NeedsAuthorization` instead of a flat denial when no grant names
  the app and verb; a request in a mode the grant does not cover stays `PermissionDenied`. The
  panel's action card offers **This conversation** and **Always**, plus Dismiss, and states the
  budget the choice carries: three actions in the conversation and fifteen per hour. Every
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
  irreversible verb still issues its single-use confirmation ticket after the grant, so the card
  may become a confirmation for one more click. The model's ticket-free `ActionSummary` gains
  `needs_authorization`, and the new `authorize_action` command is the only path that writes a
  grant from the UI.
  - Refs [#488](https://github.com/Jianyu010/tweakie/issues/488), part of #205 and the
    prerequisite for W0.1's accept/authorize step.
