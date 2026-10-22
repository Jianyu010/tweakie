use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::Issue;

/// The last few seconds the Recorder kept (ADR-0003): diff-gated frames plus an event track.
/// Memory only: never written to disk or history.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttentionClip {
    pub frames: Vec<Frame>,
    pub events: Vec<AttentionEvent>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub at: SystemTime,
    pub jpeg: Vec<u8>,
    pub keyframe: bool,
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
        app: Option<String>,
        window_title: Option<String>,
    },
    /// A click, with the accessibility element under it when known.
    Click {
        x: f64,
        y: f64,
        element: Option<String>,
    },
    Scroll,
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
