//! Attention (spec §3): the clip's screen history → the frames the agent should see. v0 is code
//! only (#139): the event track is segmented into window visits, and the screens of the visits
//! the user dwelled on leave the buffer — not just the one before each of the last two switches.
//! A vision-model resolver for an ambiguous "this" comes later; the step stays read-only over
//! the clip.

use std::cmp::Reverse;
use std::time::{Duration, SystemTime};

use contracts::{AttentionClip, AttentionEvent, AttentionEventKind, Frame};

/// At most this many screens leave the buffer for one ask (#139).
pub const MAX_FRAMES: usize = 6;

/// One completed visit to a window: from when focus reached it to the next focus change. The
/// final visit — the window still in front when the user asked — is not here: the packet's own
/// screenshot already shows it.
pub struct Visit {
    /// The visited window, when the driver could name it.
    pub app: Option<String>,
    pub window_title: Option<String>,
    /// The display the window was on; `None` when the driver could not tell.
    pub display: Option<u64>,
    /// How long the window was in front. `None` for a pre-track visit: the track does not say
    /// when that window was reached.
    pub dwell: Option<Duration>,
    /// The app focus went to when the visit ended, when known.
    pub switched_to: Option<String>,
    /// When the visit ended: the next focus change.
    pub ended_at: SystemTime,
    /// The visit before the track's first focus change. Its window is unknown because the track
    /// never saw it — not because the driver could not name a window the track did see.
    pub implicit: bool,
    /// The screen to show for this visit: its newest frame on its display within its bounds,
    /// never predating a mid-visit move of the window to that display. A visit with no such
    /// frame — an unplugged display, or a visit shorter than a frame interval — is not
    /// returned at all.
    pub frame: Frame,
}

