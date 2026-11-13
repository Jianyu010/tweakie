//! Read-only media-session sensor for the video and audio readers (issue #228).
//!
//! Windows reads the system media transport controls (SMTC): the app, title, artist, album,
//! playback state and timeline of every session the OS exposes. SMTC's position can lag behind
//! playback, so a playing session's position is advanced by the time since `LastUpdatedTime`
//! and labelled [`MediaPositionSource::SmtcExtrapolated`] with an explicit estimate detail. A
//! session that is not playing keeps the raw value.
//!
//! macOS does not have a stable, permission-safe system-wide Now Playing API: `MPNowPlayingInfoCenter`
//! describes only the calling app, and the private MediaRemote framework is not used. The sensor
//! therefore returns [`IssueKind::Unsupported`] there instead of scraping a player's UI. Linux
//! is unsupported too.
//!
//! The sensor only reads. It never plays, pauses, stops, seeks, changes volume or focuses an app;
//! the Windows adapter calls only the SMTC enumerating and query methods, and its manifest declares
//! [`SideEffect::ReadsUserState`].

use std::time::{Duration, SystemTime};

#[cfg(any(windows, test))]
use common::one_line;
use contracts::{Issue, IssueKind, SideEffect, Tier, ToolManifest};
use serde::{Deserialize, Serialize};

/// The tool name this sensor registers under when a reader asks for media-session evidence.
pub const MEDIA_SESSION_TOOL: &str = "media_session_sensor";

/// The default hard deadline for one read. SMTC property lookups normally answer in milliseconds;
/// a stuck shell should not hold a reader.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// The largest text value copied from SMTC, after [`common::one_line`] sanitization.
pub const MAX_SESSION_TEXT_CHARS: usize = 400;

/// At most this many sessions are returned; the rest are reported as a truncation note.
pub const MAX_SESSIONS: usize = 16;

/// Do not invent playback progress from an update older than this. Five minutes is the same bound
/// the exploration used; a suspended machine or a stale session is then reported as raw SMTC data.
pub const MAX_EXTRAPOLATION: Duration = Duration::from_secs(300);

/// One read of the OS media sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MediaSessions {
    /// The session the OS currently considers current, when it names one. It is selected from
    /// `sessions`, never added as an extra beyond the list's bound.
    pub current: Option<MediaSession>,
    /// Every session the OS returned, in its own order.
    pub sessions: Vec<MediaSession>,
    /// Problems with the read as a whole, not with one session.
    #[serde(default)]
    pub issues: Vec<Issue>,
}

/// One media session, as the OS describes it. Text is sanitized and bounded; it is still
/// untrusted input and must be fenced like any other captured title.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaSession {
    /// SMTC's source app user model id (for example `Chrome` or a packaged app id).
    pub app_id: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub playback_state: PlaybackState,
    /// SMTC timeline start, relative to the media's own timeline. `None` when it did not report.
    pub start_seconds: Option<f64>,
    /// SMTC timeline end; this is the duration when `start_seconds` is zero or absent.
    pub end_seconds: Option<f64>,
    /// The position with an explicit source. `None` when SMTC reported no position.
    pub position: Option<MediaPosition>,
    /// SMTC's `LastUpdatedTime`, converted to `SystemTime`.
    pub last_updated: Option<SystemTime>,
    /// Problems with one session's fields; the rest of the session is still usable.
    #[serde(default)]
    pub issues: Vec<Issue>,
}

/// How a position was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaPositionSource {
    /// The value SMTC reported, without adjustment.
    Smtc,
    /// SMTC's value advanced by the elapsed time since its last update, while playing.
    SmtcExtrapolated,
}

impl MediaPositionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Smtc => "smtc",
            Self::SmtcExtrapolated => "smtc-extrapolated",
        }
    }
}

/// A session's position and how much to trust it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaPosition {
    /// The position to use, in seconds.
    pub seconds: f64,
    /// The unmodified SMTC timeline value, in seconds, before extrapolation.
    pub observed_seconds: f64,
    pub source: MediaPositionSource,
    /// A short explanation when the value is adjusted or could not be adjusted. Never content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl MediaPosition {
    /// Whether this value was advanced past the raw SMTC reading.
    pub fn is_estimated(&self) -> bool {
        matches!(self.source, MediaPositionSource::SmtcExtrapolated)
    }
}

