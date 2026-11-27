//! The event track (ADR-0003): focus changes, clicks with their AX element, and scrolls of the
//! last ~10 min. Selection and URL changes come later (#100). Tweakie's own windows never appear:
//! the loop skips focus on Tweakie and drops input while Tweakie is frontmost.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use contracts::{AttentionEvent, AttentionEventKind};

/// A hard cap on top of the time window, so a click storm cannot grow the track without bound.
const MAX_EVENTS: usize = 2_000;

/// A run of scrolls has settled once this passes with no scroll.
const SETTLE: Duration = Duration::from_secs(1);

/// The last focus seen, to emit a change only when it differs.
#[derive(Debug)]
struct FocusState {
    app: Option<String>,
    window_title: Option<String>,
    display: Option<u64>,
    /// When the window moved to `display`.
    display_since: Option<SystemTime>,
}

#[derive(Debug)]
pub(crate) struct EventTrack {
    keep: Duration,
    events: VecDeque<AttentionEvent>,
    focus: Option<FocusState>,
}

impl EventTrack {
    pub(crate) fn new(keep: Duration) -> Self {
        Self {
            keep,
            events: VecDeque::new(),
            focus: None,
        }
    }

    /// Re-arms the retention window and drops what the new window excludes. The settings page
    /// derives it from the judging interval (spec §5.1), so a longer interval must grow the ring
    /// without a restart; a shorter one must not keep stale events past its promise.
    pub(crate) fn set_keep(&mut self, keep: Duration, now: SystemTime) {
        self.keep = keep;
        self.prune(now);
    }

    pub(crate) fn push(&mut self, at: SystemTime, kind: AttentionEventKind) {
        self.events.push_back(AttentionEvent { at, kind });
        while self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
    }

    /// Records a focus change when `app` or `window_title` differ from the last ones seen. In the
    /// same app, a title that reads empty on either side is a failed AX read, not a switch: an
    /// empty read is ignored, and a title that reads again after one only fills it in. `display`
    /// is the focused window's display when this poll ran; moving a window between displays is not
    /// a focus change.
    pub(crate) fn focus(
        &mut self,
        at: SystemTime,
        app: Option<String>,
        window_title: Option<String>,
        display: Option<u64>,
    ) -> bool {
        if let Some(last) = &mut self.focus {
            let same_app = last.app == app;
            let same_window = match (&last.window_title, &window_title) {
                (Some(last), Some(now)) => last == now,
                _ => true,
            };
            if same_app && same_window {
                let title_filled = window_title.is_some() && last.window_title.is_none();
                let display_changed = display.is_some() && display != last.display;
                if title_filled {
                    last.window_title = window_title.clone();
                }
                if display_changed {
                    last.display = display;
                    last.display_since = Some(at);
                }
                if (title_filled || display_changed)
                    && let Some(AttentionEventKind::FocusChanged {
                        display: event_display,
                        display_since: event_display_since,
                        window_title: event_title,
                        ..
                    }) = self
                        .events
                        .iter_mut()
                        .rev()
                        .map(|e| &mut e.kind)
                        .find(|k| matches!(k, AttentionEventKind::FocusChanged { .. }))
                {
                    if title_filled {
                        *event_title = window_title;
                    }
                    if display_changed {
                        *event_display = display;
                        *event_display_since = Some(at);
                    }
                }
                return false;
            }
        }
        let display_since = Some(at);
        self.focus = Some(FocusState {
            app: app.clone(),
            window_title: window_title.clone(),
            display,
            display_since,
        });
        self.push(
            at,
            AttentionEventKind::FocusChanged {
                display,
                display_since,
                app,
                window_title,
            },
        );
        true
    }

    /// The retention window the track promises, for readers that need the ring's oldest
    /// instant rather than its oldest entry (`Recorder::ring_since`).
    pub(crate) fn keep(&self) -> Duration {
        self.keep
    }

    pub(crate) fn prune(&mut self, now: SystemTime) {
        if let Some(cutoff) = now.checked_sub(self.keep) {
            while self.events.front().is_some_and(|e| e.at < cutoff) {
                self.events.pop_front();
            }
        }
    }

    pub(crate) fn since(&self, cutoff: SystemTime) -> Vec<AttentionEvent> {
        self.events
            .iter()
            .filter(|e| e.at >= cutoff)
            .cloned()
            .collect()
    }