/// The clip's completed window visits with their screens, oldest first, at most [`MAX_FRAMES`].
/// The screens the user dwelled on win over the recent ones. A visit with no usable screen is
/// dropped before the ranking, so it never wastes a slot.
pub fn visits(clip: &AttentionClip) -> Vec<Visit> {
    // Events after the hotkey are not what the user was looking at when they asked; the track
    // stops there.
    let hotkey_at = clip.hotkey_at;
    let switches: Vec<&AttentionEvent> = clip
        .events
        .iter()
        .filter(|e| {
            matches!(e.kind, AttentionEventKind::FocusChanged { .. })
                && hotkey_at.is_none_or(|h| e.at <= h)
        })
        .collect();
    if switches.is_empty() {
        return Vec::new();
    }

    // Implicit visit first: whatever was in front before the track's first focus change. Its
    // start is unknown, so its dwell is None and its screen may be any stored frame however old.
    let mut raw: Vec<Raw> = vec![Raw {
        app: None,
        window_title: None,
        display: None,
        display_since: None,
        start: SystemTime::UNIX_EPOCH,
        ended_at: switches[0].at,
        switched_to: visit_app(switches[0]),
        implicit: true,
    }];
    for (n, &switch) in switches.iter().enumerate() {
        // The visit the switch starts is final when no switch follows it: that window is what
        // the packet's screenshot shows.
        let Some(next) = switches.get(n + 1) else {
            break;
        };
        if let AttentionEventKind::FocusChanged {
            display,
            display_since,
            app,
            window_title,
        } = &switch.kind
        {
            raw.push(Raw {
                app: app.clone(),
                window_title: window_title.clone(),
                display: *display,
                display_since: *display_since,
                start: switch.at,
                ended_at: next.at,
                switched_to: visit_app(next),
                implicit: false,
            });
        }
    }

    // The displays in play, in id order. The attached list is preferred: old events can name a
    // monitor that was unplugged since. Empty when the driver cannot list them, so the frames
    // and events have to say.
    let mut ids: Vec<u64> = clip.displays.clone();
    if ids.is_empty() {
        ids.extend(clip.frames.iter().map(|f| f.display));
        for event in &clip.events {
            match &event.kind {
                AttentionEventKind::FocusChanged {
                    display: Some(display),
                    ..
                } => ids.push(*display),
                AttentionEventKind::Click { display, .. } => ids.push(*display),
                AttentionEventKind::Scroll { display } => ids.push(*display),
                _ => {}
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();

    // Newest visit first, so a frame two visits could claim belongs to the later one. A visit
    // with no usable screen is dropped here, before the ranking, so it never wastes a cap slot.
    // The used key carries the display: one tick's captures share a timestamp across displays.
    raw.sort_by_key(|r| Reverse(r.start));
    let mut used: Vec<(u64, SystemTime)> = Vec::new();
    let mut picked: Vec<(Raw, &Frame)> = Vec::new();
    for r in raw {
        let Some(frame) = r.screen(clip, &ids) else {
            continue;
        };
        if used.contains(&(frame.display, frame.at)) {
            continue;
        }
        used.push((frame.display, frame.at));
        picked.push((r, frame));
    }

    // The dwelled-on visits win, newest first among equal dwells; at most MAX_FRAMES leave.
    picked.sort_by_key(|(r, _)| (Reverse(r.dwell()), Reverse(r.start)));
    picked.truncate(MAX_FRAMES);
    // Output oldest first. Only now are the surviving screens cloned out of the clip.
    picked.sort_by_key(|(r, _)| r.start);
    picked
        .into_iter()
        .map(|(r, frame)| {
            let dwell = r.dwell();
            Visit {
                app: r.app,
                window_title: r.window_title,
                display: r.display,
                dwell,
                switched_to: r.switched_to,
                ended_at: r.ended_at,
                implicit: r.implicit,
                frame: frame.clone(),
            }
        })
        .collect()
}

/// A visit before its screen is chosen.
struct Raw {
    app: Option<String>,
    window_title: Option<String>,
    display: Option<u64>,
    display_since: Option<SystemTime>,
    start: SystemTime,
    ended_at: SystemTime,
    switched_to: Option<String>,
    implicit: bool,
}

impl Raw {
    fn dwell(&self) -> Option<Duration> {
        (self.start != SystemTime::UNIX_EPOCH)
            .then(|| self.ended_at.duration_since(self.start).ok())?
    }

    /// The visit's screen: the newest frame of its display between its bounds. A visit whose
    /// display is unknown has a screen only when a single display is in play — then that
    /// display is the only place the window can have been.
    fn screen<'a>(&self, clip: &'a AttentionClip, ids: &[u64]) -> Option<&'a Frame> {
        let display = self.display.or_else(|| (ids.len() == 1).then(|| ids[0]))?;
        clip.frames
            .iter()
            .filter(|f| {
                f.display == display
                    && f.at < self.ended_at
                    && f.at >= self.start
                    && self.display_since.is_none_or(|moved_at| f.at >= moved_at)
            })
            .max_by_key(|f| f.at)
    }
}

fn visit_app(event: &AttentionEvent) -> Option<String> {
    match &event.kind {
        AttentionEventKind::FocusChanged { app, .. } => app.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::FrameTier;

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    fn focus(at: u64, app: &str) -> AttentionEvent {
        AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::FocusChanged {
                display: None,
                display_since: Some(t(at)),
                app: Some(app.into()),
                window_title: None,
            },
        }
    }

    fn focus_on(at: u64, display: u64, app: &str) -> AttentionEvent {
        AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::FocusChanged {
                display: Some(display),
                display_since: Some(t(at)),
                app: Some(app.into()),
                window_title: None,
            },
        }
    }

    fn frame(at: u64, byte: u8) -> Frame {
        Frame {
            at: t(at),
            display: 1,
            tier: FrameTier::Dense,
            jpeg: vec![byte],
            width: 1512,
            height: 982,
            cursor_crop: None,
        }
    }

    fn names(visits: &[Visit]) -> Vec<Option<&str>> {
        visits.iter().map(|v| v.app.as_deref()).collect()
    }

    #[test]
    fn every_completed_visit_gets_its_screen_oldest_first() {
        let clip = AttentionClip {
            hotkey_at: Some(t(20)),
            events: vec![focus(0, "A"), focus(5, "B"), focus(10, "C"), focus(15, "D")],
            frames: vec![frame(1, 1), frame(6, 2), frame(11, 3), frame(16, 4)],
            ..Default::default()
        };
        let visits = visits(&clip);
        assert_eq!(
            names(&visits),
            [Some("A"), Some("B"), Some("C")],
            "the final visit (D) is the packet's screenshot"
        );
        let screens: Vec<u8> = visits.iter().map(|v| v.frame.jpeg[0]).collect();
        assert_eq!(screens, [1, 2, 3]);
        for visit in &visits {
            assert_eq!(visit.dwell, Some(Duration::from_secs(5)));
        }
    }

    #[test]
    fn the_dwelled_on_visits_win_over_the_recent_ones() {
        // Long dwells first, and a visit capped out comes back only when the cap allows.
        let mut events = vec![focus(0, "A")];
        let mut frames = vec![frame(1, 1)];
        // Six one-second visits after a 40 s one.
        for n in 1..=7u64 {
            events.push(focus(40 + n, "short"));
            frames.push(frame(40 + n, (n + 1) as u8));
        }
        let clip = AttentionClip {
            hotkey_at: Some(t(50)),
            events,
            frames,
            ..Default::default()
        };
        let visits = visits(&clip);
        assert_eq!(visits.len(), MAX_FRAMES);
        assert_eq!(
            names(&visits)[0],
            Some("A"),
            "the 40 s dwell outranks the 1 s ones"
        );
    }

    #[test]
    fn a_screen_shared_by_two_visits_goes_to_the_later_one() {
        // B and C switch within one frame interval: the only frame between their bounds shows A,
        // so only A's visit carries a screen.
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![focus(0, "A"), focus(5, "B"), focus(5, "C")],
            frames: vec![frame(2, 1)],
            ..Default::default()
        };
        let visits = visits(&clip);
        assert_eq!(names(&visits), [Some("A")]);
    }

    #[test]
    fn a_visit_without_a_frame_is_not_returned() {
        // Recording just started: the first switch has no screen before it.
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![focus(1, "A"), focus(5, "B")],
            frames: vec![frame(2, 1), frame(6, 2)],
            ..Default::default()
        };
        // A's visit (1–5 s) has the frame at 2 s; B's is final. The implicit visit (before 1 s)
        // has no frame.
        assert_eq!(names(&visits(&clip)), [Some("A")]);
    }

    #[test]
    fn an_unknown_display_gets_a_screen_only_on_a_single_display() {
        // The driver could not name displays: with one display in play the screen still shows,
        // with two it attaches nothing rather than the other monitor.
        let events = |app: &str| vec![focus(0, app), focus(5, "B")];
        let one = AttentionClip {
            hotkey_at: Some(t(10)),
            events: events("A"),
            frames: vec![frame(2, 1), frame(6, 2)],
            ..Default::default()
        };
        assert_eq!(names(&visits(&one)), [Some("A")]);

        let two = AttentionClip {
            hotkey_at: Some(t(10)),
            events: events("A"),
            frames: vec![frame_on(2, 1, 1), frame_on(6, 2, 2)],
            ..Default::default()
        };
        assert!(visits(&two).is_empty());
    }

    fn frame_on(at: u64, display: u64, byte: u8) -> Frame {
        Frame {
            display,
            ..frame(at, byte)
        }
    }

    #[test]
    fn an_empty_clip_has_no_visits() {
        assert!(visits(&AttentionClip::default()).is_empty());
    }

    #[test]
    fn a_visit_without_a_screen_never_wastes_a_cap_slot() {
        // Seven completed visits would fill the cap, and the top-ranked one (a 40 s dwell) is on
        // an unplugged display whose frames are gone. Ranking before resolving would keep it and
        // drop one visit that can show a screen; resolving first does not.
        let mut events = vec![focus_on(0, 2, "Gone")];
        let mut frames = Vec::new();
        for n in 4..=10u64 {
            events.push(focus(10 * n, "Here"));
            frames.push(frame(10 * n + 1, (n - 3) as u8));
        }
        let clip = AttentionClip {
            hotkey_at: Some(t(120)),
            events,
            frames,
            displays: vec![1],
            ..Default::default()
        };
        let visits = visits(&clip);
        assert_eq!(visits.len(), MAX_FRAMES);
        assert!(
            visits.iter().all(|v| v.app.as_deref() != Some("Gone")),
            "{:?}",
            names(&visits)
        );
        let screens: Vec<u8> = visits.iter().map(|v| v.frame.jpeg[0]).collect();
        assert_eq!(screens, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn events_after_the_hotkey_are_not_visits() {
        // A focus change raced past the hotkey (Tweakie's own panel taking focus, say): the
        // window the user asked from stays the final visit, not a completed one.
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![focus(5, "A"), focus(12, "B")],
            frames: vec![frame(6, 1), frame(13, 2)],
            ..Default::default()
        };
        // A's visit is final now; the pre-track visit has no frame before 5 s.
        assert!(visits(&clip).is_empty());
    }

    #[test]
    fn no_focus_changes_no_visits() {
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            frames: vec![frame(2, 1)],
            ..Default::default()
        };
        assert!(visits(&clip).is_empty());
    }
}
