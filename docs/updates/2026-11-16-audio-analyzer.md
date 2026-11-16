- 2026-11-16 — **Audio reader (#232)**: `protocols::AudioReader` returns the local audio file,
  local video or audio URL locator, an explicit position/duration and a bounded transcript
  window. Position comes from an injected media-state provider as `cdp`, otherwise the OS media
  session sensor as `smtc`, or a caller-supplied stored position as `file`; when none answers the
  source is `none`. The position rules are the video reader's: an exact CDP position wins, an
  SMTC fallback is accepted only for the focused app or an exact normalized file-stem title, and
  a playing CDP element that reports 0 s with `readyState <= 1` is a suspected seek reset reported
  as unknown instead of an exact timestamp. The block records state, position, duration,
  `position_source`, the media element, the CDP `src` and a DRM flag. Transcription is an
  injected `TranscriptionPort`: no engine, model or process is bundled (the dependency decision
  recorded on #232), and without a port the locator/position report carries an `Unsupported`
  note. A local video's audio track needs a separate injected `AudioExtractionPort`; the built-in
  `FfmpegAudio` extracts a 16 kHz mono WAV under the smaller of 30 seconds and the caller's
  remaining budget, kills ffmpeg on cancel, and removes the temporary WAV after the transcription
  attempt. Extraction passes `-fs 33554432`, and an empty, non-regular or above-32-MiB track is
  rejected and removed; canonical-path identity decides whether the returned file is the source,
  so a re-spelled extractor path cannot delete user media, and removal requires a proven
  difference, so an unprovable identity keeps the file. A missing ffmpeg is `Unsupported` and
  writes nothing.
  Engine segments are validated and sorted; empty, non-finite, negative or backwards segments are
  skipped with a note. More than 4000 segments are cut to the ones nearest the position (the
  earliest when no position is known), so a late position still has a window. The window is ±30 s
  around the position, at most 60 segments and 8 KiB; `content.truncated` also covers a single
  segment longer than 2000 characters, so a clipped segment never looks complete; the
  block records the source, channel (`file` or `extracted`), counts, anchor, language and engine
  detail. A transcript duration fills an absent channel duration. Remote streams and streaming
  apps stay metadata-only: the reader never fetches or records them and loopback capture is out
  of scope. A streaming app with no file or audio-extension URL is recognized through the focused
  app's OS media session and yields a `none` locator, session metadata and a `Downgraded` note;
  its `applies` probe bounds session enumeration to 500 ms; a successful snapshot is cached per
  normalized focused app for up to 2 s in `applies`, and a streaming read reuses it only within
  1 s, otherwise re-enumerating for current state and position. `applies` and `read` share the
  eligibility rule, so a document path (blank counts as absent), a missing app or an `http(s)`
  video URL never becomes a stream; an `http(s)` PDF URL stays with the PDF reader, and a
  `file:` URL that names no audio or video file stays with the reader that owns it. Encrypted audio is never transcribed.
  `content.origin` is `file`, and `content.position_alignment` is `same-source`, `cross-source`
  or `unknown` under the video reader's rules. A local video is claimed only when both an engine
  and an extractor are injected, so an unconfigured capture does not add a second,
  transcript-less item to the video reader's.
  `probe-cli` registers the reader without a state, engine or extractor, so it reports metadata
  plus the no-engine note for audio until a caller injects them. Hermetic tests cover
  a local WAV with a window, no engine, a remote stream, a streaming app, SMTC fallback, a seek
  reset, encrypted audio, malformed segments, a cap near a late position, transcript duration,
  engine failure, video extraction and temporary-file removal, source preservation, unusable-track
  removal, an expired budget, cancellation, applicability, a missing ffmpeg and untrusted
  registry evidence. No live transcription or loopback evidence is claimed; macOS
  compiles the same local-file, extraction and transcript paths with no SMTC fallback.
  Refs #205 and #232.
