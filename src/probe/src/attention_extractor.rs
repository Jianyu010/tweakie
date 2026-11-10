//! Attention extraction (#194): turns a recorder event feed into candidate triggers, using the
//! `contracts::ProbeTrigger` vocabulary so a candidate and a `Rules (Data)` activation row always
//! mean the same thing. Detection only: admission, debounce across requests, deadlines and leases
//! are the Connector's job. Pure over an injected `now` — no sleeps.

use std::time::{Duration, SystemTime};

use contracts::{AttentionClip, AttentionEventKind, ProbeTrigger};
use rules::DebounceRules;

/// A video-player control the recorder reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoAction {
    Pause,
    Seek,
    Repeat,
}

/// One event on the extractor's feed. The recorder reports focus, selection, click, scroll and
/// URL events today; the video-control and error-dialog variants arrive over the same feed when
/// the driver learns to report them, so this extraction does not change when they do.
#[derive(Debug, Clone, PartialEq)]
pub enum ExtractorEvent {
    FocusChanged { at: SystemTime, app: Option<String> },
    SelectionChanged { at: SystemTime },
    UrlChanged { at: SystemTime, url: String },
    TypingStarted { at: SystemTime },
    VideoControl { at: SystemTime, action: VideoAction },
    ErrorDialog { at: SystemTime, app: Option<String> },
}

impl ExtractorEvent {
    pub fn at(&self) -> SystemTime {
        match self {
            ExtractorEvent::FocusChanged { at, .. }
            | ExtractorEvent::SelectionChanged { at }
            | ExtractorEvent::UrlChanged { at, .. }
            | ExtractorEvent::TypingStarted { at }
            | ExtractorEvent::VideoControl { at, .. }
            | ExtractorEvent::ErrorDialog { at, .. } => *at,
        }
    }
}

/// The recorder events the extractor cares about, mapped from a clip's track. Clicks and scrolls
/// carry no trigger of their own; they still bound a pending selection's stability through
/// [`ExtractorEvent::FocusChanged`]-like interruptions — only the kinds with trigger meaning are
/// kept.
pub fn from_clip(clip: &AttentionClip) -> Vec<ExtractorEvent> {
    clip.events
        .iter()
        .filter_map(|event| match &event.kind {
            AttentionEventKind::FocusChanged { app, .. } => Some(ExtractorEvent::FocusChanged {
                at: event.at,
                app: app.clone(),
            }),
            AttentionEventKind::SelectionChanged => {
                Some(ExtractorEvent::SelectionChanged { at: event.at })
            }
            AttentionEventKind::UrlChanged { url } => Some(ExtractorEvent::UrlChanged {
                at: event.at,
                url: url.clone(),
            }),
            AttentionEventKind::Click { .. } | AttentionEventKind::Scroll { .. } => None,
        })
        .collect()
}

/// A trigger the feed earned. `occurred_at` is when the underlying user action happened, from
/// the recorder clock — what an `ObserveRequest::occurred_at` carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub trigger: ProbeTrigger,
    pub occurred_at: SystemTime,
}

