use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::Issue;

/// What the user did around one ask (ADR-0003): the part of the rolling buffer before the hotkey,
/// plus the previous turn's post tail. This turn's return tail is not here: it goes in
/// `ContextBundle::return_tail`. Memory only: never written to disk or history.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttentionClip {
    /// When the before part was frozen; `None` when nothing was recorded.
    pub hotkey_at: Option<SystemTime>,
    /// When the question was submitted; set by the Runtime.
    pub submitted_at: Option<SystemTime>,
    /// Dense and sparse frames of the before part, oldest first. `snapshot(window)` bounds every
    /// tier by `window` (the Runtime passes the event track's ~10 min), each tier keeps only its
    /// own extent within it, and a younger buffer gives less. A sparse frame counts as long as it
    /// was on screen, so after a long dwell its `at` can be older than its tier's extent.
    pub frames: Vec<Frame>,
    pub events: Vec<AttentionEvent>,
    /// The text-span ring (spec §2.2): the last bodies the Probe read, oldest first, at most
    /// `text-span-keep` of them. What the pages the user left said, where the frame track once
    /// answered what they looked like. Memory only, and cleared with the ring's policies before
    /// it can reach a clip. Defaults to empty, so a clip serialized before this field existed
    /// still loads.
    #[serde(default)]
    pub spans: Vec<crate::TextSpan>,
    /// The displays attached when the clip was frozen. Empty when the driver cannot list them;
    /// events may still name a display that was unplugged since.
    pub displays: Vec<u64>,
    /// A post tail from the previous turn (`kind` is always `Post`), set by the Runtime before
    /// this turn's hunt so Attention sees it, and cleared after that turn. A return tail goes in
    /// `ContextBundle::return_tail` instead (ADR-0003, spec §5).
    pub tail: Option<AttentionTail>,
    pub issues: Vec<Issue>,
}

