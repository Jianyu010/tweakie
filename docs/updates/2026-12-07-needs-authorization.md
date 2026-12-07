- 2026-12-07 — **A first write with no grant now asks for a bounded authorization (#488)**.
  Guard answers `NeedsAuthorization` instead of a flat denial when no grant names the app and
  verb; a request in a mode the grant does not cover stays `PermissionDenied`. The panel's action
  card offers **This conversation** and **Always**, plus Dismiss, and states the budget the
  choice carries: three actions in the conversation and fifteen per hour. For an irreversible
  verb the card is one confirmation instead: it names no standing choice, and the click grants
  for this conversation and consumes the action's confirmation ticket in the same step, so the
  user never gets an authorization card followed by a second confirmation card. Every
  authorization is a real `ActionGrant` with its own budget, so a zero policy-wide budget can no
  longer refuse the first write after the user says yes; a card-authorized action moves only its
  grant's counters and never consumes the policy-wide allowance a hand-written grant falls back
  on, and a hand-written grant without a budget keeps using the policy budget.

  Session grants live in Guard's book: the e-stop and a new or resumed conversation clear them
  along with the conversation's budget share and pending tickets, while the persisted "always"
  grant survives. Re-authorizing refills the grant's session count but keeps its hourly count, so
  clicking the card again cannot lift the rate limit. An authorization is refused rather than
  half-applied: the stop is re-checked under Guard's book lock, the audit line is written before
  the grant is stored, and an `Always` store that fails is audited and reports the error, so a
  standing grant never outlives a refused card. `Always` is written through the policy port
  (atomically, replacing only the granted verb in that app and mode) and must carry a non-zero,
  bounded budget; an unbounded stored authorization is refused before the file is touched. An
  irreversible verb's ticket is issued and consumed inside the same authorization click, so one
  card authorizes, confirms and runs. The model's ticket-free `ActionSummary` gains
  `needs_authorization`, and its one-line render tells the model the user is being asked for
  authorization rather than that the action failed; the new `authorize_action` command is the
  only path that writes a grant from the UI, and the card's note is cleared when the card is no
  longer an authorization. A policy file that cannot be read or parsed still fails closed: the
  gate refuses the action instead of offering to authorize over the empty default that lost the
  persisted e-stop and irreversible list, and the panel's note explains why. A click that arrives
  after a new or resumed conversation started is refused as well: each session reset moves a
  conversation generation, and an authorization names the generation its card was offered in, so
  its grant can never land in a conversation that did not give it. Only a card that asked for
  authorization answers this command, and an `Always` click is refused when the verb is
  irreversible at click time even if the card was offered before the policy changed; the refusal
  is explained on the restored card and disables the standing choice instead of silently
  redrawing the same button, and the note disappears with the card when it is answered; a standing
  grant never consumes an irreversible verb's confirmation ticket on its own, so the ticket
  stays for its confirmation card. Per-grant counters are dropped once an hour passes with
  nothing left to count, so the bookkeeping stays bounded.
  - Refs [#488](https://github.com/Jianyu010/tweakie/issues/488), part of #205 and the
    prerequisite for the Word end-to-end apply step.
