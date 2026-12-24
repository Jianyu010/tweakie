- 2026-12-24 — **The chatbox can attach or skip a screenshot for one question (#644)**. The
  screenshot policy stayed in Settings, so a user who wanted a screenshot on one question and
  not the next had to open Settings between asks. The panel now has a "Screenshot" control
  beside the answer mode with three states: Auto (follow the saved policy), Include and
  Exclude. The choice is one-shot: it applies to the next question only and resets to Auto after
  sending, when a new conversation starts, when a past conversation is resumed, and when the
  panel opens; it is never written to rules. Auto names what the saved policy currently does
  (including the thin-text floor in estimated tokens). A text-only model disables the group and
  says why.

  Include forces the submit-time screenshot, keeps the screen even without a pre-read, and
  records the image reason as `UserAsked` with `Always` consent for that turn; Exclude sets the
  ask to send no image, so no submit-time screenshot is taken either. Both are still bounded by
  the model's image capability and the app's capture permission. The probe functions
  `ask_sends_image` and `dialogue_image_reason` take an `Option<bool>` override that replaces the
  consent policy for the turn, and the `submit` command takes `screenshot: Option<bool>`. The
  panel state now carries display-only `imageConsent` and `textFloorTokens` fields for the hint
  and a `conversationEpoch` bumped whenever the conversation is replaced, so the page resets the
  one-shot choice on a deleted-open row or a policy reset without waiting for a panel-open event.
  The reader mirror (`apply_bundle`) also receives the override so its keep/clear decision and
  recorded reason and consent match the final request.

  Settings copy now says these policies are the default for new questions and that the chatbox
  can override one question, including choosing Include under "Never by default". The behavior
  is covered by probe override-matrix tests, a `submit` helper test and a panel snapshot test;
  no usecase recording changes because the control is local UI state over the existing ask
  payload.
  - Closes [#644](https://github.com/Jianyu010/tweakie/issues/644).
