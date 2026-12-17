- 2026-12-17 — **Screenshot at submit, and a look refresh when focus returns to the open panel
  (#605)**. The hotkey capture used to take and pack a screenshot before the panel appeared, even
  when the question never sent an image, and a panel left open while the user worked elsewhere
  kept a stale look. The capture now samples the sensors only; the screenshot is taken when the
  user presses Send and the ask will actually send an image, with Tweakie's own windows excluded
  from it, and focus coming back to the open panel recaptures the look behind the panel.

  `protocols::sensors` gains `capture_context_deferred_with_binding_traced`, which keeps the
  sensors, cursor and the display under the cursor (recorded as `screenshot_display`) and the
  missing-screen-permission note but takes no pixels. The open capture in `open_ask` and the
  Probe's `FreezeRequest` carry a `screenshot` flag (serde default true in `contracts`, so an
  older peer still gets a screenshot); `LocalSense` decides between the two capture functions
  with `.without_screenshot()`, and `ProbeSense` passes the flag and reads `screenshot_display`
  back. `probe-cli` honors the flag through the same builder. At submit, only when
  `hunt_images` is true and the look carries no image, `submit_screenshot` checks the capture
  pause and the policy revision again, then captures the recorded display (with the cursor only
  when the look recorded it) and packs it as the look's image part. The submitted packet is a
  copy of the look packet with the screenshot fields filled, and the image is stored through
  `Session::set_look_image` so a later follow-up that sends the screen restores the same image
  part. `ask_sends_image` still decides whether any pixel leaves the device, so “Never send”
  now captures nothing at all.

  The Windows driver enforces own-window exclusion for every screenshot: `exclude_own_windows`
  marks each visible top-level window of this process with `WDA_EXCLUDEFROMCAPTURE` before the
  capture and returns an `Os` error (no image) if any window cannot be excluded. The macOS
  capture already filters Tweakie's own windows through the ScreenCaptureKit content filter.

  `OsDriver::app_behind_own` names the frontmost application window that is not Tweakie's own:
  the Windows driver enumerates top-level windows in Z-order and skips invisible, minimized, tool,
  system, cloaked, owned-popup, own-process and sub-160×120-logical-pixel windows; the macOS driver
  scans the CoreGraphics window list for the first visible layer-0 window of another process and
  resolves its app. `protocols::sensors`
  reads focus through a `FocusSource` so `capture_context_behind_own_traced` applies the same
  allowlist, permission, focus-stability and policy-revision checks to the app behind the panel;
  `LocalSense::behind_own()` selects it without a screenshot.

  The companion loop's focus watch calls `look_refresh::focus_returned` when focus moves to
  Tweakie's own window. When the open panel is focused, the session is idle and the minimum
  interval from the new `proactive.look-refresh-ms` setting (default 500 ms, range 0–10 000,
  0 disables) has passed, a capture runs on a blocking worker and, still under the rule and policy
  locks, replaces the look through `Session::replace_look`: the conversation, its turns and the
  previous turn's tails stay; the look's image, reader notes and retained read go. A generation
  counter discards a capture after the panel closed, a new conversation, resume or cancel started,
  the ask rules or the interval setting changed or reloaded, or a submit began; the interval
  counts from the moment the panel takes focus. A capture pause or a behind-own read with no
  usable app window keeps the current look. The reader job is restarted for the new look under
  the reader-job and session locks, so a submit sees either the old look or the new job, and the
  desktop binding follows the refreshed capture. The “What a question sends” card carries the new setting and a note that
  “Never send” now means no screenshot is taken.

  ADR-0013 (proposed) records the decision and amends ADR-0003 when accepted; the privacy
  invariants note and the Windows driver note describe the proposed change. Unit tests cover the
  deferred capture's display and permission notes, the behind-own capture reading the app under
  the panel, `FreezeRequest`/`FreezeResponse` compatibility, `replace_look` keeping the
  conversation and tails while dropping the old look, the interval and generation guards, and
  the setting's range and patch. Local gates: `cargo fmt --all --check`, `cargo clippy
  --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, the
  script tests, layers, use cases and UI i18n check; the macOS build check runs in CI. Closes
  #605.
