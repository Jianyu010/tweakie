//! The Tweakie tool surface (#53, #431): the parse from a provider's call into the typed
//! contracts surface, and the name/arguments a provider sends to declare or echo one.
//! `context.expand` is the only tool built so far; `context.hunt` and `act` follow in P5/P6.

use contracts::{EvidenceHandle, TweakieTool};

/// The name a provider sees for a call.
pub(crate) fn tool_name(tool: &TweakieTool) -> &str {
    match tool {
        TweakieTool::Expand { .. } => "context.expand",
        TweakieTool::Unknown { name, .. } => name,
    }
}

/// The arguments a provider sees for a call.
pub(crate) fn tool_input(tool: &TweakieTool) -> serde_json::Value {
    match tool {
        TweakieTool::Expand { handle } => serde_json::json!({ "handle": handle.0 }),
        // Unknown arguments are echoed as they arrived, but a provider's `tool_use` input must be
        // a JSON object: malformed or non-object text is echoed as `{}` rather than `null`, and
        // the matching `<tool_notes>` explains why the call did not run (#431 review F2).
        TweakieTool::Unknown { input, .. } => serde_json::from_str(input)
            .ok()
            .filter(serde_json::Value::is_object)
            .unwrap_or_else(|| serde_json::json!({})),
    }
}

/// A provider's call as the typed surface. An unknown name or a missing argument becomes
/// `TweakieTool::Unknown`: it is answered with an error result, never executed (P2 §6.4).
pub(crate) fn parse_tool(name: &str, input: &serde_json::Value) -> TweakieTool {
    let unknown = || TweakieTool::Unknown {
        name: name.to_owned(),
        input: input.to_string(),
    };
    match name {
        "context.expand" => match input.get("handle").and_then(|value| value.as_str()) {
            Some(handle) => TweakieTool::Expand {
                handle: EvidenceHandle(handle.into()),
            },
            None => unknown(),
        },
        _ => unknown(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_tool_parses_into_the_typed_surface() {
        let tool = parse_tool("context.expand", &serde_json::json!({ "handle": "h-1" }));
        assert_eq!(
            tool,
            TweakieTool::Expand {
                handle: EvidenceHandle("h-1".into())
            }
        );
        assert_eq!(tool_name(&tool), "context.expand");
        assert_eq!(tool_input(&tool), serde_json::json!({ "handle": "h-1" }));
    }

    #[test]
    fn an_unknown_name_or_missing_argument_becomes_unknown_and_is_echoed() {
        let unknown = parse_tool("web.search", &serde_json::json!({ "q": "x" }));
        assert_eq!(
            unknown,
            TweakieTool::Unknown {
                name: "web.search".into(),
                input: r#"{"q":"x"}"#.into(),
            }
        );
        // Echoed unchanged, so the provider can match the call it made.
        assert_eq!(tool_name(&unknown), "web.search");
        assert_eq!(tool_input(&unknown), serde_json::json!({ "q": "x" }));

        let malformed = parse_tool("context.expand", &serde_json::json!({ "h": 1 }));
        assert!(
            matches!(malformed, TweakieTool::Unknown { ref name, .. } if name == "context.expand")
        );
        // A valid but unexpected object is echoed unchanged; only non-object text falls back.
        assert_eq!(tool_input(&malformed), serde_json::json!({ "h": 1 }));
        let broken = TweakieTool::Unknown {
            name: "context.expand".into(),
            input: "{not json".into(),
        };
        assert_eq!(tool_input(&broken), serde_json::json!({}));
        let scalar = TweakieTool::Unknown {
            name: "context.expand".into(),
            input: "42".into(),
        };
        assert_eq!(tool_input(&scalar), serde_json::json!({}));
    }
}
