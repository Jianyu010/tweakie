//! The Tweakie tool surface (#53, #431): the parse from a provider's call into the typed
//! contracts surface, and the arguments a provider sends to declare or echo one. Names come
//! from the `ToolName` catalog in `contracts`.

use contracts::{
    ACT, ActionRequest, ActionTarget, EvidenceHandle, NodeRef, SnapshotScope, ToolName, TweakieTool,
};

/// The arguments a provider sees for a call.
pub(crate) fn tool_input(tool: &TweakieTool) -> serde_json::Value {
    match tool {
        TweakieTool::Expand { handle } => serde_json::json!({ "handle": handle.0 }),
        TweakieTool::Hunt { goal } => serde_json::json!({ "goal": goal }),
        TweakieTool::DesktopSnapshot { scope } => {
            let scope = match scope {
                SnapshotScope::Foreground => "foreground",
                SnapshotScope::BoundWindow => "bound-window",
            };
            serde_json::json!({ "scope": scope })
        }
        TweakieTool::DesktopRead { reference } => serde_json::json!({
            "snapshot": reference.snapshot.0,
            "node": reference.node.0,
        }),
        TweakieTool::Act { request } => serde_json::json!({
            "verb": request.verb,
            "target": request.target,
            "args": request.args,
        }),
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
    match ToolName::parse(name) {
        Some(ToolName::ContextExpand) => {
            match input.get("handle").and_then(|value| value.as_str()) {
                Some(handle) => TweakieTool::Expand {
                    handle: EvidenceHandle(handle.into()),
                },
                None => unknown(),
            }
        }
        Some(ToolName::ContextHunt) => match input.get("goal").and_then(|value| value.as_str()) {
            Some(goal) if !goal.trim().is_empty() => TweakieTool::Hunt {
                goal: goal.to_owned(),
            },
            _ => unknown(),
        },
        Some(ToolName::DesktopSnapshot) => {
            match input.get("scope").and_then(|value| value.as_str()) {
                Some("foreground") => TweakieTool::DesktopSnapshot {
                    scope: SnapshotScope::Foreground,
                },
                Some("bound-window") => TweakieTool::DesktopSnapshot {
                    scope: SnapshotScope::BoundWindow,
                },
                _ => unknown(),
            }
        }
        Some(ToolName::DesktopRead) => match (
            input.get("snapshot").and_then(|value| value.as_str()),
            input.get("node").and_then(|value| value.as_str()),
        ) {
            (Some(snapshot), Some(node))
                if !snapshot.trim().is_empty() && !node.trim().is_empty() =>
            {
                TweakieTool::DesktopRead {
                    reference: NodeRef {
                        snapshot: contracts::SnapshotId(snapshot.into()),
                        node: contracts::NodeId(node.into()),
                    },
                }
            }
            _ => unknown(),
        },
        Some(ToolName::Act) => parse_act(input),
        None => unknown(),
    }
}

/// `act`'s arguments as an [`ActionRequest`]: a non-blank verb, one target and an optional
/// object of arguments. Anything else is `Unknown`, so the dispatcher answers with a note
/// instead of running a half-specified action.
fn parse_act(input: &serde_json::Value) -> TweakieTool {
    let unknown = || TweakieTool::Unknown {
        name: ACT.into(),
        input: input.to_string(),
    };
    let Some(object) = input.as_object() else {
        return unknown();
    };
    let Some(verb) = object
        .get("verb")
        .and_then(serde_json::Value::as_str)
        .filter(|verb| !verb.trim().is_empty())
    else {
        return unknown();
    };
    let Some(target) = object.get("target") else {
        return unknown();
    };
    let Ok(target) = serde_json::from_value::<ActionTarget>(target.clone()) else {
        return unknown();
    };
    let args = match object.get("args") {
        None => serde_json::json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => return unknown(),
    };
    TweakieTool::Act {
        request: ActionRequest {
            verb: verb.to_owned(),
            target: Some(target),
            args,
        },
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
        assert_eq!(tool.name(), "context.expand");
        assert_eq!(tool_input(&tool), serde_json::json!({ "handle": "h-1" }));
    }

    #[test]
    fn hunt_parses_and_echoes_its_goal() {
        let tool = parse_tool(
            "context.hunt",
            &serde_json::json!({ "goal": "save button" }),
        );
        assert_eq!(
            tool,
            TweakieTool::Hunt {
                goal: "save button".into()
            }
        );
        assert_eq!(tool.name(), "context.hunt");
        assert_eq!(
            tool_input(&tool),
            serde_json::json!({ "goal": "save button" })
        );
        for input in [
            serde_json::json!({}),
            serde_json::json!({ "goal": "  " }),
            serde_json::json!({ "goal": 7 }),
        ] {
            let tool = parse_tool("context.hunt", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "context.hunt"),
                "{input} parsed to {tool:?}"
            );
        }
    }

    #[test]
    fn desktop_tools_parse_and_echo_their_typed_arguments() {
        let snapshot = parse_tool(
            "desktop.snapshot",
            &serde_json::json!({ "scope": "bound-window" }),
        );
        assert_eq!(
            snapshot,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::BoundWindow
            }
        );
        assert_eq!(snapshot.name(), "desktop.snapshot");
        assert_eq!(
            tool_input(&snapshot),
            serde_json::json!({ "scope": "bound-window" })
        );

        let read = parse_tool(
            "desktop.read",
            &serde_json::json!({ "snapshot": "s-1", "node": "uia-rt:1.2" }),
        );
        assert_eq!(
            read,
            TweakieTool::DesktopRead {
                reference: NodeRef {
                    snapshot: contracts::SnapshotId("s-1".into()),
                    node: contracts::NodeId("uia-rt:1.2".into()),
                }
            }
        );
        assert_eq!(
            tool_input(&read),
            serde_json::json!({ "snapshot": "s-1", "node": "uia-rt:1.2" })
        );
    }

    #[test]
    fn desktop_tool_arguments_must_be_complete_and_known() {
        for (name, input) in [
            ("desktop.snapshot", serde_json::json!({})),
            (
                "desktop.snapshot",
                serde_json::json!({ "scope": "any-window" }),
            ),
            ("desktop.read", serde_json::json!({ "snapshot": "s-1" })),
            (
                "desktop.read",
                serde_json::json!({ "snapshot": " ", "node": "n-1" }),
            ),
        ] {
            let tool = parse_tool(name, &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name: seen, .. } if seen == name),
                "{name} {input} parsed to {tool:?}"
            );
        }
    }

    #[test]
    fn act_parses_into_a_node_request_and_echoes_its_arguments() {
        let input = serde_json::json!({
            "verb": "invoke",
            "target": { "node": { "snapshot": "s-1", "node": "uia-rt:1.2" } },
            "args": {}
        });
        let tool = parse_tool("act", &input);
        assert_eq!(tool.name(), "act");
        let TweakieTool::Act { request } = &tool else {
            panic!("act parsed to {tool:?}");
        };
        assert_eq!(request.verb, "invoke");
        assert_eq!(
            request.target,
            Some(ActionTarget::Node(NodeRef {
                snapshot: contracts::SnapshotId("s-1".into()),
                node: contracts::NodeId("uia-rt:1.2".into()),
            }))
        );
        assert_eq!(tool_input(&tool), input);
    }

    #[test]
    fn an_incomplete_or_malformed_act_is_unknown() {
        for input in [
            serde_json::json!({}),
            serde_json::json!({ "verb": "invoke" }),
            serde_json::json!({ "verb": "invoke", "target": {} }),
            serde_json::json!({
                "verb": " ",
                "target": { "node": { "snapshot": "s-1", "node": "n-1" } }
            }),
            serde_json::json!({
                "verb": "invoke",
                "target": { "node": { "snapshot": "s-1", "node": "n-1" } },
                "args": []
            }),
        ] {
            let tool = parse_tool("act", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "act"),
                "{input} parsed to {tool:?}"
            );
        }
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
        assert_eq!(unknown.name(), "web.search");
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