/// Scan one feed (any order; sorted internally) and emit the candidates it earned at `now`.
///
/// * A selection that held still through `selection_stable_ms` with no focus change, video
///   control or error dialog after it earns `SelectionStable`. A focus change after the last
///   selection means the selection did not hold in one place: no candidate.
/// * Each video control earns `VideoPauseOrSeek`, collapsing bursts inside
///   `video_event_quiet_ms` to the first event of the burst.
/// * Each error dialog earns `ErrorDialog`, collapsing inside `error_dialog_quiet_ms`.
/// * Each typing start earns `TypingStart`, collapsing inside `typing_start_quiet_ms`.
pub fn extract(
    events: &[ExtractorEvent],
    rules: &DebounceRules,
    now: SystemTime,
) -> Vec<Candidate> {
    let mut sorted: Vec<&ExtractorEvent> = events.iter().collect();
    sorted.sort_by_key(|event| event.at());

    let mut candidates = Vec::new();
    let mut last_video: Option<SystemTime> = None;
    let mut last_dialog: Option<SystemTime> = None;
    let mut last_typing: Option<SystemTime> = None;
    let mut last_selection: Option<SystemTime> = None;
    let mut selection_interrupted_at: Option<SystemTime> = None;

    for event in &sorted {
        match event {
            ExtractorEvent::FocusChanged { at, .. }
            | ExtractorEvent::VideoControl { at, .. }
            | ExtractorEvent::ErrorDialog { at, .. }
                if last_selection.is_some_and(|selected| *at > selected) =>
            {
                selection_interrupted_at = Some(*at);
            }
            _ => {}
        }
        match event {
            ExtractorEvent::SelectionChanged { at } => {
                last_selection = Some(*at);
                selection_interrupted_at = None;
            }
            ExtractorEvent::TypingStarted { at } => {
                let quiet = Duration::from_millis(rules.typing_start_quiet_ms);
                let outside = last_typing
                    .is_none_or(|last| at.duration_since(last).unwrap_or_default() >= quiet);
                if outside {
                    last_typing = Some(*at);
                    candidates.push(Candidate {
                        trigger: ProbeTrigger::TypingStart,
                        occurred_at: *at,
                    });
                }
            }
            ExtractorEvent::VideoControl { at, .. } => {
                let quiet = Duration::from_millis(rules.video_event_quiet_ms);
                let outside = last_video
                    .is_none_or(|last| at.duration_since(last).unwrap_or_default() >= quiet);
                if outside {
                    last_video = Some(*at);
                    candidates.push(Candidate {
                        trigger: ProbeTrigger::VideoPauseOrSeek,
                        occurred_at: *at,
                    });
                }
            }
            ExtractorEvent::ErrorDialog { at, .. } => {
                let quiet = Duration::from_millis(rules.error_dialog_quiet_ms);
                let outside = last_dialog
                    .is_none_or(|last| at.duration_since(last).unwrap_or_default() >= quiet);
                if outside {
                    last_dialog = Some(*at);
                    candidates.push(Candidate {
                        trigger: ProbeTrigger::ErrorDialog,
                        occurred_at: *at,
                    });
                }
            }
            ExtractorEvent::FocusChanged { .. } | ExtractorEvent::UrlChanged { .. } => {}
        }
    }

    // The selection must have become stable before `now` and survived to it: no interruption
    // after it, and the full stable window fits between the change and `now`.
    if let Some(selected_at) = last_selection {
        let stable_by = selected_at + Duration::from_millis(rules.selection_stable_ms);
        let uninterrupted = selection_interrupted_at.is_none();
        if uninterrupted && now >= stable_by {
            candidates.push(Candidate {
                trigger: ProbeTrigger::SelectionStable,
                occurred_at: selected_at,
            });
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn t(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    fn triggers(candidates: &[Candidate]) -> Vec<ProbeTrigger> {
        candidates.iter().map(|c| c.trigger).collect()
    }

    #[test]
    fn a_selection_stable_for_the_window_is_a_candidate() {
        let events = vec![ExtractorEvent::SelectionChanged { at: t(1) }];
        let candidates = extract(
            &events,
            &DebounceRules::default(),
            t(1) + Duration::from_millis(1500),
        );
        assert_eq!(triggers(&candidates), vec![ProbeTrigger::SelectionStable]);
        assert_eq!(candidates[0].occurred_at, t(1));
    }

    #[test]
    fn a_selection_still_moving_is_not_yet_a_candidate() {
        let events = vec![ExtractorEvent::SelectionChanged { at: t(1) }];
        let candidates = extract(
            &events,
            &DebounceRules::default(),
            t(1) + Duration::from_millis(1400),
        );
        assert!(candidates.is_empty(), "{candidates:?}");
    }

    #[test]
    fn a_focus_change_after_the_selection_resets_its_stability() {
        let events = vec![
            ExtractorEvent::SelectionChanged { at: t(1) },
            ExtractorEvent::FocusChanged {
                at: t(2),
                app: Some("Editor".into()),
            },
        ];
        // The selection at t(1) was interrupted at t(2): even well past the stable window,
        // no SelectionStable candidate.
        let candidates = extract(&events, &DebounceRules::default(), t(10));
        assert!(candidates.is_empty(), "{candidates:?}");
    }

    #[test]
    fn a_video_pause_burst_collapses_to_the_first_event() {
        let events = vec![
            ExtractorEvent::VideoControl {
                at: t(1),
                action: VideoAction::Pause,
            },
            ExtractorEvent::VideoControl {
                at: t(1) + Duration::from_millis(100),
                action: VideoAction::Seek,
            },
            ExtractorEvent::VideoControl {
                at: t(1) + Duration::from_millis(600),
                action: VideoAction::Repeat,
            },
        ];
        let candidates = extract(&events, &DebounceRules::default(), t(2));
        assert_eq!(
            triggers(&candidates),
            vec![ProbeTrigger::VideoPauseOrSeek; 2]
        );
        assert_eq!(candidates[0].occurred_at, t(1));
        assert_eq!(candidates[1].occurred_at, t(1) + Duration::from_millis(600));
    }

    #[test]
    fn error_dialogs_are_candidates_with_their_own_quiet_window() {
        let events = vec![
            ExtractorEvent::ErrorDialog {
                at: t(1),
                app: Some("Build".into()),
            },
            ExtractorEvent::ErrorDialog {
                at: t(2),
                app: Some("Build".into()),
            },
            ExtractorEvent::ErrorDialog {
                at: t(5),
                app: None,
            },
        ];
        let candidates = extract(&events, &DebounceRules::default(), t(6));
        assert_eq!(triggers(&candidates), vec![ProbeTrigger::ErrorDialog; 2]);
        assert_eq!(candidates[0].occurred_at, t(1));
        assert_eq!(candidates[1].occurred_at, t(5));
    }

    #[test]
    fn typing_starts_collapse_inside_the_quiet_window() {
        let events = vec![
            ExtractorEvent::TypingStarted { at: t(1) },
            ExtractorEvent::TypingStarted {
                at: t(1) + Duration::from_millis(500),
            },
            ExtractorEvent::TypingStarted { at: t(4) },
        ];
        let candidates = extract(&events, &DebounceRules::default(), t(5));
        assert_eq!(triggers(&candidates), vec![ProbeTrigger::TypingStart; 2]);
    }

    #[test]
    fn a_clip_maps_to_extractor_events() {
        use contracts::AttentionEvent;
        let clip = AttentionClip {
            events: vec![
                AttentionEvent {
                    at: t(1),
                    kind: AttentionEventKind::FocusChanged {
                        display: None,
                        display_since: None,
                        app: Some("Editor".into()),
                        window_title: None,
                    },
                },
                AttentionEvent {
                    at: t(2),
                    kind: AttentionEventKind::SelectionChanged,
                },
                AttentionEvent {
                    at: t(3),
                    kind: AttentionEventKind::UrlChanged {
                        url: "https://example.test".into(),
                    },
                },
            ],
            ..Default::default()
        };
        let mapped = from_clip(&clip);
        assert_eq!(mapped.len(), 3);
        assert!(matches!(mapped[0], ExtractorEvent::FocusChanged { .. }));
        assert!(matches!(mapped[1], ExtractorEvent::SelectionChanged { .. }));
        assert!(matches!(mapped[2], ExtractorEvent::UrlChanged { .. }));
    }
}
