//! Windows SMTC adapter. Read-only: this file calls only manager/session query methods.
//!
//! `GlobalSystemMediaTransportControlsSessionManager` is a WinRT object. Every call runs on a
//! worker thread that initializes an MTA, so a slow shell cannot block the reader and the caller's
//! deadline and [`common::Cancel`] still apply. The worker is detached if the caller gives up; it
//! owns only cloned WinRT handles and exits when the OS call returns.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::Cancel;
use contracts::{Issue, IssueKind};
use windows::Foundation::{DateTime, TimeSpan};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as WinPlaybackStatus,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};

use super::{
    MAX_SESSIONS, MediaSessions, PlaybackState, RawMediaSession, cancelled_issue,
    over_budget_issue, snapshot_from_raw,
};

/// 100 ns ticks between 1601-01-01 (WinRT's epoch) and 1970-01-01 (UNIX's epoch).
const WINRT_UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
const POLL: Duration = Duration::from_millis(50);

pub(super) fn read_sessions(timeout: Duration, cancel: &Cancel) -> Result<MediaSessions, Issue> {
    if cancel.is_cancelled() {
        return Err(cancelled_issue());
    }
    if timeout.is_zero() {
        return Err(over_budget_issue(timeout));
    }
    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::sync_channel(1);
    let worker_cancel = cancel.clone();
    std::thread::Builder::new()
        .name("media-sessions".into())
        .spawn(move || {
            let _ = tx.send(read_winrt_sessions(&worker_cancel));
        })
        .map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("cannot start the media-session reader: {error}"),
            )
        })?;

    loop {
        if cancel.is_cancelled() {
            return Err(cancelled_issue());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(over_budget_issue(timeout));
        }
        match rx.recv_timeout(remaining.min(POLL)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the media-session reader stopped without a result",
                ));
            }
        }
    }
}

fn read_winrt_sessions(cancel: &Cancel) -> Result<MediaSessions, Issue> {
    ensure_winrt();
    if cancel.is_cancelled() {
        return Err(cancelled_issue());
    }
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .and_then(|operation| operation.get())
        .map_err(|error| winrt_issue("requesting the SMTC manager", error))?;

    let now = SystemTime::now();
    let current = match manager.GetCurrentSession() {
        Ok(session) => Some(read_session(&session, cancel)?),
        // SMTC returns an error when there is no current session; that is an empty result, not a
        // failure of the whole read.
        Err(_) => None,
    };

    let mut issues = Vec::new();
    let sessions = manager
        .GetSessions()
        .map_err(|error| winrt_issue("listing media sessions", error))?;
    let count = sessions
        .Size()
        .map_err(|error| winrt_issue("counting media sessions", error))?;
    // Read one extra so `snapshot_from_raw` can report truncation instead of silently dropping.
    let limit = count.min(MAX_SESSIONS as u32 + 1);
    let mut raw_sessions = Vec::with_capacity(limit as usize);
    for index in 0..limit {
        if cancel.is_cancelled() {
            return Err(cancelled_issue());
        }
        match sessions.GetAt(index) {
            Ok(session) => raw_sessions.push(read_session(&session, cancel)?),
            Err(error) => issues.push(winrt_issue("reading a media session", error)),
        }
    }

    let mut snapshot = snapshot_from_raw(current, raw_sessions, now);
    snapshot.issues.extend(issues);
    Ok(snapshot)
}

fn read_session(
    session: &GlobalSystemMediaTransportControlsSession,
    cancel: &Cancel,
) -> Result<RawMediaSession, Issue> {
    if cancel.is_cancelled() {
        return Err(cancelled_issue());
    }
    let mut issues = Vec::new();
    let app_id = match session.SourceAppUserModelId() {
        Ok(value) => value.to_string_lossy(),
        Err(error) => {
            issues.push(winrt_issue("reading the media app id", error));
            String::new()
        }
    };

    let (title, artist, album) = match session
        .TryGetMediaPropertiesAsync()
        .and_then(|operation| operation.get())
    {
        Ok(properties) => (
            hstring(properties.Title()),
            hstring(properties.Artist()),
            hstring(properties.AlbumTitle()),
        ),
        Err(error) => {
            issues.push(winrt_issue("reading media properties", error));
            (None, None, None)
        }
    };

    let playback_state = match session.GetPlaybackInfo() {
        Ok(info) => match info.PlaybackStatus() {
            Ok(status) => playback_state(status),
            Err(error) => {
                issues.push(winrt_issue("reading the playback status", error));
                PlaybackState::Unknown
            }
        },
        Err(error) => {
            issues.push(winrt_issue("reading playback information", error));
            PlaybackState::Unknown
        }
    };

    let mut start = None;
    let mut end = None;
    let mut position = None;
    let mut last_updated = None;
    match session.GetTimelineProperties() {
        Ok(timeline) => {
            start = timeline.StartTime().ok().and_then(time_span);
            end = timeline.EndTime().ok().and_then(time_span);
            position = timeline.Position().ok().and_then(time_span);
            last_updated = timeline.LastUpdatedTime().ok().and_then(date_time);
        }
        Err(error) => issues.push(winrt_issue("reading the media timeline", error)),
    }

    Ok(RawMediaSession {
        app_id,
        title,
        artist,
        album,
        playback_state,
        start,
        end,
        position,
        last_updated,
        issues,
    })
}

