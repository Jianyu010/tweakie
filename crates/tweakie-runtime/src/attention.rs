//! The Quick lane's stand-in for Hunter's Attention (#100) until that is built: turns the
//! Recorder's clip into what the agent reads, a short timeline of the last focus switches,
//! clicks and scrolls, and the screen from just before each of the last two switches. That is
//! the case a single screenshot misses: the user looked at one window, then clicked another
//! before asking.

use std::time::{Duration, SystemTime};

use tweakie_contracts::{
    AttentionClip, AttentionEvent, AttentionEventKind, ContextPacket, EarlierFrame,
};

/// How far back the timeline reaches.
const TIMELINE: Duration = Duration::from_secs(120);
/// At most this many timeline lines, the newest kept.
const MAX_LINES: usize = 12;
/// At most this many earlier screens.
const MAX_EARLIER: usize = 2;

/// Adds the clip's recent activity and earlier screens to `packet`, and its issues to the
/// packet's capture notes. A clip with no events or frames adds only its notes.
pub fn attach_attention(packet: &mut ContextPacket, clip: &AttentionClip) {
    for issue in &clip.issues {
        if !packet.capture_issues.contains(&issue.message) {
            packet.capture_issues.push(issue.message.clone());
        }
    }
    let now = clip.hotkey_at.unwrap_or(packet.captured_at);
    let recent: Vec<&AttentionEvent> = clip
        .events
        .iter()
        .filter(|e| now.duration_since(e.at).is_ok_and(|age| age <= TIMELINE))
        .collect();
    if !recent.is_empty() {
        let lines: Vec<String> = coalesce(&recent)
            .iter()
            .map(|(e, n)| line(now, e, *n))
            .collect();
        let start = lines.len().saturating_sub(MAX_LINES);
        packet.recent_activity = Some(lines[start..].join("\n"));
    }
    packet.earlier_frames = earlier_frames(clip, now);
}

/// Scrolls this close together are one line.
const SCROLL_RUN: Duration = Duration::from_secs(5);

/// Runs of scrolls, each within a few seconds of the last, become one line with a count.
fn coalesce<'a>(events: &[&'a AttentionEvent]) -> Vec<(&'a AttentionEvent, usize)> {
    let mut out: Vec<(&AttentionEvent, usize)> = Vec::new();
    for e in events {
        match out.last_mut() {
            Some((last, n))
                if matches!(last.kind, AttentionEventKind::Scroll)
                    && matches!(e.kind, AttentionEventKind::Scroll)
                    && e.at
                        .duration_since(last.at)
                        .is_ok_and(|gap| gap <= SCROLL_RUN) =>
            {
                *last = e;
                *n += 1;
            }
            _ => out.push((e, 1)),
        }
    }
    out
}

fn line(now: SystemTime, event: &AttentionEvent, count: usize) -> String {
    let what = match &event.kind {
        AttentionEventKind::FocusChanged { app, window_title } => {
            format!("switched to {}", window_name(app, window_title))
        }
        AttentionEventKind::Click { x, y, element } => {
            let on = element
                .as_deref()
                .map(|e| format!(" on {e}"))
                .unwrap_or_default();
            format!(
                "clicked at {:.0}% from left, {:.0}% from top{on}",
                x * 100.0,
                y * 100.0
            )
        }
        AttentionEventKind::Scroll if count > 1 => format!("scrolled ({count}×)"),
        AttentionEventKind::Scroll => "scrolled".into(),
        AttentionEventKind::SelectionChanged => "changed the selection".into(),
        AttentionEventKind::UrlChanged { url } => format!("went to {url}"),
    };
    format!("{} ago: {what}", ago(now, event.at))
}

fn window_name(app: &Option<String>, title: &Option<String>) -> String {
    match (app.as_deref(), title.as_deref().filter(|t| !t.is_empty())) {
        (Some(a), Some(t)) => format!("{a} — \"{t}\""),
        (Some(a), None) => a.to_owned(),
        (None, Some(t)) => format!("\"{t}\""),
        (None, None) => "another window".into(),
    }
}

fn ago(now: SystemTime, at: SystemTime) -> String {
    let secs = now.duration_since(at).unwrap_or_default().as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1} s")
    } else {
        format!("{secs:.0} s")
    }
}

