//! Windows SMTC adapter. Read-only: this file calls only manager/session query methods.
//!
//! `GlobalSystemMediaTransportControlsSessionManager` is a WinRT object. Every call runs on a
//! worker thread that initializes an MTA, so a slow shell cannot block the reader and the caller's
//! deadline and [`common::Cancel`] still apply. The worker is detached if the caller gives up; it
//! owns only cloned WinRT handles and exits when the OS call returns. At most four such reads run
//! at once, so repeated polling of a hung shell cannot accumulate threads without bound.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::Cancel;
use contracts::{Issue, IssueKind};
use windows::Foundation::{DateTime, TimeSpan};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as WinPlaybackStatus,
};
use windows::Win32::Foundation::{E_POINTER, S_OK};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};

use super::{
    MAX_SESSIONS, MediaSessions, PlaybackState, RawMediaSession, cancelled_issue,
    over_budget_issue, snapshot_from_raw,
};

/// 100 ns ticks between 1601-01-01 (WinRT's epoch) and 1970-01-01 (UNIX's epoch).
const WINRT_UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
const POLL: Duration = Duration::from_millis(50);
/// A hung WinRT call keeps its worker alive after the caller gives up. Bound how many such
/// workers can exist so repeated polling cannot accumulate threads without limit.
const MAX_IN_FLIGHT_READS: usize = 4;
/// Guarded by the same mutex as the count so a freed slot cannot be missed by a waiter.
static WORKERS: Mutex<usize> = Mutex::new(0);
static WORKERS_CHANGED: Condvar = Condvar::new();

struct InFlightRead;

impl Drop for InFlightRead {
    fn drop(&mut self) {
        let mut in_flight = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
        *in_flight = in_flight.saturating_sub(1);
        drop(in_flight);
        WORKERS_CHANGED.notify_one();
    }
}

#[cfg(test)]
fn reserve_worker() -> Option<InFlightRead> {
    let mut in_flight = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
    if *in_flight >= MAX_IN_FLIGHT_READS {
        return None;
    }
    *in_flight += 1;
    Some(InFlightRead)
}

/// Take a worker slot, sleeping on the condvar when the pool is full so a read that frees its
/// slot wakes the waiter immediately instead of waiting for the next poll.
fn reserve_worker_until(deadline: Instant, cancel: &Cancel) -> Result<InFlightRead, Issue> {
    let mut in_flight = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled_issue());
        }
        if *in_flight < MAX_IN_FLIGHT_READS {
            *in_flight += 1;
            return Ok(InFlightRead);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the media-session reader is busy; no worker slot became available before the \
                 deadline",
            ));
        }
        // The shorter slice only bounds how long `Cancel` can go unnoticed; a freed slot
        // notifies the condvar and returns at once.
        in_flight = WORKERS_CHANGED
            .wait_timeout(in_flight, remaining.min(POLL))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

