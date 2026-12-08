- 2026-12-08 — **A look delivers once: one bubble, or one bounded draft in the tray (#504)**.
  The judge's verdict gains a third channel: `draft`, a text the user may want to reuse later
  when it is not worth interrupting them now. It is capped at 600 characters and normalized on
  the same pass as the line — carriage returns dropped, at most two consecutive newlines, tabs
  folded to spaces, control and bidi characters stripped (zero-width joiners kept inside visible
  text, but a draft made only of them is empty), trimmed and
  cut to the cap with an explicit `…`. A speaking verdict clears its draft and a silent one
  clears its line, so one look asks for one channel: an explicit interruption wins, and the tray
  never receives a copy of text the user is about to see.

  Delivery stays one per look. A bubble is shown only when the capture did not change, the
  proactive switch and consent allow delivery, the attention epoch is still the packet's, the
  foreground window is allowed, and neither an ask is being answered nor the user is under the
  idle threshold. A line the judge wanted to speak but
  could not surface — the epoch moved, the surface would not take it, or the gate refused the
  bubble caps — is kept as a tray draft anchored to the epoch it was written for. A routed draft
  is kept only while its epoch is current, so an answer never lands on a workspace the user has
  left. A look that stays silent leaves nothing behind.

  At most one draft waits. A newer look replaces the older draft, the draft expires after 60
  seconds, and it is never shown automatically: the tray's "Open draft" item is enabled only
  while a live draft exists, its label carries no text, and clicking it opens the panel with the
  draft pre-filled through the same fresh-ask path as the hotkey, avatar and bubble Expand — a
  new capture and session payload, not text in a stale conversation. A draft whose workspace
  app is no longer allowed is not opened. Turning the proactive switch off, revoking capture
  (including an allowlist change), or the draft expiring drops it; a revocation also drops an
  on-screen proactive bubble without handing its text on, so nothing captured under the revoked
  policy can later be migrated into the tray. A proactive bubble already on
  screen is dismissed and moved to the tray when the attention epoch changes, so a remark about
  the previous workspace is not left on the new one; a bubble already past its TTL is not
  migrated, and the tick still records its expiry as an ignore. A bubble is checked once more
  after the surface takes it: if the epoch or the capture policy moved between the decision and
  the placement, it is removed immediately and its text waits in the tray.
  The tray item is refreshed on offer, on consumption and on the one-second expiry sweep.

  Cost and accounting are unchanged in shape: the judge call, reservation, release and charge
  live on the same path. The call deadline is the configured one-shot limit clamped to the
  packet's remaining lifetime, recomputed immediately before the call (building the packet is
  live Word work), so a slow answer cannot outlive the data it read; a call with no remaining
  time is skipped, and its reservation released, instead of being made. The output-token estimate counts the draft's
  characters as well as the line's. Diagnostics gain `judge_drafted` and `draft_tray` counts and
  a delivery outcome per look (bubble, tray, gated, unplaced, expired), recorded once — a tray
  copy of a spoken line is never counted as a second delivery. Acceptance is pinned by unit tests
  for the channel choice, draft bounds and cleanup, replacement and expiry, one-time consumption,
  settlement outcomes for tray and bubble, the gate that lets the tray through without the
  bubble caps, the epoch migration of an on-screen bubble, an expired bubble that is not
  migrated, a revoked bubble that is dropped rather than migrated, an invisible joiner-only
  draft, and the deadline clamp, plus the local format, lint, workspace test, layer, i18n and
  use-case gates.
  - Closes [#504](https://github.com/Jianyu010/tweakie/issues/504), part of #205. Refs #496,
    #499, #503.
