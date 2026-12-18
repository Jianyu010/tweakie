- 2026-12-18 — **Settings gains a Chat page and the panel drops its open-time screenshot UI
  (#611)**. The ask settings sat on the Model page even though they are about the conversation,
  not the model connection, and after the submit-time screenshot change (#605) the panel still
  showed screenshot facts from the open-time capture that no longer exists.

  Settings has a new **Chat** page after Model, titled "How a new conversation starts and what a
  question sends." The whole "What a question sends" card moves there from Model (screen text
  per question, screenshot policy, thin-text floor and `proactive.look-refresh-ms`, whose label
  now says "Shortest gap between look re-reads when you return to the panel (ms)"), and the
  "New conversation default" card moves there as well. Model keeps only the connection choice,
  Endpoint and API key. The Proactive page note now points at Activity and Chat, and ADR-0013's
  settings reference follows the card. Existing settings keys and the save path are unchanged.

  The panel's Ask details and status capsule no longer show the stale screenshot state: the
  Screenshot row (with its Not available / Attached / Captured states) is gone from Sensors, the
  image item and its `off` tone are gone from the status capsule, and the dead branches gated on
  `context.screenshot` are removed — the opening-line screenshot messages, the screenshot hints,
  the "Describe what you see" / "What can you see?" suggestions and the screen composer
  placeholder. No Rust changes; `context.screenshot` stays in the payload until a proper state
  model for the submit-time screenshot is designed.

  - Refs [#611](https://github.com/Jianyu010/tweakie/issues/611).