pub(super) fn read_sessions(timeout: Duration, cancel: &Cancel) -> Result<MediaSessions, Issue> {
    if cancel.is_cancelled() {
        return Err(cancelled_issue());
    }
    if timeout.is_zero() {
        return Err(over_budget_issue(timeout));
    }
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "the media-session deadline is out of range",
        ));
    };
    let slot = reserve_worker_until(deadline, cancel)?;
    let (tx, rx) = mpsc::sync_channel(1);
    let worker_cancel = cancel.clone();
    std::thread::Builder::new()
        .name("media-sessions".into())
        .spawn(move || {
            let _slot = slot;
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

    let mut issues = Vec::new();
    let sessions = manager
        .GetSessions()
        .map_err(|error| winrt_issue("listing media sessions", error))?;
    let count = sessions
        .Size()
        .map_err(|error| winrt_issue("counting media sessions", error))?;
    let truncated = count > MAX_SESSIONS as u32;
    if truncated {
        issues.push(Issue::new(
            IssueKind::Downgraded,
            format!("more than {MAX_SESSIONS} media sessions; the list was truncated"),
        ));
    }
    let limit = count.min(MAX_SESSIONS as u32);
    let mut objects = Vec::with_capacity(limit as usize);
    let mut raw_sessions = Vec::with_capacity(limit as usize);
    for index in 0..limit {
        if cancel.is_cancelled() {
            return Err(cancelled_issue());
        }
        match sessions.GetAt(index) {
            Ok(session) => {
                let raw = read_session(&session, cancel)?;
                objects.push(session);
                raw_sessions.push(raw);
            }
            Err(error) => issues.push(winrt_issue("reading a media session", error)),
        }
    }

    // Reuse the listed session when SMTC's current session is one of them. Equality is COM
    // identity, not field equality, so this neither re-reads the properties nor merges two
    // different sessions that happen to share a title.
    let current = match manager.GetCurrentSession() {
        Ok(session) => match objects.iter().position(|listed| listed == &session) {
            Some(index) => Some(index),
            None => {
                let raw = read_session(&session, cancel)?;
                if raw_sessions.len() >= MAX_SESSIONS {
                    raw_sessions.pop();
                    if !truncated {
                        issues.push(Issue::new(
                            IssueKind::Downgraded,
                            format!(
                                "more than {MAX_SESSIONS} media sessions; the list was truncated"
                            ),
                        ));
                    }
                }
                raw_sessions.push(raw);
                Some(raw_sessions.len() - 1)
            }
        },
        // A null WinRT interface arrives as an empty `S_OK` error (and some projections use
        // E_POINTER); that is an empty result, not a failure. Any other error is real.
        Err(error) if error.code() == S_OK || error.code() == E_POINTER => None,
        Err(error) => {
            issues.push(winrt_issue("reading the current media session", error));
            None
        }
    };

    let now = SystemTime::now();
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
            hstring(properties.Title(), "reading the media title", &mut issues),
            hstring(properties.Artist(), "reading the media artist", &mut issues),
            hstring(
                properties.AlbumTitle(),
                "reading the media album",
                &mut issues,
            ),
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
            start = match timeline.StartTime() {
                Ok(value) => time_span(value),
                Err(error) => {
                    issues.push(winrt_issue("reading the timeline start", error));
                    None
                }
            };
            end = match timeline.EndTime() {
                Ok(value) => time_span(value),
                Err(error) => {
                    issues.push(winrt_issue("reading the timeline end", error));
                    None
                }
            };
            position = match timeline.Position() {
                Ok(value) => time_span(value),
                Err(error) => {
                    issues.push(winrt_issue("reading the timeline position", error));
                    None
                }
            };
            last_updated = match timeline.LastUpdatedTime() {
                Ok(value) => date_time(value),
                Err(error) => {
                    issues.push(winrt_issue("reading the timeline update time", error));
                    None
                }
            };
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

fn hstring(
    value: windows::core::Result<windows::core::HSTRING>,
    operation: &str,
    issues: &mut Vec<Issue>,
) -> Option<String> {
    match value {
        Ok(value) => Some(value.to_string_lossy()),
        Err(error) => {
            issues.push(winrt_issue(operation, error));
            None
        }
    }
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
    fn a_full_reader_pool_waits_and_wakes_on_a_freed_slot() {
        let mut slots: Vec<_> = (0..MAX_IN_FLIGHT_READS)
            .map(|_| reserve_worker().expect("a free worker slot"))
            .collect();
        assert!(
            reserve_worker().is_none(),
            "the cap must reject a new worker"
        );
        let issue = match reserve_worker_until(
            Instant::now() + Duration::from_millis(10),
            &Cancel::default(),
        ) {
            Ok(_) => panic!("a full pool cannot hand out a slot before its deadline"),
            Err(issue) => issue,
        };
        assert_eq!(issue.kind, IssueKind::OverBudget);
        assert!(issue.message.contains("busy"), "{issue:?}");

        let waiter = std::thread::spawn(|| {
            reserve_worker_until(Instant::now() + Duration::from_secs(5), &Cancel::default())
                .is_ok()
        });
        std::thread::sleep(Duration::from_millis(20));
        drop(slots.pop());
        assert!(
            waiter.join().expect("the waiting thread"),
            "a freed slot must wake the waiter"
        );

        drop(slots);
        assert!(
            reserve_worker().is_some(),
            "a finished worker frees its slot"
        );
    }

    #[test]
    fn an_out_of_range_deadline_is_an_issue_not_a_panic() {
        match read_sessions(Duration::MAX, &Cancel::default()) {
            Ok(_) => panic!("an out-of-range deadline cannot finish a read"),
            Err(issue) => assert_eq!(issue.kind, IssueKind::OverBudget),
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
        assert!(sessions.issues.is_empty(), "{:?}", sessions.issues);
        for session in &sessions.sessions {
            assert!(!session.app_id.is_empty());
            if let Some(position) = &session.position {
                assert!(position.seconds.is_finite() && position.seconds >= 0.0);
            }
        }
    }
}