    /// The newest event's time, or `None` when the track is empty. The Probe's sampler uses it
    /// to tell whether the page has been still since its last read: any focus, click or scroll
    /// after that read means a new stillness has to settle first. The ring is ordered by push,
    /// and an input event can be reported after a focus event with a later time (the click's
    /// element lookup finishes after the fact), so this is the maximum time, not the last one
    /// pushed.
    pub(crate) fn last_at(&self) -> Option<SystemTime> {
        self.events.iter().map(|event| event.at).max()
    }

    /// The moments frames are tied to (`frames.rs`): every focus change and click, and each
    /// run of scrolls once it has settled, `SETTLE` after its last scroll with no scroll, focus
    /// change or click in between, up to `now`.
    pub(crate) fn moments(&self, now: SystemTime) -> Vec<SystemTime> {
        let mut out = Vec::new();
        let mut scrolls = Vec::new();
        for e in &self.events {
            match e.kind {
                AttentionEventKind::FocusChanged { .. } | AttentionEventKind::Click { .. } => {
                    out.push(e.at)
                }
                AttentionEventKind::Scroll { .. } => scrolls.push(e.at),
                _ => {}
            }
        }
        scrolls.sort();
        let mut others = out.clone();
        others.sort();
        for (i, at) in scrolls.iter().enumerate() {
            let settled = *at + SETTLE;
            let next = scrolls.get(i + 1);
            // A switch or click inside the second ends the run there and ties its own frame;
            // the frame at the settle moment could already show the next window.
            let first_after = others.get(others.partition_point(|o| o <= at));
            if settled <= now
                && next.is_none_or(|n| *n > settled)
                && first_after.is_none_or(|o| *o > settled)
            {
                out.push(settled);
            }
        }
        out
    }

    /// Drops the clicks and scrolls stamped after `t`, keeping focus changes.
    pub(crate) fn drop_input_after(&mut self, t: SystemTime) {
        self.events.retain(|e| {
            e.at <= t
                || !matches!(
                    e.kind,
                    AttentionEventKind::Click { .. } | AttentionEventKind::Scroll { .. }
                )
        });
    }