/// The playback state SMTC reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PlaybackState {
    Closed,
    Opened,
    Changing,
    Stopped,
    Playing,
    Paused,
    /// A status value this build does not know. Treated as not playing.
    #[default]
    Unknown,
}

impl PlaybackState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Opened => "opened",
            Self::Changing => "changing",
            Self::Stopped => "stopped",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Unknown => "unknown",
        }
    }

    /// Only `Playing` justifies advancing the position; every other state keeps it as reported.
    pub const fn is_playing(self) -> bool {
        matches!(self, Self::Playing)
    }
}

/// Read every media session the OS exposes. On Windows this queries SMTC; macOS and Linux return
/// an `Unsupported` issue. An OS with no session returns an empty [`MediaSessions`], not an error.
pub fn media_sessions(cancel: &common::Cancel) -> Result<MediaSessions, Issue> {
    media_sessions_with_timeout(DEFAULT_TIMEOUT, cancel)
}

/// [`media_sessions`] with a caller's hard deadline. A read that does not finish is an
/// `OverBudget` issue; a cancelled read is a `Cancelled` issue.
pub fn media_sessions_with_timeout(
    timeout: Duration,
    cancel: &common::Cancel,
) -> Result<MediaSessions, Issue> {
    if cancel.is_cancelled() {
        return Err(cancelled_issue());
    }
    #[cfg(windows)]
    {
        windows::read_sessions(timeout, cancel)
    }
    #[cfg(not(windows))]
    {
        let _ = timeout;
        Err(unsupported_issue())
    }
}

/// The sensor's manifest. It is read-only: no play, pause, stop, seek, volume or focus call exists
/// in this module.
pub fn media_session_manifest() -> ToolManifest {
    ToolManifest {
        name: MEDIA_SESSION_TOOL.into(),
        description: "Read the OS media session (app, title, artist, album, playback state and \
                      timeline) without controlling playback."
            .into(),
        input_schema: serde_json::json!({"type": "object", "additionalProperties": false}),
        tier: Tier::Text,
        side_effect: SideEffect::ReadsUserState,
    }
}

#[cfg(not(windows))]
fn unsupported_issue() -> Issue {
    #[cfg(target_os = "macos")]
    let message = "system media sessions have no stable, permission-safe macOS API; \
                   Tweakie does not use the private MediaRemote framework or scrape player UI";
    #[cfg(not(target_os = "macos"))]
    let message = "system media sessions are not supported on this platform";
    Issue::new(IssueKind::Unsupported, message)
}

fn cancelled_issue() -> Issue {
    Issue::new(IssueKind::Cancelled, "the media-session read was cancelled")
}

#[cfg(windows)]
fn over_budget_issue(timeout: Duration) -> Issue {
    Issue::new(
        IssueKind::OverBudget,
        format!(
            "the media-session read did not finish within {} ms",
            timeout.as_millis()
        ),
    )
}

/// The raw fields one platform adapter hands over. Kept separate from [`MediaSession`] so the
/// extrapolation rules are testable without an OS media session.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawMediaSession {
    pub(crate) app_id: String,
    pub(crate) title: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) playback_state: PlaybackState,
    pub(crate) start: Option<Duration>,
    pub(crate) end: Option<Duration>,
    pub(crate) position: Option<Duration>,
    pub(crate) last_updated: Option<SystemTime>,
    pub(crate) issues: Vec<Issue>,
}

/// Build a snapshot from platform-neutral raw values at one `now`. `current` is an index into
/// `sessions`, so the current session is always one of the returned list and cannot raise the
/// list's bound.
#[cfg(any(windows, test))]
pub(crate) fn snapshot_from_raw(
    current: Option<usize>,
    mut sessions: Vec<RawMediaSession>,
    now: SystemTime,
) -> MediaSessions {
    let mut issues = Vec::new();
    if sessions.len() > MAX_SESSIONS {
        sessions.truncate(MAX_SESSIONS);
        issues.push(Issue::new(
            IssueKind::Downgraded,
            format!("more than {MAX_SESSIONS} media sessions; the list was truncated"),
        ));
    }
    let sessions: Vec<MediaSession> = sessions
        .into_iter()
        .map(|session| session.into_session(now))
        .collect();
    let current = current
        .filter(|index| *index < sessions.len())
        .and_then(|index| sessions.get(index).cloned());
    MediaSessions {
        current,
        sessions,
        issues,
    }
}

