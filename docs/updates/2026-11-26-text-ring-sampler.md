- 2026-11-26 — **The text ring gets its producer (#384)**: `AttentionClip.spans` has been carried
  and cleared correctly since S3/S5, but nothing ever called `Recorder::record_span` in
  production, so the ring stayed empty, the digest had no page text, and `remember_text` had no
  observable effect. `probe::text_sampler` now samples stable pages into the Recorder's ring in
  both hosts — the UI process's Recorder and the Probe daemon's.
  - **When it reads.** Three quiet signals must agree: the foreground window has not changed, the
    event ring (focus/click/scroll) has no newer event, and `driver.idle_time()` is at least
    `text-span-settle-secs` (default 5 s). A `SampleGate` records the newest event it has already
    handled, so one stillness is read once; a new focus, click or scroll starts the next one. The
    loop waits on the Recorder's focus source, so a switch wakes it at once; the one-second
    fallback only re-reads local switches and the settle clock, never page content.
  - **What it reads.** The same seam a capture uses: `read_reader_context` (allowlist, pause,
    identity, revision) then `ReaderRegistry::capture(..., allow_high_cost = false,
    chars = Some(text-span-chars))`. The body is truncated to the live character cap and stored as
    `TextSpan { at, target, text, total_chars, anchor, hash }`; the target takes the app id plus
    the reader locator's web host or document path, and the hash is FNV-1a over the stored text.
  - **What it refuses.** A pause (or an unreadable pause state) fails closed, an excluded or
    unidentified app is skipped, Tweakie's own pid is skipped, and a capture-policy revision
    change during the read drops the body. `remember_text` off reads nothing. The settle value and
    character cap are read from the Recorder atomics before each use, so a Settings save applies
    without a restart; the UI pushes `text-span-settle-secs` at startup and on every rules save.
  - **Tests.** Unit tests cover one read per stillness, no re-read without new attention, dedupe
    of an unchanged page, a changed body as a new span, pause / denied / own window / stale
    revision / `remember_text = false` refusing, live settle and character caps, and file
    targets. `usecases/recent-activity` gains `page-text`: read a grocery list, switch away, and
    ask what it said. The daemon has no `settings.json` of its own, so its sampler runs with the
    Recorder's default (on) and the launch-argument allowlist, matching its existing capture
    configuration. The #331 text / text-only arms still need the paired real-desktop recheck once
    the ring is non-empty.
