# ADR-0010: A text-first attention payload; an event ring and a text ring replace dense frames

- Status: Proposed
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
3. **Frames become fallback, not the track.** An ask carries at most one image: a current-screen
   screenshot (or cursor crop) when the body is below `text-floor` (default 200 chars), the
   reader produced nothing, the app is on the `AppClass::Visual` list, or the user asked about a
   visual referent. `ImagePart` carries a `MediaRef`, never inline bytes.
4. **The clip carries events and spans.** `AttentionClip` gains `spans`; `AttentionTail.frames`
   stays empty during the gray release and is removed, with a `PROTOCOL_VERSION` bump, once the
   frame track is deleted (plan S5-6).
5. **The four ADR-0003 motives still hold.** Events identify the last click and one of several
   windows more precisely than a frame; movement between displays, windows or pages is a
   timeline; "scrolled to a figure" is covered by the fallback screenshot and, if the S4 gate
   fails, by an intermediate state of at most four stable keyframes before any deletion.

Privacy is unchanged from ADR-0003: memory only, no frame or body text in history, default-deny
app access, and the same pauses and tails. Body text is more sensitive than pixels, so it is
never written to history or to a usage record; ADR-0009 records only `body_chars`.

## Consequences

- After the default flip (plan S5-4), frame encoding and the dense-tier budget disappear; idle
  busy wakeups go from about 67/s to 0, and an ask's images drop from four to 0–1.
- Quality now depends on reader coverage. The S4 gate must show C (text plus fallback image) at
  ≥95% of B (screenshot-only) and at ≤50% of B's tokens before the frame track is gated. Apps
  that fail go on `AppClass::Visual` and keep the image.
- The frame track is not deleted on this ADR alone. If the gate's visual-referent scenario fails,
  the keyframe branch (at most four stable keyframes) lands first; deletion waits for two
  consecutive releases that meet the metrics (plan S5-5/S5-6).
- ADR-0003 remains in force for everything not superseded here: the rolling buffer, tails,
  privacy and default-deny clauses. This ADR is the third amendment to ADR-0003 and appears as
  `amended by 0010` there.

## References

- Spec: `docs/specs/2026-11-18-context-supply.md` (§2.2, §2.5, §5.1, §9, Appendix B)
- Plan: `docs/plans/2026-11-19-context-supply-steps.md`
- Issue: #297
