- 2026-11-26 — **The text ring gets its producer (#384)**: `AttentionClip.spans` has been carried
  and cleared correctly since S3/S5, but nothing ever called `Recorder::record_span` in
  production, so the ring stayed empty, the digest had no page text, and `remember_text` had no
  observable effect. `probe::text_sampler` now samples stable pages into the Recorder's ring in
  the UI process; the Probe daemon starts the same sampler when its launch allows page text.
  - **When it reads.** Three quiet signals must agree: the foreground window has not changed, the
    event ring (focus/click/scroll) has no newer event, and `driver.idle_time()` is at least
    `text-span-settle-secs` (default 5 s). A `SampleGate` records the newest event it has already
    handled, so one stillness is read once; a new focus, click or scroll starts the next one. A
    ring emptied without new attention (a conversation switch, `remember_text` either way) bumps
    the Recorder's clear counter and makes the page in front readable again. Tweakie's own window
    does not consume the stillness: the Recorder records no focus event for it, so the page the
    user returns to after closing the panel must still be read, and a Recorder that woke on the
    same return event and was not accepting yet refuses the body (`SpanOutcome::Refused`) without
    consuming the stillness, so the next tick reads the page again instead of losing it. The
    settle clock is the event ring's newest moment by time, not the last event pushed: a click
    reported late (its element lookup finishes after the fact) carries an earlier time. The loop
    waits on the Recorder's focus source, so a switch wakes it at once; the one-second fallback
    only re-reads local switches and the settle clock, never page content.
  - **What it reads.** The same seam a capture uses: `read_reader_context` (allowlist, pause,
    identity, revision) then `ReaderRegistry::capture(..., allow_high_cost = false,
    chars = Some(text-span-chars))`. The body is truncated to the live character cap and stored as
    `TextSpan { at, target, text, total_chars, anchor, hash }`; the target takes the app id plus
    the reader locator's web host or document path, and the hash is FNV-1a over the stored text.
    A locator of kind `url` with no parseable host (`file:`, `about:`, malformed) leaves both
    labels empty rather than making the whole locator a host. The deny decision follows the
    driver's live allowlist, which Settings already keeps in step with the never-captured list.
  - **What it refuses.** A pause (or an unreadable pause state) fails closed, an excluded or
    unidentified app is skipped, Tweakie's own pid is skipped, and a capture-policy revision
    change during the read drops the body. `remember_text` off reads nothing. The settle value and
    character cap are read from the Recorder atomics before each use, so a Settings save applies
    without a restart; the UI pushes `text-span-settle-secs` at startup and on every rules save.
  - **Tests.** Unit tests cover one read per stillness, no re-read without new attention, dedupe
    of an unchanged page, a changed body as a new span, pause / denied / own window / stale
    revision / `remember_text = false` refusing, live settle and character caps, a cleared ring
    allowing a re-read, own-window non-consumption, a refused record being read again, out-of-order
    event times in the settle clock, unhosted URL targets, and file targets.
    `usecases/recent-activity` gains `page-text`: read a grocery list, switch away, and ask what
    it said. The daemon has no `settings.json` of its own, so page text there is opt-in at launch
    with `--remember-text` (or `TWEAKIE_PROBE_REMEMBER_TEXT`), off by default like its capture
    allowlist. The #331 text / text-only arms still need the paired real-desktop recheck once
    the ring is non-empty.