/// The seconds after focus left Tweakie: which window the user went back to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionTail {
    pub kind: TailKind,
    pub left_at: SystemTime,
    /// The window focus went to when it left Tweakie, when known. `None` for a denied app or a
    /// Secure Input target (ADR-0003, Privacy), with an issue saying why.
    pub returned_to: Option<FocusTarget>,
    /// Empty when focus went to a private browser window or a denied app (ADR-0003, Privacy).
    pub frames: Vec<Frame>,
    /// No URL, selection or click events from a private browser window; none at all from a
    /// denied app.
    pub events: Vec<AttentionEvent>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TailKind {
    /// Focus left within the grace after submit; sent with this ask.
    Return,
    /// Focus left after the grace, with no return tail; attached to the next follow-up turn.
    Post,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FocusTarget {
    pub app: Option<String>,
    /// `None` for a private browser window: its title is never recorded.
    pub window_title: Option<String>,
    /// The accessibility element that took focus, when known; `None` for a private browser
    /// window.
    pub element: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub at: SystemTime,
    /// The display it shows, as the driver numbers them.
    pub display: u64,
    pub tier: FrameTier,
    /// The whole display, downscaled.
    pub jpeg: Vec<u8>,
    /// Pixel size of `jpeg` as captured (after the driver's scaling), so an item built from this
    /// frame can be priced from its real dimensions (#404). Zero when unknown, e.g. a clip
    /// serialized before dimensions were recorded.
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// `Some` only for the display under the cursor; `None` for other displays and when privacy
    /// rules drop the frame's detail.
    pub cursor_crop: Option<CursorCrop>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FrameTier {
    /// The last ~10 s: every changed frame.
    Dense,
    /// The last ~3 min: only frames tied to an event.
    Sparse,
    /// Recorded in a tail.
    Tail,
    /// A stable screen kept under the `Text` frame policy (spec §9 keyframe branch): at most
    /// four, each unchanged since the previous keyframe sample. It covers "the chart I just
    /// scrolled past" while the dense and sparse tracks are off, and a tail never carries one.
    Keyframe,
}

/// A full-resolution crop around the cursor, so small text stays legible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorCrop {
    pub jpeg: Vec<u8>,
    /// Region of the display as fractions (0..=1), origin top-left: `(x, y, width, height)`.
    pub region: (f64, f64, f64, f64),
}

/// One entry of the event track (spec §3, Recorder).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionEvent {
    pub at: SystemTime,
    pub kind: AttentionEventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AttentionEventKind {
    FocusChanged {
        /// Display the focused window is on, as the driver numbers them; `None` when the driver
        /// could not tell. The previous change's display is where the user was before a switch.
        display: Option<u64>,
        /// When the window moved to that display, for a window dragged without a focus change.
        /// Earlier screens from this display must not predate it.
        display_since: Option<SystemTime>,
        app: Option<String>,
        window_title: Option<String>,
    },
    /// A click, with the accessibility element under it when known.
    Click {
        /// Display the click was on, as the driver numbers them.
        display: u64,
        x: f64,
        y: f64,
        element: Option<String>,
    },
    Scroll {
        /// Display the scroll happened on, as the driver numbers them.
        display: u64,
    },
    SelectionChanged,
    UrlChanged {
        url: String,
    },
}

/// What the user was looking at and what "this" refers to: ranked focus hypotheses, best first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttentionReport {
    pub hypotheses: Vec<FocusHypothesis>,
    /// The referent of "this", when it could be resolved.
    pub referent: Option<String>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FocusHypothesis {
    pub app: Option<String>,
    pub window_title: Option<String>,
    /// Region of the frame as fractions (0..=1), origin top-left: `(x, y, width, height)`.
    pub region: Option<(f64, f64, f64, f64)>,
    /// 0..=1.
    pub score: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BodyAnchor, TargetKey, TextSpan};

    #[test]
    fn a_clip_round_trips_its_spans() {
        let clip = AttentionClip {
            spans: vec![TextSpan {
                at: SystemTime::now(),
                target: TargetKey {
                    app_id: Some("com.apple.Safari".into()),
                    app_name: Some("Safari".into()),
                    host: Some("example.com".into()),
                    document: None,
                },
                text: "what the page said".into(),
                total_chars: 18,
                anchor: BodyAnchor::Head,
                hash: 7,
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&clip).expect("a clip serializes");
        assert!(
            json.contains("\"spans\""),
            "the text ring is part of the clip: {json}"
        );
        let back: AttentionClip = serde_json::from_str(&json).expect("a clip deserializes");
        assert_eq!(back.spans, clip.spans, "the bodies survive the round trip");
    }

    #[test]
    fn a_clip_from_before_the_spans_field_still_loads() {
        let clip = AttentionClip::default();
        let mut value = serde_json::to_value(&clip).expect("a clip serializes");
        let fields = value.as_object_mut().expect("an object");
        fields.remove("spans").expect("the field is there");
        let back: AttentionClip =
            serde_json::from_value(value).expect("an older clip serializes without spans");
        assert!(back.spans.is_empty(), "a missing ring reads as empty");
    }

    #[test]
    fn a_frame_from_before_the_size_fields_reads_as_unknown() {
        let clip = AttentionClip {
            frames: vec![Frame {
                at: SystemTime::UNIX_EPOCH,
                display: 1,
                tier: FrameTier::Dense,
                jpeg: vec![1],
                width: 1512,
                height: 982,
                cursor_crop: None,
            }],
            ..Default::default()
        };
        let mut value = serde_json::to_value(&clip).expect("a clip serializes");
        let frame = value["frames"][0].as_object_mut().expect("a frame object");
        frame.remove("width").expect("the size is serialized");
        frame.remove("height").expect("the size is serialized");
        let back: AttentionClip =
            serde_json::from_value(value).expect("an older frame reads without its size");
        assert_eq!(
            (back.frames[0].width, back.frames[0].height),
            (0, 0),
            "an unrecorded size is unknown, not a guess"
        );
        assert_eq!(back.frames[0].jpeg, vec![1], "the bytes still load");
    }
}
