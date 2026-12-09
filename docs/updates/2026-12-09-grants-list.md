- 2026-12-09 — **Standing action grants are visible and revocable in Settings (#522)**.
  The Access page now lists every grant in the action policy: the app identifier as stored, the
  covered verbs, the mode and the budget, all read-only; a hand-written grant without its own
  budget shows the policy-wide allowance the gate applies. The list comes from the same policy
  object the action gate reads on each check, so it follows hand edits to the file and a grant
  written by an "always" authorization appears without a restart. An unreadable or fail-closed
  policy shows its note above the list, and the list itself says it is unavailable instead of
  presenting an empty grant set as the whole story.

  Each row has Revoke. The revoke runs under the same policy-change lock as the allowlist edits
  and the final provider send, then writes the policy through the guard, so the file and the
  live gate agree before the call returns. Gate checks read the policy under the same book lock
  the revoke holds, and confirmations do too, so a check already in flight cannot resume on the
  grant that was just withdrawn. A real removal is audited as a revocation; a revoke that
  matches no standing grant is audited as such instead of overstating the change. If the audit
  cannot be written after the policy write, the revoke still drops the conversation copy and
  cancels the outstanding confirmations, and the command still returns the fresh list with the
  audit failure as a warning, so a failed audit never leaves the store and the gate disagreeing
  or the page claiming a revoke that took effect did not happen. The conversation's copy of the same app, verbs and
  mode is dropped, and outstanding confirmations for those verbs are cancelled; the next action
  that needs the permission asks for authorization again. The panel's pending card is dropped when it is the offer the revoked grant backed — an
  action card with its ticket, a content write card with the authorization its click would
  make — so the panel never offers a Confirm or an Allow that cannot run or would re-create the
  permission just withdrawn; the rest of the run's tool calls stay dispatchable. Revoking a verb
  the grant does not cover, or repeating a revoke, is
  a no-op, and a missing policy file is not created; a no-op does not pin the store's memo, so a
  concurrent hand edit is still seen on the next read. A row with no usable verb (a hand-written
  grant whose verbs are all blank) withdraws that grant alone and touches neither another grant
  for the same app and mode nor any confirmation, since it never covered an action; revoking any
  other row leaves such an untouched blank row in place, so a revoke only removes what it
  selected; a
  hand-written grant that mixes usable and blank verbs is withdrawn whole when its last usable
  verb is revoked, rather than surviving as a verb-less row; a grant with
  no app is not listed because it can never cover an action either. Executed actions are not rolled back, and the
  e-stop state is untouched. The command returns the fresh list, so the page renders what the
  store holds rather than assuming the removal, and reports whether a stored grant actually
  changed, so a no-op says the list is already up to date instead of claiming a revocation; a
  no-op whose audit line also failed shows that error rather than only recoloring the message. The page allows one revoke at a time, so two
  overlapping responses cannot repaint a list that still contains a grant the other request
  removed; the grants Refresh button is disabled while a revoke runs, and a state refresh that
  started before the policy write cannot repaint the older list — it re-reads once the revoke
  settles. Listing and revoking dispatch no actions and do not take focus.

  Unit tests cover the store revoke (only the named verbs, whole-grant removal including a blank
  leftover, wrong mode, missing file, idempotence), the store reporting whether anything changed,
  targeted cancellation of confirmation tickets by grant, the session-copy removal through the
  guard, the same cleanup when the audit write fails after the policy write (reported as the
  change plus an audit issue, not a failed revoke), dropping the pending
  card for both an action offer and a content write, and the
  camelCase settings payload with blank app and verb filtering. The local format,
  lint, workspace test, layer, i18n and use-case gates pass. This is a settings surface only; no
  live desktop claim is made.
  - Closes [#522](https://github.com/Jianyu010/tweakie/issues/522).
