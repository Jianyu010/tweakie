# ADR-0013: Capture the screenshot at submit and refresh the look when focus returns to the panel

- Status: Proposed
- Date: 2026-12-17
- Refs: #605, ADR-0003, ADR-0010

## Context

Opening the ask panel runs the full sensor capture plus a screenshot before the panel appears
(invariant 6, ADR-0003). The screenshot is the expensive step: a Windows Graphics Capture frame,
own-window exclusion, unallowed-window masking, scaling and JPEG encoding take on the order of
hundreds of milliseconds, and the look waits on it before the panel shows. Most asks never send
that image: `ask_sends_image` sends one only when the user's consent allows it and the text body
is short, the readers failed, or the app is visual. Every open pays for a screenshot that is
usually discarded.

The ask's other half is stale by design: today the packet is captured once when the panel opens,
and a user who keeps the panel open while working elsewhere, then returns to ask, is asking about
what they looked at *now*, not what was in front when they opened the panel. Invariant 6 fixed
the capture time to "before any Tweakie UI appears" because early capture could not exclude the
panel.

Alternatives considered:

- **Keep the open-time screenshot and only gate the image send.** Pays for every open and still
  hands the model a screenshot of what was in front when the panel opened.
- **Re-capture on every focus change while the panel is open.** The user leaves and returns to
  the panel constantly; each capture would sample while the panel may itself be in front and the
  cost is paid for states nobody asks about.
- **Detect a "meaningful" change before refreshing** (compare window identity, title, content).
  The user rejected this: the identity checks and heuristics are complex and bug-prone for a gain
  their timing guard already covers.
- **Replace the panel with a new capture on every keystroke or timer.** Unbounded capture without
  a user signal; the focus return is the natural moment the user re-engages with the question.

## Decision

### 1. The screenshot is taken at submit, only when the ask sends an image

- **Before the panel appears**, the hotkey capture still samples the sensors (focused app, window
  title, document path, URL, selected text, idle time, cursor) and records the display under the
  cursor, but takes no pixels. The packet's `screenshot_jpeg` stays empty. The same applies to
  the refresh in §2.
- **At submit**, after the reader rung is joined and the body tokens are known, the ask decides
  `ask_sends_image` exactly as today. Only when it is true does the ask capture the screen
  (`OsDriver::screenshot`), with the recorded display and `include_cursor` when the cursor was
  recorded on an allowed, identified app, then store it as ephemeral media (`image_part`) and hunt
  it as today. An ask that sends no image takes no screenshot at all.
- **Follow-up turns capture too.** The session stores no screenshot bytes, so each follow-up
  submit repeats the submit-time capture when it sends an image.
- **The panel may be in front at capture time.** Tweakie's visible top-level windows are excluded
  see-through (`WDA_EXCLUDEFROMCAPTURE` on Windows; macOS `SCContentFilter` already excludes own
  windows), so the capture shows what is behind the panel, not the panel or the cat. If any own
  visible window cannot be excluded, the capture fails with a capture `Issue` and no screenshot is
  sent: fail-closed beats capturing the panel. Windows before 10 2004 therefore send no
  screenshot.
- **The deferred capture goes through the existing capture path.** `protocols` capture takes a
  mode flag that skips the screenshot step while still reading the cursor, the display under it
  and the screen permission state. The in-process `LocalSense` passes it; the Probe's
  `FreezeRequest` carries it (`screenshot`, default true for older senders) and `FreezeResponse`
  returns the display id so the payload and a later capture agree on the display.
- **What is not stored.** The screenshot is still memory-only ephemeral media with the existing
  TTL and the existing privacy gate (`paused` / app excluded refuses to store); nothing is written
  to disk or history.

### 2. Focus returning to the open panel refreshes the look

- **Trigger.** Only a focus return to Tweakie while the ask panel is open and the conversation is
  idle (no run in flight, not read-only) starts a refresh. Focus leaving Tweakie does not
  capture. A refresh samples the sensors fresh (the panel is in front, own windows excluded), the
  same deferred capture as §1 with no screenshot, starts a reader job for the new context, and
  **stages** the result.
- **Install.** When the staged look is complete (capture and reader job done or past its grace),
  the panel is still open on the same look, the conversation is still idle, and the capture policy
  revision is unchanged, the staged look replaces the session's packet and payload, restarts the
  reader for the dialogue body, and updates the desktop binding. The conversation, answer,
  baseline, budget and retained read-authorization stay untouched. The panel is emitted so the
  new look is shown.
- **Discard.** Anything that ends or moves the current look (hide panel, new conversation,
  resume, a rules change that cancels readers, submit taking the reader job) discards any staged
  look and cancels its reader job. A stale staging generation is never installed.
- **Timing guard only.** A minimum interval between look captures (`proactive.look-refresh-ms`,
  default 500 ms, editable in Settings under the question-sends card) skips a refresh that comes
  too soon after the previous capture. There is no window-identity or content comparison and no
  "meaningful change" detection: rapid focus toggling is bounded by the interval, and a refresh
  that captures a nearly identical screen is harmless.
- **No screenshot in a refresh.** The image stays a submit-time capture (§1). A refresh changes
  only the sensor/reader/recorder payload the next submit hunts.

### Status and enforcement

This ADR is Proposed. It amends ADR-0003's capture-time rule (attention before any Tweakie UI
appears) and invariant 6 as noted in `docs/protocols/invariants-and-privacy.md`; the amendment is
recorded as proposed and takes effect only when a maintainer accepts this ADR. The implementation
ships with the ADR.

- `src/protocols/src/sensors.rs`: deferred capture mode (skip the screenshot step, keep cursor,
  display and permission issues).
- `src/probe/src/sensing.rs`, `src/contracts/src/probe.rs`, `src/probe-cli/src/main.rs`: the
  deferred option on `LocalSense`/`ProbeSense`, `FreezeRequest.screenshot` and
  `FreezeResponse.screenshot_display`.
- `src/driver-windows/src/screenshot.rs`: own-window exclusion fails closed (an exclusion failure
  is an error, not best effort); macOS relies on `SCContentFilter`.
- `src/ui` submit and look-refresh module: submit-time capture in the hunt, staged focus-return
  refresh, discard rules; `Session::replace_look` for the in-place look swap.
- `src/rules/src/tables.rs`, Settings UI: `proactive.look-refresh-ms` (0..=10 000, default 500).

## Consequences

- Opening the panel no longer waits on a screenshot and pays nothing for an ask that sends no
  image; an ask that sends one pays the capture at submit, where the user is already waiting on a
  model answer.
- Sensors come from the hotkey (or the last focus return), the image from submit; the packet's
  `captured_at` stays the sensor time, so provenance still says when the picture was taken.
- The panel or cat in front never hides what the model sees; on Windows without
  `WDA_EXCLUDEFROMCAPTURE` the image degrades to an `Issue` instead of leaking the panel.
- The refresh costs one sensor read and one reader job per focus return, bounded by the interval;
  it does not touch conversation state and cannot be mistaken for an answer.
- A staged look that is superseded or abandoned costs one discarded capture and cancels its
  reader; no cost reaches the model until submit.