#[cfg(any(windows, test))]
impl RawMediaSession {
    fn into_session(self, now: SystemTime) -> MediaSession {
        let RawMediaSession {
            app_id,
            title,
            artist,
            album,
            playback_state,
            start,
            end,
            position,
            last_updated,
            mut issues,
        } = self;
        let position = position_from(playback_state, position, start, end, last_updated, now);
        if position.is_none() {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the media session did not report a timeline position",
            ));
        }
        MediaSession {
            app_id: one_line(app_id.trim(), MAX_SESSION_TEXT_CHARS),
            title: optional_text(title),
            artist: optional_text(artist),
            album: optional_text(album),
            playback_state,
            start_seconds: start.map(|value| value.as_secs_f64()),
            end_seconds: end.map(|value| value.as_secs_f64()),
            position,
            last_updated,
            issues,
        }
    }
}

#[cfg(any(windows, test))]
fn optional_text(value: Option<String>) -> Option<String> {
    let text = one_line(
        value.as_deref().unwrap_or_default().trim(),
        MAX_SESSION_TEXT_CHARS,
    );
    (!text.is_empty()).then_some(text)
}

/// The position rule used by every platform adapter: advance only a playing session whose
/// `LastUpdatedTime` is recent enough, and label the result as an estimate.
#[cfg(any(windows, test))]
fn position_from(
    state: PlaybackState,
    raw: Option<Duration>,
    start: Option<Duration>,
    end: Option<Duration>,
    last_updated: Option<SystemTime>,
    now: SystemTime,
) -> Option<MediaPosition> {
    let raw = raw?;
    let observed_seconds = raw.as_secs_f64();
    if !state.is_playing() {
        return Some(MediaPosition {
            seconds: raw.as_secs_f64(),
            observed_seconds,
            source: MediaPositionSource::Smtc,
            detail: None,
        });
    }
    let Some(last_updated) = last_updated else {
        return Some(MediaPosition {
            seconds: raw.as_secs_f64(),
            observed_seconds,
            source: MediaPositionSource::Smtc,
            detail: Some(
                "SMTC did not report a last update time; the position is not advanced".into(),
            ),
        });
    };
    let elapsed = match now.duration_since(last_updated) {
        Ok(elapsed) if elapsed <= MAX_EXTRAPOLATION => elapsed,
        Ok(_) => {
            return Some(MediaPosition {
                seconds: raw.as_secs_f64(),
                observed_seconds,
                source: MediaPositionSource::Smtc,
                detail: Some(
                    "the last SMTC update is older than five minutes; the position is not advanced"
                        .into(),
                ),
            });
        }
        Err(_) => {
            return Some(MediaPosition {
                seconds: raw.as_secs_f64(),
                observed_seconds,
                source: MediaPositionSource::Smtc,
                detail: Some(
                    "the last SMTC update is in the future; the position is not advanced".into(),
                ),
            });
        }
    };
    if elapsed.is_zero() {
        return Some(MediaPosition {
            seconds: raw.as_secs_f64(),
            observed_seconds,
            source: MediaPositionSource::Smtc,
            detail: None,
        });
    }
    let candidate = raw.saturating_add(elapsed);
    let estimated = clamp_estimate(candidate, raw, start, end);
    let advance = estimated.saturating_sub(raw);
    let detail = if advance < elapsed {
        format!(
            "position extrapolated {:.3} s past the last SMTC update and capped at the timeline end",
            advance.as_secs_f64()
        )
    } else {
        format!(
            "position extrapolated {:.3} s past the last SMTC update",
            elapsed.as_secs_f64()
        )
    };
    Some(MediaPosition {
        seconds: estimated.as_secs_f64(),
        observed_seconds,
        source: MediaPositionSource::SmtcExtrapolated,
        detail: Some(detail),
    })
}

/// A live stream or a player that omits its duration can report `EndTime` zero or behind
/// `StartTime`. That is an unknown end, not a ceiling: only a well-formed end beyond the raw
/// observation can cap an estimate, so a stale end never moves a playing position backwards.
#[cfg(any(windows, test))]
fn clamp_estimate(
    value: Duration,
    observed: Duration,
    start: Option<Duration>,
    end: Option<Duration>,
) -> Duration {
    let Some(end) = end else {
        return value;
    };
    if end.is_zero() || end <= observed || start.is_some_and(|start| end <= start) {
        return value;
    }
    value.min(end)
}

