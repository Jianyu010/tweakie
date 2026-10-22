# ADR-0003: A rolling, in-memory attention buffer

- Status: Proposed
- Date: 2026-10-22
- Supersedes (on acceptance): AGENTS.md §4 invariant 6 ("Capture on demand, before any Tweakie UI
  appears")
- Spec: `docs/specs/2026-10-22-layered-architecture.md` (issue #50)

## Context

Today Tweakie captures one screenshot plus metadata of the frontmost app when the hotkey is
pressed. That single moment often misses what the user means:

- The last click may have been incidental, so the frontmost window is not the one they were
  reading.
- With several windows of the same app open (five Safari windows), the frontmost one is a guess.
- What the user did just before asking (scrolled to a figure, paused a video, selected and then
  deselected text) is lost.

A short history fixes this, like a phone camera's live photo: the few seconds *before* the hotkey,
not just the moment of it. That history can only exist if something records before the user asks,
which invariant 6 forbids.

Alternatives considered:

- **Record only after the hotkey** (a few seconds of video once asked). This keeps invariant 6, but
  it records Tweakie's own panel appearing and the user waiting, not what they were doing.
- **Persistent timeline** (screenpipe-style, on disk). Far more than we need, and a much larger
  privacy surface. The ambient timeline in `docs/idea.md` stays a separate, later decision and
  stores no pixels.
- **Event track only, no frames.** Cheap and private, but it cannot resolve the referent in
  canvas apps, video or anything with poor accessibility.

## Decision

The Recorder (L2) keeps a rolling attention buffer, in memory only, while the user has it turned
on:

- **Contents**: about 5–10 s of diff-gated frames at about 2 fps (keyframes kept, unchanged frames
  dropped), plus an event track: focus changes, clicks with the AX element under them, scrolls,
  selection and URL changes, and dwell time per window. Key presses are counted, never recorded.
- **Memory only**: nothing in the buffer is written to disk, the Store or history. On a hotkey,
  `Recorder::snapshot` copies the window into an `AttentionClip`, which lives only for that
  session. Invariant 4 (no screenshots in history) and invariant 5 (capture stays on the device,
  never includes Tweakie's windows) are unchanged and apply to every frame.
- **Pauses**: the buffer clears and stops while Secure Event Input is on (password fields), while
  the screen is locked or the Mac sleeps, and for apps on a user deny list.
- **Consent and control**: off until the user turns it on in Settings, with a menu-bar indicator
  while it records and a one-click pause. With it off, Tweakie falls back to today's on-demand
  capture at the hotkey.
- **Ordering**: the snapshot is still taken before any Tweakie UI appears.

On acceptance, invariant 6 becomes: "**Attention is captured before any Tweakie UI appears**:
from the in-memory rolling buffer when the user has it on (ADR-0003), else on demand. The buffer
is never written to disk."

## Consequences

- Attention can resolve "this" from what the user did, not only from where focus ended up.
- The Recorder costs CPU, GPU and memory all the time it is on; it needs a budget (frame rate,
  resolution, buffer length) that holds on a laptop on battery, and a measurement before it ships.
- macOS shows its recurring screen-recording reminders more often for an app that records
  continuously; the Settings copy and the indicator must explain why.
- The deny list, the Secure Input pause and "never on disk" need tests in `tweakie-recorder`, and
  the "what Tweakie saw" view should show the clip used for each ask.
- Windows needs equivalents for the event track and Secure Input detection before the Recorder is
  enabled there.
