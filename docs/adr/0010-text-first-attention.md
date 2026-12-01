# ADR-0010: A text-first attention payload; an event ring and a text ring replace dense frames

- Status: Accepted (2026-11-23, #309)
- Date: 2026-11-20
- Amends: ADR-0003 (a rolling, in-memory attention buffer)

## Context

ADR-0003 (accepted 2026-10-22, amended 2026-10-29 and 2026-10-30) makes the Recorder keep a
rolling, in-memory attention buffer whose event track is the backbone and whose frames are the
evidence accessibility cannot see. Two tiers of frames (dense: about 10 s at up to 2 fps on the
cursor display; sparse: about 3 min, tied to events) plus cursor crops carry what happened before
the hotkey.

Measured since then (spec `docs/specs/2026-11-18-context-supply.md`, accepted 2026-11-20):

- Frame encoding is the dominant standing cost: up to about 14,400 encodes/h on Windows with one
  display and crop eligibility (7,200/h on macOS; +1,800/h per extra display), beside a 250 ms
  focus poll and the 50/150 ms return-tail poll.
- Images dominate the ask: about 90–92% of the ~7.1k-token example ask is frames, while the text
  that answers most questions is already available from the readers.
- Readers now cover the foreground document, page, PDF, video and accessibility text on Windows
  (Stream 1, #205), so the body can be the primary evidence and pixels can fall back.

## Decision

Keep ADR-0003's buffer as a component, but change what it stores and what an ask carries:

1. **Events remain the backbone.** The event track keeps focus changes, clicks with the AX
   element, scrolls, selection/URL changes and dwell. Its window widens to at least 1800 s so a
   proactive look covers its whole interval (spec §5.1).
2. **A text-span ring replaces the dense and sparse frame tiers.** While recording, the Probe
   reads the foreground document's body on a stable switch and appends a bounded span (default
   400 chars, 6 spans) to an in-memory ring. The ring is memory only and clears on capture pause,
   allowlist change, policy revision, session switch/exit and process exit.

   **Only an allowed, non-private, non-Tweakie target contributes a span.** A private browser
   window and Tweakie's own windows contribute at most the bare focus event, exactly as in
   ADR-0003; the ring never receives their body, title, URL or selection. The CapturePolicy
   check happens before the read, not after it. (#417 later removed the `AppClass` list; see the
   correction at the end.)

   **A clear also invalidates reads already in flight.** The ring carries a generation counter;
   each of the five clears increments it. The policy check, the generation capture and the append
   are serialized with the ring state under one lock: a read records the generation and the policy
   revision it was authorized under when it starts, and appends only if both still match. A clear
   or policy revision landing mid-read therefore drops the span, and there is no window between
   the check and the generation capture in which an old-policy read could record the new
   generation. This mirrors ADR-0003's rule that a policy revision discards in-flight captures.
3. **Frames become fallback, not the track.** An ask carries at most one image: a current-screen
   screenshot (or cursor crop) when the body is below `text-floor` (default 200 chars), the
   reader produced nothing, the caller marks the app `visual_app`, or the user asked about a
   visual referent. `ImagePart` carries a `MediaRef`, never inline bytes.

   **The fallback obeys ADR-0003's masking too.** A private browser window, an app outside the
   allowlist and Tweakie's own windows contribute no screenshot and no cursor crop. Because the
   body read is denied for exactly those windows, a look on one of them carries no image at all:
   the payload records the policy issue instead of falling back to the screen. The exclusion is
   ADR-0003's capture-level rule (#164): the driver consults `CapturePolicy` before any pixels are
   read, so an excluded target is never grabbed into memory and never reaches an encoder; a check
   after encoding would already have captured it. A look never trades a denied body for a
   screenshot that would show the same window's pixels. The `MediaRef` points at an in-memory,
   TTL-bounded item (`MediaLocation::Memory`), so the fallback image never lands in history or on
   disk.
4. **The clip carries events and spans; the tail becomes target-only during the gray release.**
   `AttentionClip` gains `spans`. `AttentionTail.frames` stays empty and the tail keeps
   `returned_to`, its events and its issues; the plan records the quality trade-off. If the S4-2
   tail scenario needs visual evidence, a tail span or the keyframe branch lands before S5-6
   rather than restoring the dense frame tiers.

5. **The four ADR-0003 motives still hold, with one honest exception.** Events identify the last
   click and one of several windows more precisely than a frame; movement between displays,
   windows or pages is a timeline; selected-then-deselected text is a selection event; a paused
   video is covered by its position/timecode and, when the caller marks the app `visual_app`, by
   the fallback image. **"Just scrolled past a figure" is not covered by the current-screen
   fallback** (the figure is no longer on screen). That case is the S4-2 gate scenario; if it
   fails, the intermediate state of at most four stable keyframes lands before any deletion.

Storage and clearing are unchanged from ADR-0003: memory only, no frame or body text in history,
default-deny app access, and the same pauses and tails. Body text is more sensitive than pixels,
so it is never written to history or to a usage record; ADR-0009 records only `body_chars`.

**Consent is not unchanged, because the data type is not.** The onboarding and menu copy that
enables the recorder must name document body text as well as pixels, and the menu-bar indicator
and one-click pause must cover the ring. The implementation step that reads bodies ships that
copy in the same PR; `text_ring = false` removes the read entirely, clears the ring and
increments its generation, so spans captured before the switch and reads in flight cannot reach
a later payload.

## Consequences

- After the default flip (plan S5-4), frame encoding and the dense-tier budget disappear, and an
  ask's images drop from four to 0–1. The metric is **busy wakeups 0**: the 60 ms companion loop
  and the 20 ms recorder stepping are event-driven (S2). Planned wakes remain — the recorder tick
  (about 4/s before frame deletion, ≤1.5/s after) and the privacy probe at ≤1/s (spec §2.7②/§7);
  removing frame encoding does not remove the pause, focus or tail polling.
- Quality now depends on reader coverage. The S4 gate must show C (text plus fallback image) at
  ≥95% of B (screenshot-only) and at ≤50% of B's tokens before the frame track is gated. A
  caller can mark an app that fails `visual_app` and keep the image.
- The frame track is not deleted on this ADR alone. If the gate's visual-referent scenario fails,
  the keyframe branch (at most four stable keyframes) lands first; deletion waits for two
  consecutive releases that meet the metrics (plan S5-5/S5-6).
- ADR-0003 remains in force for everything not superseded here: the rolling buffer, tails,
  privacy and default-deny clauses. This ADR is the third amendment to ADR-0003, effective from
  its acceptance (2026-11-23); ADR-0003 records it as an amendment.

## Correction (2026-12-01, #425/#426)

The `AppClass::Visual` references in this ADR predate #417, which removed `AppClass` and
`AppRules` from `rules`. `visual_app` remains a caller input to the hunt and the frozen payload;
the ask path currently passes `false`, so the visual-app trigger never fires. The other one-image
triggers (short body, no reader output, visual referent) are unchanged. This is a wording
correction, not a change to the decision.

#412 also makes `NoFrames` the default frame policy. The one-image ask fallback described above
is unchanged; a rolling frame track is now opt-in (`Keyframes`) or legacy (`Legacy`), not the
default.

## References

- Spec: `docs/specs/2026-11-18-context-supply.md` (§2.2, §2.5, §5.1, §9, Appendix B)
- Plan: `docs/plans/2026-11-19-context-supply-steps.md`
- Issue: #297
