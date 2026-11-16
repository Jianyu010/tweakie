- 2026-11-16 — **Video reader (#231)**: `protocols::VideoReader` returns the local file or video
  URL locator, an explicit position and a bounded caption window. Position comes from an injected
  `VideoStateProvider` (the controlled Chromium channel) as `cdp`, otherwise the OS media session
  sensor as `smtc`, or a caller-supplied stored position as `file`; when none answers the source
  is `none` and the timestamp is `unknown`, never inferred from the locator. SMTC is used only for
  the focused app (or a local file whose stem matches the session title), keeps the sensor's
  extrapolation detail, and a session from another app is refused. A playing element that reports
  0 s with `readyState <= 1` is a suspected seek reset (a source without Range support): it becomes
  `position_source: none`, `buffering`, and an issue instead of an exact timestamp. `mediaKeys` is
  detected as DRM; the reader reports `Unsupported` and never parses protected content or extracts
  frames. Captions are the page's caption/subtitle `<track>` source first, then sidecars next to a
  local video (`<stem>.vtt`/`.srt` and `<stem>.<language>.vtt`/`.srt`, one flat bounded listing).
  A `file://` track uses the same checked, non-blocking, bounded local read as the web reader; an
  `http(s)` track is one anonymous GET with an 8-second timeout, the web reader's redirect policy
  and a 1 MiB caption cap. VTT/SRT parsing skips malformed and backwards cues, caps cue text, and
  builds a ±30 s window in time order capped at 40 cues and 8 KiB; clipping is
  `content.truncated`. The block records caption source/channel/kind, cue and window counts, anchor
  and `anchor_source`, language and label. `position_alignment` is `same-source` for a CDP position
  with a page track or the same local file, `cross-source` for SMTC with a sidecar, otherwise
  `unknown`. A missing caption source keeps the locator/position report and adds a note. The
  optional `KeyframeProvider` seam has an `FfmpegKeyframes` implementation that runs
  `ffmpeg -ss <position> -i <file> -frames:v 1` with a 30-second deadline, kills it on cancel, and
  writes one JPEG to caller-owned managed storage; a missing ffmpeg is `Unsupported` and writes
  nothing, and an encrypted element is never extracted. CDP `MediaState` now carries each
  `<track>`'s resolved `src` and an `encrypted` flag. `probe-cli` registers the reader without a
  CDP media-state or keyframe provider. Hermetic tests cover local VTT/SRT and language
  variants, window and cue caps, seek reset, focused-app-only SMTC, page/file tracks, refused-track
  fallback, every position source, DRM, an audio element, keyframe success/failure/absence,
  cancellation, malformed cues and untrusted registry evidence. No live video evidence is claimed;
  macOS compiles the same local-file, caption and ffmpeg paths, with no SMTC fallback there.
  Refs #205 and #231.
