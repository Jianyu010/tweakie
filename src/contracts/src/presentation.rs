//! Presentation contracts (RFC #198, issue #192): what `AmbientRT`'s Presentation Arbiter can
//! ask of the UI surfaces — `Persistence in the back` (avatar, bubble, highlight) and the
//! `Raised Chatbox`. Commands are pure data; the UI owns rendering.

use serde::{Deserialize, Serialize};

/// How much a result may say, cheapest first: `Silent` < `Animation` < `Bubble` <
/// `RaisedChatbox`. The arbiter walks up only as far as the event deserves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputGrade {
    /// Nothing visible; a trace event at most.
    Silent,
    /// The avatar reacts; no text.
    Animation,
    /// A short bubble near the avatar.
    Bubble,
    /// The full chatbox, keyboard focus and all.
    RaisedChatbox,
}

/// Which surface a command targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PresentationSurface {
    /// The ambient layer: avatar roaming in the back, bubbles, the read-only highlight overlay.
    PersistenceInBack,
    /// The raised chatbox.
    RaisedChatbox,
}

/// A rectangle in screen coordinates, for moves, docks and highlights.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DockEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvatarMove {
    pub to: ScreenRect,
    /// Docked to a window edge when set; free-roaming otherwise.
    pub dock: Option<DockEdge>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvatarAnimate {
    pub animation: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowBubble {
    pub text: String,
    /// The Persona voice; `None` is the neutral voice. Persona output is quota-limited by Rules.
    pub persona: Option<String>,
    pub grade: OutputGrade,
    pub ttl_ms: u64,
}

/// A read-only highlight over part of the user's screen. The overlay follows the target rect
/// and clears on scene change or timeout; it never sends input to the target app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowHighlight {
    pub target: ScreenRect,
    pub label: Option<String>,
    pub ttl_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RaiseChatbox {
    /// Pre-filled question, when the trigger came with one.
    pub question: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PresentationCommand {
    AvatarMove(AvatarMove),
    AvatarAnimate(AvatarAnimate),
    ShowBubble(ShowBubble),
    ShowHighlight(ShowHighlight),
    /// Clear the highlight overlay (scene changed, timed out, or superseded).
    ClearHighlight,
    RaiseChatbox(RaiseChatbox),
    /// Lower the chatbox back to the tray.
    DismissChatbox,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grade_orders_silent_below_chatbox() {
        assert!(OutputGrade::Silent < OutputGrade::Animation);
        assert!(OutputGrade::Animation < OutputGrade::Bubble);
        assert!(OutputGrade::Bubble < OutputGrade::RaisedChatbox);
    }

    #[test]
    fn every_command_round_trips_with_its_type_tag() {
        let rect = ScreenRect {
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
        };
        let commands = vec![
            PresentationCommand::AvatarMove(AvatarMove {
                to: rect,
                dock: Some(DockEdge::Right),
            }),
            PresentationCommand::AvatarAnimate(AvatarAnimate {
                animation: "nod".into(),
                duration_ms: 600,
            }),
            PresentationCommand::ShowBubble(ShowBubble {
                text: "Paused at 3:12".into(),
                persona: None,
                grade: OutputGrade::Bubble,
                ttl_ms: 5_000,
            }),
            PresentationCommand::ShowHighlight(ShowHighlight {
                target: rect,
                label: Some("here".into()),
                ttl_ms: 10_000,
            }),
            PresentationCommand::ClearHighlight,
            PresentationCommand::RaiseChatbox(RaiseChatbox {
                question: Some("why?".into()),
            }),
            PresentationCommand::DismissChatbox,
        ];
        for command in commands {
            let json = serde_json::to_string(&command).unwrap();
            let back: PresentationCommand = serde_json::from_str(&json).unwrap();
            assert_eq!(command, back);
            assert!(json.contains("\"type\":"));
        }
    }

    #[test]
    fn surface_wire_names_match_the_rfc() {
        assert_eq!(
            serde_json::to_string(&PresentationSurface::PersistenceInBack).unwrap(),
            "\"persistence-in-back\""
        );
        assert_eq!(
            serde_json::to_string(&PresentationSurface::RaisedChatbox).unwrap(),
            "\"raised-chatbox\""
        );
    }
}