fn hstring(value: windows::core::Result<windows::core::HSTRING>) -> Option<String> {
    value.ok().map(|value| value.to_string_lossy())
}

fn playback_state(status: WinPlaybackStatus) -> PlaybackState {
    match status.0 {
        0 => PlaybackState::Closed,
        1 => PlaybackState::Opened,
        2 => PlaybackState::Changing,
        3 => PlaybackState::Stopped,
        4 => PlaybackState::Playing,
        5 => PlaybackState::Paused,
        _ => PlaybackState::Unknown,
    }
}

fn time_span(value: TimeSpan) -> Option<Duration> {
    if value.Duration < 0 {
        return None;
    }
    let nanos = u64::try_from(value.Duration).ok()?.checked_mul(100)?;
    Some(Duration::from_nanos(nanos))
}

fn date_time(value: DateTime) -> Option<SystemTime> {
    let ticks = value.UniversalTime.checked_sub(WINRT_UNIX_EPOCH_TICKS)?;
    let nanos = u64::try_from(ticks).ok()?.checked_mul(100)?;
    UNIX_EPOCH.checked_add(Duration::from_nanos(nanos))
}

fn winrt_issue(operation: &str, error: windows::core::Error) -> Issue {
    Issue::new(
        IssueKind::Failed,
        format!("{operation} failed: {}", error.message()),
    )
}

/// WinRT must be initialized on the calling thread. A fresh worker thread is MTA; `S_FALSE`
/// (already initialized) and a pre-existing apartment are both harmless for these agile objects.
fn ensure_winrt() {
    // SAFETY: initializes the calling thread's apartment; no borrowed state is involved.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winrt_time_values_become_durations_and_system_times() {
        assert_eq!(time_span(TimeSpan { Duration: 0 }), Some(Duration::ZERO));
        assert_eq!(
            time_span(TimeSpan {
                Duration: 12_020_891
            }),
            Some(Duration::from_nanos(1_202_089_100))
        );
        assert_eq!(time_span(TimeSpan { Duration: -1 }), None);
        assert_eq!(
            date_time(DateTime {
                UniversalTime: WINRT_UNIX_EPOCH_TICKS
            }),
            Some(UNIX_EPOCH)
        );
        assert_eq!(date_time(DateTime { UniversalTime: 0 }), None);
    }

    #[test]
    fn every_smtc_status_has_a_contract_value() {
        for (raw, expected) in [
            (0, PlaybackState::Closed),
            (1, PlaybackState::Opened),
            (2, PlaybackState::Changing),
            (3, PlaybackState::Stopped),
            (4, PlaybackState::Playing),
            (5, PlaybackState::Paused),
            (99, PlaybackState::Unknown),
        ] {
            assert_eq!(playback_state(WinPlaybackStatus(raw)), expected);
        }
    }

    #[test]
    fn a_zero_timeout_reports_over_budget() {
        match read_sessions(Duration::ZERO, &Cancel::default()) {
            Ok(_) => panic!("a zero deadline cannot finish a WinRT read"),
            Err(issue) => assert_eq!(issue.kind, IssueKind::OverBudget),
        }
    }

    #[test]
    fn a_cancelled_read_does_not_start_the_worker() {
        let cancel = Cancel::default();
        cancel.cancel();
        match read_sessions(Duration::from_secs(1), &cancel) {
            Ok(_) => panic!("a cancelled read must not return sessions"),
            Err(issue) => assert_eq!(issue.kind, IssueKind::Cancelled),
        }
    }

    /// Optional live evidence. Run only on Windows with a player active:
    /// `cargo test -p protocols live_windows_media_sessions -- --ignored`.
    #[test]
    #[ignore = "queries the live SMTC manager"]
    fn live_windows_media_sessions() {
        let sessions = super::read_sessions(Duration::from_secs(2), &Cancel::default())
            .expect("the SMTC manager");
        for session in &sessions.sessions {
            assert!(!session.app_id.is_empty());
            if let Some(position) = &session.position {
                assert!(position.seconds.is_finite() && position.seconds >= 0.0);
            }
        }
    }
}
