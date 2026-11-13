- 2026-11-13 — **Read-only media-session sensor (#228)**: `protocols::media_sessions` reads the
  Windows system media transport controls (`GlobalSystemMediaTransportControlsSessionManager`) and
  returns every session's app id, title, artist, album, playback state, timeline start/end and
  `LastUpdatedTime`. A playing session's position is advanced by the time since its last update
  and labelled `smtc-extrapolated` with an `observed_seconds` value and an explicit estimate
  detail; non-playing sessions keep the raw `smtc` value, an update older than five minutes or a
  missing/future stamp is not advanced, and a playing estimate is clamped only to a well-formed
  end that is ahead of the observed position (a zero, behind-start or behind-observed end is
  unknown, so a live stream does not collapse to zero and the estimate never moves backwards),
  with the detail stating the applied advance and the cap. A session
  with no position is kept with a `Downgraded` issue, and per-field SMTC getter failures become
  `Failed` issues. The read has a default two-second hard deadline
  (`media_sessions_with_timeout` for a caller budget), observes `Cancel`, runs WinRT on an MTA
  worker so a slow shell cannot block the caller, caps detached workers at four in-flight reads
  (a busy pool waits on a condition variable until the deadline and is woken as soon as a slot
  frees, instead of failing immediately), rejects an
  out-of-range deadline as `OverBudget` rather than panicking, and bounds the list to 16 sessions
  with a truncation note; `current` is selected from the list,
  and a listed current session is reused by COM identity instead of being read twice. The sensor only queries playback; it never plays,
  pauses, stops, seeks, changes volume or focuses an app, and its manifest is
  `SideEffect::ReadsUserState`. macOS has no stable, permission-safe system-wide Now Playing API
  (`MPNowPlayingInfoCenter` describes only the calling app, and private MediaRemote is not used),
  so it returns `Unsupported` rather than scraping player UI; Linux is unsupported too. Hermetic
  tests cover playing extrapolation and its label, clamping, paused and stopped sessions, a stale
  update, a missing position, no session, bounded sanitized text, list truncation and the
  read-only manifest. A live SMTC read succeeded on Windows with no active session; no live
  playing-session evidence is claimed. Refs #205 and #228.
