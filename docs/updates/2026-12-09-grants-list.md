- 2026-12-09 — **Standing action grants are visible and revocable in Settings (#522)**.
  The Access page now lists every grant in the action policy: the app identifier as stored, the
  covered verbs, the mode and the budget, all read-only; a hand-written grant without its own
  budget shows the policy-wide allowance the gate applies. The list comes from the same policy
  object the action gate reads on each check, so it follows hand edits to the file and a grant
  written by an "always" authorization appears without a restart. An unreadable or fail-closed
  policy shows its note above the list instead of presenting an empty grant set as the whole
  story.

  Each row has Revoke. The revoke runs under the same policy-change lock as the allowlist edits
  and the final provider send, then writes the policy through the guard, so the file and the
  live gate agree before the call returns. The grant is audited, the conversation's copy of the
  same app, verbs and mode is dropped, and outstanding confirmations for those verbs are
  cancelled; the next action that needs the permission asks for authorization again. Revoking a
  verb the grant does not cover, or repeating a revoke, is a no-op, and a missing policy file is
  not created. Executed actions are not rolled back, and the e-stop state is untouched. The
  command returns the fresh list, so the page renders what the store holds rather than assuming
  the removal. Listing and revoking dispatch no actions and do not take focus.

  Unit tests cover the store revoke (only the named verbs, grant removal when empty, wrong mode,
  missing file, idempotence), targeted cancellation of confirmation tickets by grant, the
  session-copy removal through the guard, and the camelCase settings payload. The local format,
  lint, workspace test, layer, i18n and use-case gates pass. This is a settings surface only; no
  live desktop claim is made.
  - Closes [#522](https://github.com/Jianyu010/tweakie/issues/522).
