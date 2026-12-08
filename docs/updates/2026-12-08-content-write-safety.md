- 2026-12-08 — **A content write lands only under the user's hands, once per run, behind one
  authorization card (#502)**. Three gates now sit between an apply and the document.

  The run's write budget is one: `desktop.act` and `content.edit(mode=apply)` share it, and a
  second write tool in the same run is answered `Unsupported` without running or writing. The
  budget is spent when a write actually completes — applied or waiting for the user — not when
  it is asked for: a refused apply rides the next round, so the model can correct its request
  and retry the same proposal id. An apply waiting on the authorization card counts as waiting:
  its result carries a `needs_authorization` action summary even though no evidence exists yet,
  so the run closes and the model cannot queue a second write behind the panel. The completed write closes the tools, so the model's next
  round is a closing answer (the notice says the run's one write is spent or waiting, not that
  it "is done"). `content.edit(mode=propose)` writes nothing and stays free.

  The write port checks the user's hands before it reads or writes: the captured app must be the
  foreground app, and the user must have paused (no input within half a second; a driver that
  cannot report idle time gives no signal). A different foreground app is refused as a
  background write, and an unreadable foreground is refused rather than assumed. The one
  exception is the card's own click: it is the user's authorization, but it is also a fresh
  mouse event that puts Tweakie's panel in front, so the authorized rerun is exempt from the
  hands gate — everything that proves the target still matches the read stays. A range edit
  addresses body offsets through `Document.Range`, so the live selection's story no longer
  refuses it; only a selection edit is checked for being in the body story. The Word editor
  keeps its own double gate inside the undo record — document, IME composition and span hash
  before and after the record opens — so a composition detected at either point ends the record
  and reports `NotDone` with its reason instead of writing.

  An apply with no grant no longer fails silently into a bare `PermissionDenied` note. The write
  port returns `NeedsAuthorization`, the harness holds the resolved request in a UI-only offer
  slot, and the panel shows the same one card as `desktop.act`: app, `content.edit`, the
  structural ref and anchor (never the value), and the session/always grant choices. "Always"
  stores a standing grant through the policy port; the click is generation-checked, so a card
  left on screen across a new or resumed conversation refuses instead of granting into it. The
  click reruns exactly the held request through the port, which re-checks Guard and then the
  editor's span, document and IME gates; the card records the write's outcome. Accepting a
  proposal is not authorization and creates no grant; reads and drafts never ask. An e-stop, a conversation
  reset or a re-authorization drops the unconsumed card, and revoking a standing grant makes the
  next write offer a card again.

  Acceptance is pinned by unit tests for the shared write budget and the closing notice, a
  refused apply that keeps the run open for a retry, an authorization-pending apply that spends
  the write and closes the run, a proposal that does not spend the budget,
  the apply-after-act refusal, the offer recorded for the panel with the resolved request and
  the "nothing written yet" note, the foreground/idle/pause decisions including the authorized
  click's exemption, a range edit under a non-body selection, and the card's structural target
  with no value, plus the local format, lint, workspace test, layer, i18n and use-case gates.
  - Closes [#502](https://github.com/Jianyu010/tweakie/issues/502), part of #205. Refs
    [#501](https://github.com/Jianyu010/tweakie/issues/501),
    [#498](https://github.com/Jianyu010/tweakie/issues/498).
