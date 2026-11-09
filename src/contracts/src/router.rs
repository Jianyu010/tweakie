//! Router contracts (RFC #198, issue #192): the values `ThemeRouter` and `ModelRouter`
//! exchange with the rest of `AmbientRT`.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// One ongoing conversation about one theme (a video, a chat, an agent project). Stable across
/// the user's switches away and back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeSessionId(pub String);

/// What the router knows about one incoming event or input; identity evidence first,
/// content evidence second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingEvidence {
    pub app: Option<String>,
    /// The browser/document URL, when policy allows it.
    pub url: Option<String>,
    /// The open document or project path.
    pub document_path: Option<PathBuf>,
    /// The enclosing project/workspace identity, when known.
    pub project: Option<String>,
    /// Recent focus chain (app or window titles), oldest first.
    #[serde(default)]
    pub focus_chain: Vec<String>,
    /// Content references seen in the event (video id, message ids, file names).
    #[serde(default)]
    pub content_refs: Vec<String>,
    /// The user explicitly pointed at this theme (clicked into it, asked about it).
    #[serde(default)]
    pub explicit_click: bool,
    pub occurred_at: SystemTime,
}

/// Where an event belongs. `Pending` asks the caller (a small model) to choose among candidates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteDecision {
    Existing(ThemeSessionId),
    NewSession,
    Pending(Vec<ThemeSessionId>),
}

/// Which execution lane a task takes: a cheap structured one-shot call, or a full agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRouteKind {
    /// A fast structured call through `inference` (ambient checks, quick summaries).
    OneShotModel,
    /// A full `AgentProvider` session through `model-call` (explicit questions, multi-step work).
    AgentSession,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_decision_variants_round_trip() {
        for decision in [
            RouteDecision::Existing(ThemeSessionId("t-1".into())),
            RouteDecision::NewSession,
            RouteDecision::Pending(vec![
                ThemeSessionId("t-1".into()),
                ThemeSessionId("t-2".into()),
            ]),
        ] {
            let back: RouteDecision =
                serde_json::from_str(&serde_json::to_string(&decision).unwrap()).unwrap();
            assert_eq!(decision, back);
        }
    }

    #[test]
    fn wire_names_match_the_rfc_vocabulary() {
        let json = serde_json::to_string(&RouteDecision::NewSession).unwrap();
        assert_eq!(json, "\"new-session\"");
        let json = serde_json::to_string(&ModelRouteKind::OneShotModel).unwrap();
        assert_eq!(json, "\"one-shot-model\"");
        let json = serde_json::to_string(&ModelRouteKind::AgentSession).unwrap();
        assert_eq!(json, "\"agent-session\"");
    }

    #[test]
    fn routing_evidence_defaults_and_round_trip() {
        let evidence = RoutingEvidence {
            app: Some("Safari".into()),
            url: Some("https://example.com/watch?v=1".into()),
            document_path: None,
            project: None,
            focus_chain: vec!["Mail".into(), "Safari".into()],
            content_refs: vec!["v=1".into()],
            explicit_click: true,
            occurred_at: SystemTime::UNIX_EPOCH,
        };
        let back: RoutingEvidence =
            serde_json::from_str(&serde_json::to_string(&evidence).unwrap()).unwrap();
        assert_eq!(evidence, back);
        let empty: RoutingEvidence = serde_json::from_str(
            "{\"occurred_at\": {\"secs_since_epoch\": 0, \"nanos_since_epoch\": 0}}",
        )
        .unwrap();
        assert_eq!(empty.focus_chain, Vec::<String>::new());
        assert!(empty.app.is_none() && !empty.explicit_click);
    }
}