/// The newest frame before each of the last focus switches, labelled with the window it shows.
fn earlier_frames(clip: &AttentionClip, now: SystemTime) -> Vec<EarlierFrame> {
    let switches: Vec<(usize, &AttentionEvent)> = clip
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.kind, AttentionEventKind::FocusChanged { .. }))
        .collect();
    let mut out: Vec<EarlierFrame> = Vec::new();
    let mut used: Vec<SystemTime> = Vec::new();
    // Newest switch first. The oldest one may have no switch before it in the clip: the user
    // stayed in one window longer than the event track keeps, or recording had just started.
    // A frame from before it (each display's newest frame is kept however old) is still the
    // screen they left; with recording just started there is none, and nothing is attached.
    for (n, &(_, switch)) in switches.iter().enumerate().rev() {
        if out.len() == MAX_EARLIER {
            break;
        }
        // The frame must be from after the switch before it, or it shows an even older window.
        let previous = n.checked_sub(1).map(|p| switches[p].1);
        let since = previous.map_or(SystemTime::UNIX_EPOCH, |e| e.at);
        let Some(frame) = clip
            .frames
            .iter()
            .filter(|f| f.at < switch.at && f.at >= since)
            .max_by_key(|f| f.at)
        else {
            continue;
        };
        if used.contains(&frame.at) {
            continue;
        }
        used.push(frame.at);
        let shown = match previous.map(|e| &e.kind) {
            Some(AttentionEventKind::FocusChanged { app, window_title }) => {
                window_name(app, window_title)
            }
            _ => "the previous window".to_owned(),
        };
        let to = match &switch.kind {
            AttentionEventKind::FocusChanged { app, .. } => {
                app.clone().unwrap_or_else(|| "another window".into())
            }
            _ => unreachable!("only focus changes are in the list"),
        };
        out.push(EarlierFrame {
            label: format!(
                "{shown}, before switching to {to} {} ago",
                ago(now, switch.at)
            ),
            jpeg: frame.jpeg.clone(),
        });
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tweakie_contracts::{Frame, FrameTier, Issue, IssueKind};

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    fn focus(at: u64, app: &str, title: &str) -> AttentionEvent {
        AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::FocusChanged {
                app: Some(app.into()),
                window_title: Some(title.into()),
            },
        }
    }

    fn frame(at: u64, byte: u8) -> Frame {
        Frame {
            at: t(at),
            display: 1,
            tier: FrameTier::Dense,
            jpeg: vec![byte],
            cursor_crop: None,
        }
    }

    #[test]
    fn the_screen_before_a_switch_is_attached_with_its_window() {
        // The user read a paper in Safari, then clicked into Xcode just before asking.
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![
                focus(0, "Safari", "Paper"),
                AttentionEvent {
                    at: t(7),
                    kind: AttentionEventKind::Click {
                        x: 0.4,
                        y: 0.22,
                        element: Some("AXButton \"Run\"".into()),
                    },
                },
                focus(8, "Xcode", "main.rs"),
            ],
            frames: vec![frame(2, 1), frame(6, 2), frame(9, 3)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);

        let activity = packet.recent_activity.unwrap();
        assert_eq!(
            activity,
            "10 s ago: switched to Safari — \"Paper\"\n\
             3.0 s ago: clicked at 40% from left, 22% from top on AXButton \"Run\"\n\
             2.0 s ago: switched to Xcode — \"main.rs\""
        );
        assert_eq!(packet.earlier_frames.len(), 1);
        assert_eq!(
            packet.earlier_frames[0].jpeg,
            [2],
            "the last frame before the switch"
        );
        assert_eq!(
            packet.earlier_frames[0].label,
            "Safari — \"Paper\", before switching to Xcode 2.0 s ago"
        );
    }

    #[test]
    fn at_most_two_earlier_screens_newest_switches_first() {
        let clip = AttentionClip {
            hotkey_at: Some(t(20)),
            events: vec![
                focus(0, "A", "a"),
                focus(5, "B", "b"),
                focus(10, "C", "c"),
                focus(15, "D", "d"),
            ],
            frames: vec![frame(1, 1), frame(6, 2), frame(11, 3), frame(16, 4)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);
        let shown: Vec<u8> = packet.earlier_frames.iter().map(|f| f.jpeg[0]).collect();
        assert_eq!(
            shown,
            [2, 3],
            "the screens before the switches to C and D, oldest first"
        );
    }

    #[test]
    fn a_frame_older_than_the_previous_switch_is_not_used() {
        // A, then B and C within one frame interval: the only frame before C shows A, not B.
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![focus(0, "A", "a"), focus(5, "B", "b"), focus(5, "C", "c")],
            frames: vec![frame(2, 1)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);
        let labels: Vec<&str> = packet
            .earlier_frames
            .iter()
            .map(|f| f.label.as_str())
            .collect();
        assert_eq!(labels, ["A — \"a\", before switching to B 5.0 s ago"]);
    }

    #[test]
    fn a_lone_switch_still_gets_the_screen_before_it() {
        // Ten minutes in one window: its focus event aged out, the frame of it did not.
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![focus(8, "Xcode", "main.rs")],
            frames: vec![frame(0, 1), frame(9, 2)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);
        assert_eq!(packet.earlier_frames.len(), 1);
        assert_eq!(packet.earlier_frames[0].jpeg, [1]);
        assert_eq!(
            packet.earlier_frames[0].label,
            "the previous window, before switching to Xcode 2.0 s ago"
        );

        // Recording just started: the first focus has no frame before it, so nothing is attached.
        let fresh = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![focus(1, "Safari", "Paper")],
            frames: vec![frame(2, 1)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &fresh);
        assert!(packet.earlier_frames.is_empty());
    }

    #[test]
    fn a_sparse_frame_is_the_screen_before_a_switch_long_ago() {
        // Preview, then TextEdit for 15 s: the dense tier holds only TextEdit's frame, and the
        // Preview screen survives as a sparse frame tied to the switch.
        let sparse = |at, byte| Frame {
            tier: FrameTier::Sparse,
            ..frame(at, byte)
        };
        let clip = AttentionClip {
            hotkey_at: Some(t(19)),
            events: vec![
                focus(0, "TextEdit", "grocery-list.txt"),
                focus(1, "Preview", "picture.png"),
                focus(4, "TextEdit", "grocery-list.txt"),
            ],
            frames: vec![sparse(0, 1), sparse(3, 2), frame(4, 3)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);
        let last = packet.earlier_frames.last().expect("an earlier screen");
        assert_eq!(last.jpeg, [2]);
        assert_eq!(
            last.label,
            "Preview — \"picture.png\", before switching to TextEdit 15 s ago"
        );
    }

    #[test]
    fn scrolls_coalesce_and_issues_become_notes() {
        let scroll = |at| AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::Scroll,
        };
        let clip = AttentionClip {
            hotkey_at: Some(t(10)),
            events: vec![scroll(4), scroll(5), scroll(6)],
            issues: vec![Issue::new(
                IssueKind::PermissionDenied,
                "recent activity, clicks: Accessibility off",
            )],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);
        assert_eq!(
            packet.recent_activity.as_deref(),
            Some("4.0 s ago: scrolled (3×)")
        );
        assert_eq!(
            packet.capture_issues,
            ["recent activity, clicks: Accessibility off"]
        );
        assert!(packet.earlier_frames.is_empty());
    }

    #[test]
    fn scrolls_minutes_apart_stay_separate() {
        let scroll = |at| AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::Scroll,
        };
        let clip = AttentionClip {
            hotkey_at: Some(t(100)),
            events: vec![scroll(10), scroll(12), scroll(90)],
            ..Default::default()
        };
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &clip);
        assert_eq!(
            packet.recent_activity.as_deref(),
            Some("88 s ago: scrolled (2×)\n10 s ago: scrolled")
        );
    }

    #[test]
    fn an_empty_clip_adds_nothing() {
        let mut packet = ContextPacket::default();
        attach_attention(&mut packet, &AttentionClip::default());
        assert_eq!(packet.recent_activity, None);
        assert!(packet.earlier_frames.is_empty() && packet.capture_issues.is_empty());
    }
}
