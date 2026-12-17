# ADR-0003: A rolling, in-memory attention buffer

- Status: Accepted (2026-10-22, #79); amended 2026-10-29 (#164: an excluded app is masked, not
  a pause), 2026-10-30 (#177: default-deny app access) and 2026-11-23 (#309) by
  [ADR-0010](0010-text-first-attention.md) (text-first payload); amended by
  [ADR-0013](0013-capture-at-submit-and-refresh-on-focus-return.md) (proposed: the screenshot is
  taken at submit and the look refreshes on focus return)
- Date: 2026-10-22 (revised 2026-10-22, #79: tiers, cursor crops, the tail after submit; revised
  2026-10-29, #164: capture-level exclusion; revised 2026-10-30, #177: explicit allowances;
  amended 2026-11-23, #309, by ADR-0010: a text-first payload replaces the dense/sparse frame
  tiers)
- Supersedes: AGENTS.md §4 invariant 6 ("Capture on demand, before any Tweakie UI
  appears")
- Spec: `docs/specs/2026-10-22-layered-architecture.md` (issue #50)

> **Amendment (proposed, ADR-0013, #605).** Takes effect only when ADR-0013 is accepted. The
> clip's "before" part still starts at the hotkey: the sensors are sampled then, before any
> Tweakie UI appears, but the screenshot is not. The screen image is captured at submit, only
> when the ask will send an image, with Tweakie's own windows excluded, and the look (sensors,
> reader, recorder) refreshes when focus returns to the open panel, at most once per
> `proactive.look-refresh-ms`. The privacy rules above are unchanged.

> **Amendment 2026-11-23 (ADR-0010, accepted 2026-11-23, #309).** The rolling, in-memory buffer,
> its tails and its privacy rules stay in force, but the evidence changes: an event track plus an
> in-memory text-span ring replace the dense and sparse frame tiers, a frame is carried only as
> fallback, and the consent copy below also names document body text, not only pixels. The event
> track extends to at least 1800 s, so a proactive look covers its whole interval (ADR-0010
> Decision 1). Read the tier rules below together with ADR-0010.

## Context

Today Tweakie captures one screenshot plus metadata of the frontmost app when the hotkey is
pressed. That single moment often misses what the user means:

- The last click may have been incidental, so the frontmost window is not the one they were
  reading.
- With several windows of the same app open (five Safari windows), the frontmost one is a guess.
- The user may have been moving between displays, windows or pages, and one frame shows only
  where they stopped.
- What the user did just before asking (scrolled to a figure, paused a video, selected and then
  deselected text) is lost.

A short history fixes this, like a phone camera's live photo: the moments *around* the hotkey,
not just the moment of it. That history can only exist if something records before the user asks,
which invariant 6 forbids.

A second signal comes after the question: the window the user goes back to once they have asked
is often the most precise statement of what "this" was.

Alternatives considered:

- **Record only after the hotkey** (a few seconds of video once asked). This keeps invariant 6, but
  it records Tweakie's own panel appearing and the user typing, not what they were doing.
- **Continuous video** (an encoded stream, frames extracted when asked). Inter-frame compression
  stores a dense window compactly, but most model backends take images, not video, and decoding at
  the hotkey adds latency. Frames chosen by change and by event cover a longer window for less, and
  are what the model consumes anyway. Encoding stays an option if a dense window of minutes is ever
  needed.
- **Persistent timeline** (screenpipe-style, on disk). Far more than we need, and a much larger
  privacy surface. The ambient timeline in `docs/idea.md` stays a separate, later decision and
  stores no pixels.
- **Event track only, no frames.** Cheap and private, but it cannot resolve the referent in
  canvas apps, video or anything with poor accessibility.
- **Always wait for the user to leave Tweakie before sending.** Most users stay to watch the
  answer, so they leave only after it arrives: the ask would wait for a signal that comes after
  it, and every watched ask would pay the wait.

## Decision

The Recorder (L2) keeps a rolling attention buffer, in memory only, while the user has it turned
on. The event track is the backbone; frames are the evidence for what accessibility cannot see.

**The buffer**

| Tier | Covers | Kept |
|---|---|---|
| Dense | the last ~10 s | changed frames: at most ~2 fps on the display under the cursor, one every 2 s on the others |
| Sparse | the last ~3 min | only the frames tied to an event: a focus change, a scroll that settled, a click |
| Events | at least the last 1800 s | focus changes, clicks with the AX element under them, scrolls, selection and URL changes, dwell per window |

- **Frames**: a downscaled JPEG of the display plus, on the display under the cursor, a
  full-resolution crop around the cursor, so small text stays legible without storing
  full-resolution frames. Frames of other displays carry no crop. A frame is kept only when the
  display changed. Other displays get a frame only when they change, at most one every 2 s; their
  frames sit in the same dense and sparse tiers and count against the same cap and budget. Dense frames age into the
  sparse tier only if an event is tied to them; the rest are dropped. The sparse tier is capped
  at about 60 frames: past the cap or the budget, other displays' frames are thinned first, then
  the oldest are thinned evenly, so a busy 3 min (a click or scroll every second or two) keeps its
  whole span at a lower density. Budget: about 15 MB.
- **Events**: key presses are counted, never recorded.

**The clip of one ask**

- **Before**: on the hotkey, `Recorder::snapshot` copies the buffer into an `AttentionClip`
  *before* any Tweakie UI appears. Its `window` is an upper bound on every tier: the Runtime
  passes the event track's extent (≥1800 s) to get the whole
  buffer, and each tier still keeps only its own extent within it (dense ~10 s, sparse ~3 min).
  The snapshot is a copy of memory, so it adds no latency.
- **Return tail**: after the user submits a question, the Runtime waits a grace of **0.75 s**. If
  focus leaves Tweakie inside the grace, the Recorder records a **1.5 s** tail from the moment it
  left, and the ask is sent with it. The user is back at work and does not see the wait (at most
  about 2.25 s after submit).
- **Post tail**: if the user is still in Tweakie when the grace ends, the ask is sent without a
  tail. The first time focus leaves Tweakie after that, the Recorder records a 1.5 s tail, which
  is attached to the next follow-up turn of that conversation and dropped with it otherwise.
- **Where each tail goes**: a return tail reaches the agent as the bundle's `return_tail`,
  fenced as untrusted data (its titles and URLs come from pages) and counted against the bundle's
  budget; a post tail is the clip's `tail` on the follow-up turn.
- **The grace is hidden**: the hunt and the agent session start at submit, alongside the grace.
  The question is sent once both the bundle is ready and the tail is settled, so the grace adds
  latency only when the hunt finishes in under 0.75 s; the Quick lane takes about 1–2 s. An ask a
  user is watching never waits on the Recorder beyond the grace.
- **Only one tail per submit**: the first leave counts; each submit starts again. A tail ends
  early if focus comes back to Tweakie (the Runtime cancels it): it keeps what was recorded
  before the return, its last frame is the last one before it, and a return tail is sent at once.
- **Who decides**: the Recorder records and selects nothing. The Runtime owns the grace and the
  tail timing, and sets the tail on the clip. Hunter's Attention picks the frames of the before
  part that reach the model (3–6) and renders the events as text; it also sees a post tail, which
  is on the clip before the next turn's hunt starts. A return tail arrives while the hunt runs, so
  it is not re-hunted: the turn carries it beside the bundle and the Agent Bridge renders it as
  its own labelled block. Either way the return window is labelled as where the user went *after*
  asking, not necessarily what they asked about.

**Privacy**

- **Memory only**: nothing in the buffer or a tail is written to disk, the Store or history. A
  clip lives only for its conversation. Invariant 4 (no screenshots in history) and invariant 5
  (capture stays on the device, never includes Tweakie's windows) are unchanged and apply to
  every frame, tails included.
- **Pauses**: the buffer clears and stops while Secure Input is on (password fields), and while
  the screen is locked or the Mac sleeps. A tail obeys the same rules, so a password prompt that
  opens right after a question is not recorded. Private browser windows are kept as a bare focus
  change only: the app, no title, and no frames, URL, selection, click element or focused element.
  A Secure Input target leaves no trace at all. Tails follow the same rules: a return to a private
  window gives a focus target with the app only, and a return to a password prompt gives an empty
  tail with no `returned_to`, carrying an issue that says why.
- **App access** (#177) is default deny. Only explicitly allowed stable app ids may contribute
  pixels or text; an empty list allows nothing, and a missing or unreadable id is denied. macOS
  builds its capture from allowed windows only, while Windows masks every unallowed window. Focus
  events for unallowed apps are generic, their clicks and scrolls are dropped, and a tail into one
  keeps safe frames with an unnamed `returned_to`. A policy revision discards in-flight captures,
  and a change clears the buffer, tails and the open Session's captured context and replayed turns.
  The final provider send is serialized with revocation. A stored conversation resumes only under
  the same allowlist it was saved with; legacy conversations without that binding remain readable
  but cannot be replayed. Tweakie's own windows remain excluded unconditionally.
- **Consent and control**: off until the user turns it on (offered at onboarding), with a
  menu-bar indicator while it records and a one-click pause. The copy says it includes the moment
  right after the user asks. With it off, Tweakie falls back to today's on-demand capture at the
  hotkey.

**Scope**: the Rust workspace (`tweakie-recorder`, the macOS driver, the Runtime). The Swift app
keeps its single screenshot until the Rust app replaces it.

Invariant 6 now reads: "**Attention up to the hotkey is captured before any Tweakie
UI appears**: from the in-memory rolling buffer when the user has it on (ADR-0003), else on
demand. A short tail after the question is submitted may be added, never including Tweakie's
windows. The buffer and its tails are never written to disk."

## Consequences

- Attention can resolve "this" from what the user did, not only from where focus ended up, and
  can check its guess against where the user went back to.
- A watched ask pays the 0.75 s grace only when its hunt is faster than that; that needs a
  measurement once the Runtime runs it. If it shows, the grace is the first thing to shorten.
- The return window is kept in memory as a post tail even when it comes too late for the ask it
  follows. Comparing it there with the referent Attention chose gives an on-device measure of
  attention accuracy; only the aggregate count may be kept, never the tail's frames or titles.
- The Recorder costs CPU, GPU and memory all the time it is on; its budget (frame rate,
  resolution, tier lengths) must hold on a laptop on battery, and is measured before it ships.
- The driver needs ScreenCaptureKit streams per display, workspace and AX focus notifications and
  a listen-only mouse tap. Each one missing degrades into an `Issue` (invariant 8).
- macOS shows its recurring screen-recording reminders more often for an app that records
  continuously; the Settings copy and the indicator must explain why.
- The app allowlist, the Secure Input pause, the tails' exclusion of Tweakie's windows and "never on
  disk" need tests in `tweakie-recorder`, and the "what Tweakie saw" view should show the clip
  used for each ask.
- Windows needs equivalents for the event track and Secure Input detection before the Recorder is
  enabled there.