    /// Forgets everything, including the last focus, so the next one is recorded again.
    pub(crate) fn clear(&mut self) {
        self.events.clear();
        self.focus = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn focus_is_recorded_only_when_it_changes() {
        let mut track = EventTrack::new(Duration::from_secs(600));
        assert!(track.focus(t(1), Some("Safari".into()), Some("Paper".into()), None));
        assert!(!track.focus(t(2), Some("Safari".into()), Some("Paper".into()), None));
        assert!(track.focus(t(3), Some("Safari".into()), Some("Docs".into()), None));
        assert!(track.focus(t(4), Some("Preview".into()), None, None));
        assert_eq!(track.since(t(0)).len(), 3);
    }

    #[test]
    fn an_empty_title_in_the_same_app_is_not_a_switch() {
        let mut track = EventTrack::new(Duration::from_secs(600));
        assert!(track.focus(t(1), Some("Claude".into()), Some("Claude".into()), None));
        assert!(
            !track.focus(t(2), Some("Claude".into()), None, None),
            "AX read failed"
        );
        assert!(!track.focus(t(3), Some("Claude".into()), Some("Claude".into()), None));
        // The other direction: the first read after a switch is empty, the next one is not.
        assert!(track.focus(t(5), Some("Xcode".into()), None, None));
        assert!(
            !track.focus(t(6), Some("Xcode".into()), Some("main.rs".into()), None),
            "a title that reads again is the same window"
        );
        let last = track.since(t(0)).pop().expect("the switch to Xcode");
        assert_eq!(
            last.kind,
            AttentionEventKind::FocusChanged {
                display: None,
                display_since: Some(t(5)),
                app: Some("Xcode".into()),
                window_title: Some("main.rs".into()),
            },
            "the recorded switch gets the title once it reads"
        );
        assert!(!track.focus(t(7), Some("Xcode".into()), Some("main.rs".into()), None));
        assert!(track.focus(t(8), Some("Xcode".into()), Some("lib.rs".into()), None));
        assert!(
            track.focus(t(4), Some("Finder".into()), None, None),
            "another app counts"
        );
    }

    #[test]
    fn a_window_moved_between_displays_updates_its_focus_event() {
        let mut track = EventTrack::new(Duration::from_secs(600));
        assert!(track.focus(t(1), Some("Safari".into()), Some("Paper".into()), Some(1)));
        assert!(
            !track.focus(t(2), Some("Safari".into()), Some("Paper".into()), Some(2)),
            "moving a window is not a focus change"
        );
        let last = track.since(t(0)).pop().expect("the focus event");
        assert_eq!(
            last.kind,
            AttentionEventKind::FocusChanged {
                display: Some(2),
                display_since: Some(t(2)),
                app: Some("Safari".into()),
                window_title: Some("Paper".into()),
            }
        );
    }

    #[test]
    fn old_events_age_out_and_clear_resets_focus() {
        let mut track = EventTrack::new(Duration::from_secs(600));
        track.focus(t(1), Some("Safari".into()), None, None);
        track.push(t(700), AttentionEventKind::Scroll { display: 1 });
        track.prune(t(700));
        assert_eq!(
            track.since(t(0)).len(),
            1,
            "the focus change is older than 10 min"
        );
        track.clear();
        assert!(track.focus(t(701), Some("Safari".into()), None, None));
    }

    #[test]
    fn moments_are_focus_clicks_and_settled_scrolls() {
        let ms = |ms: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        let mut track = EventTrack::new(Duration::from_secs(600));
        track.focus(ms(1_000), Some("Safari".into()), None, None);
        // A run of scrolls 400 ms apart settles 1 s after its last one.
        for at in [2_000, 2_400, 2_800] {
            track.push(ms(at), AttentionEventKind::Scroll { display: 1 });
        }
        track.push(
            ms(5_000),
            AttentionEventKind::Click {
                display: 1,
                x: 0.0,
                y: 0.0,
                element: None,
            },
        );
        track.push(ms(5_000), AttentionEventKind::SelectionChanged);
        // Still scrolling at `now`: not settled yet.
        track.push(ms(5_600), AttentionEventKind::Scroll { display: 1 });
        let mut moments = track.moments(ms(6_000));
        moments.sort();
        assert_eq!(moments, [ms(1_000), ms(3_800), ms(5_000)]);
        assert!(track.moments(ms(6_600)).contains(&ms(6_600)), "now it has");
    }

    #[test]
    fn a_scroll_run_cut_short_by_a_switch_or_click_does_not_settle() {
        let ms = |ms: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        let mut track = EventTrack::new(Duration::from_secs(600));
        track.push(ms(1_000), AttentionEventKind::Scroll { display: 1 });
        // The user leaves within the second: the frame at 2 s would show the next window, and
        // the switch already ties the screen they left.
        track.focus(ms(1_500), Some("TextEdit".into()), None, None);
        track.push(ms(5_000), AttentionEventKind::Scroll { display: 1 });
        track.push(
            ms(5_800),
            AttentionEventKind::Click {
                display: 1,
                x: 0.0,
                y: 0.0,
                element: None,
            },
        );
        let mut moments = track.moments(ms(10_000));
        moments.sort();
        assert_eq!(moments, [ms(1_500), ms(5_800)]);
    }

    #[test]
    fn the_track_is_capped() {
        let mut track = EventTrack::new(Duration::from_secs(600));
        for i in 0..(MAX_EVENTS as u64 + 10) {
            track.push(t(i / 100), AttentionEventKind::Scroll { display: 1 });
        }
        assert_eq!(track.since(t(0)).len(), MAX_EVENTS);
    }

    #[test]
    fn last_at_is_the_newest_time_not_the_last_pushed() {
        let mut track = EventTrack::new(Duration::from_secs(600));
        track.focus(t(9), Some("Safari".into()), Some("Paper".into()), None);
        // The click's element lookup finishes after the focus change was pushed: the track now
        // ends with an older moment, but the page has been still since the newer one.
        track.push(
            t(8),
            AttentionEventKind::Click {
                display: 1,
                x: 0.0,
                y: 0.0,
                element: None,
            },
        );
        assert_eq!(
            track.last_at(),
            Some(t(9)),
            "the sampler waits for the newest moment, not the newest push"
        );
        track.clear();
        assert_eq!(track.last_at(), None);
    }
}
