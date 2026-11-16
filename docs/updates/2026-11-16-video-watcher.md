- 2026-11-16 — **Video reader (#231)**: `protocols::VideoReader` returns the local file or video
  URL locator, an explicit position and a bounded caption window. Position comes from an injected
  `VideoStateProvider` (the controlled Chromium channel) as `cdp`, otherwise the OS media session
  sensor as `smtc`, or a caller-supplied stored position as `file`; when none answers the source
  is `none` and the timestamp is `unknown`, never inferred from the locator. SMTC is used only for
  the focused app or, without an app match, a local file stem that exactly matches the session
  title (a substring or a common stem such as `video` cannot borrow a session); the sensor's
  extrapolation detail is kept and a session from another app is refused. A playing CDP element
  that reports 0 s with `readyState <= 1` is a suspected seek reset (a source without Range
  support): it becomes `position_source: none`, `buffering`, and an issue instead of an exact
  timestamp, while a stored `file` position is trusted. An SMTC fallback keeps the primary
  channel's observed 0 and drops its buffering flag. `mediaKeys` is detected as DRM; the reader
  reports `Unsupported` and never parses protected content or extracts frames. Captions are the
  page's caption/subtitle `<track>` source first (the element is paired with its `TextTrack` by
  identity, not index), then sidecars next to a local video (`<stem>.vtt`/`.srt` and
  `<stem>.<language>.vtt`/`.srt`, one flat bounded listing). A page `file://` track is accepted
  only inside the local video's own directory; an `http(s)` track must be a public destination
  (literal loopback/private/link-local/single-label hosts and their trailing-root-dot forms are
  refused before a request) and is one anonymous GET with an 8-second timeout, the web reader's
  redirect policy, a 5 MiB fetch cap and a 1 MiB caption cap. Local caption bytes are decoded as
  UTF-8 then Windows-1252, not lossy UTF-8 and without the HTML charset prologue scan (a cue that
  mentions `charset=` is content, not a declaration); a capped read that ends inside a multi-byte
  sequence keeps its valid UTF-8 prefix instead of falling back to Windows-1252 for the whole file. `ts`/`mts` are not treated as video
  extensions because they also name TypeScript sources. VTT/SRT parsing skips malformed and backwards cues, caps cue text, and
  builds a ±30 s window in time order capped at 40 cues and 8 KiB; clipping is
  `content.truncated`. The block records caption source/channel/kind, cue and window counts, anchor
  and `anchor_source`, language and label. `position_alignment` is `same-source` for a CDP position
  with a page track or the same local file, `cross-source` for SMTC with a sidecar, otherwise
  `unknown`. A missing caption source keeps the locator/position report and adds a note. The
  optional `KeyframeProvider` seam has an `FfmpegKeyframes` implementation that runs
  `ffmpeg -ss <position> -i <file> -frames:v 1` with a deadline of the smaller of 30 seconds and
  the caller's remaining budget, kills it on cancel, and writes one JPEG to caller-owned managed
  storage; a missing ffmpeg is `Unsupported` and writes nothing, and an encrypted element is never
  extracted. All three provider seams receive the caller's deadline. CDP `MediaState` now carries
  each `<track>`'s resolved `src` and an `encrypted` flag. `probe-cli` registers the reader without
  a CDP media-state or keyframe provider. Hermetic tests cover local VTT/SRT and language
  variants, window and cue caps, seek reset, focused-app-only SMTC, exact-title matching,
  private-host and out-of-directory track refusal, page/file tracks, refused-track fallback, every
  position source, a trusted stored 0, Windows-1252 captions, a capped UTF-8 caption cut mid-character,
  an expired keyframe deadline, DRM,
  an audio element, keyframe success/failure/absence, cancellation, malformed cues and untrusted
  registry evidence. No live video evidence is claimed;
  macOS compiles the same local-file, caption and ffmpeg paths, with no SMTC fallback there.
  Refs #205 and #231.