#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn raw(
        state: PlaybackState,
        position: Option<Duration>,
        last_updated: Option<SystemTime>,
    ) -> RawMediaSession {
        RawMediaSession {
            app_id: "Chrome".into(),
            title: Some("Synthetic page".into()),
            artist: Some("Test artist".into()),
            album: Some("Test album".into()),
            playback_state: state,
            start: Some(Duration::ZERO),
            end: Some(Duration::from_secs(40)),
            position,
            last_updated,
            issues: Vec::new(),
        }
    }

    #[test]
    fn a_playing_position_is_extrapolated_and_labelled() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let session = raw(
            PlaybackState::Playing,
            Some(Duration::from_secs(12)),
            Some(now - Duration::from_secs(5)),
        )
        .into_session(now);
        let position = session.position.expect("a position");
        assert_eq!(position.observed_seconds, 12.0);
        assert!((position.seconds - 17.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.source, MediaPositionSource::SmtcExtrapolated);
        assert!(position.is_estimated());
        let detail = position.detail.expect("an estimate detail");
        assert!(detail.contains("extrapolated"), "{detail}");
        assert!(session.issues.is_empty(), "{:?}", session.issues);
    }

    #[test]
    fn an_estimate_is_clamped_to_the_timeline_end() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let mut session = raw(
            PlaybackState::Playing,
            Some(Duration::from_secs(37)),
            Some(now - Duration::from_secs(5)),
        );
        session.end = Some(Duration::from_secs(38));
        let position = session.into_session(now).position.expect("a position");
        assert!((position.seconds - 38.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.source, MediaPositionSource::SmtcExtrapolated);
        assert!(position.detail.unwrap().contains("capped"));
    }

    #[test]
    fn an_estimate_never_moves_below_the_observed_position() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let mut session = raw(
            PlaybackState::Playing,
            Some(Duration::from_secs(39)),
            Some(now - Duration::from_secs(5)),
        );
        session.end = Some(Duration::from_secs(38));
        let position = session.into_session(now).position.expect("a position");
        assert!((position.seconds - 44.0).abs() < 1e-9, "{position:?}");
        assert!(
            position.seconds >= position.observed_seconds,
            "{position:?}"
        );
        assert_eq!(position.source, MediaPositionSource::SmtcExtrapolated);
    }

    #[test]
    fn an_unknown_end_does_not_clamp_a_live_position_to_zero() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let mut session = raw(
            PlaybackState::Playing,
            Some(Duration::from_secs(120)),
            Some(now - Duration::from_secs(5)),
        );
        session.end = Some(Duration::ZERO);
        let position = session.into_session(now).position.expect("a position");
        assert!((position.seconds - 125.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.source, MediaPositionSource::SmtcExtrapolated);
    }

    #[test]
    fn a_non_playing_position_is_returned_as_reported() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let mut session = raw(
            PlaybackState::Paused,
            Some(Duration::from_secs(45)),
            Some(now - Duration::from_secs(5)),
        );
        session.start = Some(Duration::from_secs(10));
        session.end = Some(Duration::from_secs(40));
        let position = session.into_session(now).position.expect("a position");
        assert!((position.seconds - 45.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.observed_seconds, 45.0);
        assert_eq!(position.source, MediaPositionSource::Smtc);
    }

    #[test]
    fn a_paused_session_does_not_advance() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let position = raw(
            PlaybackState::Paused,
            Some(Duration::from_secs(12)),
            Some(now - Duration::from_secs(5)),
        )
        .into_session(now)
        .position
        .expect("a position");
        assert!((position.seconds - 12.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.source, MediaPositionSource::Smtc);
        assert!(!position.is_estimated());
        assert_eq!(position.detail, None);
    }

    #[test]
    fn a_stopped_session_keeps_its_reported_position() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let position = raw(
            PlaybackState::Stopped,
            Some(Duration::from_secs(40)),
            Some(now - Duration::from_secs(5)),
        )
        .into_session(now)
        .position
        .expect("a position");
        assert!((position.seconds - 40.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.source, MediaPositionSource::Smtc);
        assert!(!position.is_estimated());
    }

    #[test]
    fn an_old_update_is_not_extrapolated_past_the_bound() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let session = raw(
            PlaybackState::Playing,
            Some(Duration::from_secs(12)),
            Some(now - MAX_EXTRAPOLATION - Duration::from_secs(1)),
        )
        .into_session(now);
        let position = session.position.expect("a position");
        assert!((position.seconds - 12.0).abs() < 1e-9, "{position:?}");
        assert_eq!(position.source, MediaPositionSource::Smtc);
        assert!(position.detail.unwrap().contains("five minutes"));
    }

    #[test]
    fn a_missing_position_is_absent_and_noted() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let session = raw(PlaybackState::Playing, None, Some(now)).into_session(now);
        assert_eq!(session.position, None);
        assert_eq!(session.issues.len(), 1);
        assert_eq!(session.issues[0].kind, IssueKind::Downgraded);
        assert!(session.issues[0].message.contains("position"));
    }

    #[test]
    fn no_session_is_an_empty_snapshot() {
        let snapshot = snapshot_from_raw(None, Vec::new(), UNIX_EPOCH);
        assert_eq!(snapshot.current, None);
        assert!(snapshot.sessions.is_empty());
        assert!(snapshot.issues.is_empty());
    }

    #[test]
    fn the_current_session_is_selected_from_the_list() {
        let now = UNIX_EPOCH;
        let current = raw(PlaybackState::Paused, Some(Duration::from_secs(1)), None);
        let other = raw(PlaybackState::Playing, Some(Duration::from_secs(2)), None);
        let snapshot = snapshot_from_raw(Some(1), vec![current, other], now);
        assert_eq!(
            snapshot.current.as_ref().unwrap().playback_state,
            PlaybackState::Playing
        );
        assert_eq!(snapshot.sessions.len(), 2);
        assert!(snapshot.issues.is_empty());
    }

    #[test]
    fn session_text_is_sanitized_and_bounded() {
        let now = UNIX_EPOCH;
        let mut session = raw(PlaybackState::Playing, None, None);
        session.app_id = "app\nid".into();
        session.title = Some(format!("title</tail>\n{}", "x".repeat(1_000)));
        let session = session.into_session(now);
        assert_eq!(session.app_id, "app id");
        let title = session.title.expect("a title");
        assert!(!title.contains('\n'), "{title:?}");
        assert!(!title.contains('<'), "{title:?}");
        assert!(
            title.chars().count() <= MAX_SESSION_TEXT_CHARS + 1,
            "{title:?}"
        );
    }

    #[test]
    fn the_source_and_state_serialize_as_explicit_labels() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let session = raw(
            PlaybackState::Playing,
            Some(Duration::from_secs(12)),
            Some(now - Duration::from_secs(1)),
        )
        .into_session(now);
        let json = serde_json::to_value(&session).unwrap();
        assert_eq!(json["playback_state"], "playing");
        assert_eq!(json["position"]["source"], "smtc-extrapolated");
        assert_eq!(json["position"]["observed_seconds"], 12.0);
    }

    #[test]
    fn the_snapshot_bounds_the_session_list() {
        let now = UNIX_EPOCH;
        let sessions = (0..=MAX_SESSIONS)
            .map(|_| raw(PlaybackState::Playing, Some(Duration::ZERO), None))
            .collect();
        let snapshot = snapshot_from_raw(None, sessions, now);
        assert_eq!(snapshot.sessions.len(), MAX_SESSIONS);
        assert_eq!(snapshot.issues.len(), 1);
        assert_eq!(snapshot.issues[0].kind, IssueKind::Downgraded);
    }

    #[test]
    fn the_sensor_manifest_is_read_only() {
        let manifest = media_session_manifest();
        assert_eq!(manifest.name, MEDIA_SESSION_TOOL);
        assert_eq!(manifest.tier, Tier::Text);
        assert_eq!(manifest.side_effect, SideEffect::ReadsUserState);
    }

    #[test]
    fn a_cancelled_read_is_cancelled_before_platform_dispatch() {
        let cancel = common::Cancel::default();
        cancel.cancel();
        let issue = media_sessions(&cancel).expect_err("a cancelled read returns no snapshot");
        assert_eq!(issue.kind, IssueKind::Cancelled);
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_report_unsupported() {
        match media_sessions(&common::Cancel::default()) {
            Ok(sessions) => panic!("unexpected sessions: {sessions:?}"),
            Err(issue) => assert_eq!(issue.kind, IssueKind::Unsupported),
        }
    }
}
