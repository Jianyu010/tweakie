//! The Tweakie tool surface (#53, #431): the parse from a provider's call into the typed
//! contracts surface, and the arguments a provider sends to declare or echo one. Names come
//! from the `ToolName` catalog in `contracts`.

use serde_json::{Map, Value};

use contracts::{
    ActMode, ContentEditRequest, ContentRef, ContentTarget, EditMode, EditOp, InsertPosition,
    NodeRef, SnapshotScope, TargetVersion, ToolName, TweakieTool, WorkspaceId,
};

/// The arguments a provider sees for a call.
pub(crate) fn tool_input(tool: &TweakieTool) -> Value {
    match tool {
        TweakieTool::WorkspaceCurrent => serde_json::json!({}),
        TweakieTool::ContentRead {
            workspace,
            target,
            range,
            reference,
            cursor,
        } => {
            let mut object = Map::new();
            if let Some(workspace) = workspace {
                object.insert("workspace".into(), workspace.0.clone().into());
            }
            if let Some(target) = target {
                object.insert("target".into(), target.as_str().into());
            }
            if let Some(range) = range {
                object.insert("range".into(), range.clone().into());
            }
            if let Some(reference) = reference {
                object.insert("ref".into(), reference.0.clone().into());
            }
            if let Some(cursor) = cursor {
                object.insert("cursor".into(), cursor.clone().into());
            }
            Value::Object(object)
        }
        TweakieTool::ContentEdit { request } => {
            let mut object = Map::new();
            object.insert("ref".into(), request.reference.0.clone().into());
            object.insert(
                "op".into(),
                match request.op {
                    EditOp::Replace => "replace",
                    EditOp::Insert => "insert",
                }
                .into(),
            );
            object.insert("value".into(), request.value.clone().into());
            object.insert(
                "mode".into(),
                match request.mode {
                    EditMode::Propose => "propose",
                    EditMode::Apply => "apply",
                }
                .into(),
            );
            if request.op == EditOp::Insert {
                object.insert("position".into(), request.position.as_str().into());
            }
            if let Some(version) = &request.expected_version {
                object.insert(
                    "expected_version".into(),
                    serde_json::to_value(version).unwrap_or(Value::Null),
                );
            }
            if let Some(proposal_id) = &request.proposal_id {
                object.insert("proposal_id".into(), proposal_id.clone().into());
            }
            Value::Object(object)
        }
        TweakieTool::DesktopSnapshot { scope, background } => {
            let scope = match scope {
                SnapshotScope::Foreground => "foreground",
                SnapshotScope::BoundWindow => "bound-window",
            };
            serde_json::json!({ "scope": scope, "background": background })
        }
        TweakieTool::DesktopRead {
            reference,
            background,
        } => serde_json::json!({
            "snapshot": reference.snapshot.0,
            "node": reference.node.0,
            "background": background,
        }),
        TweakieTool::DesktopWindows => serde_json::json!({}),
        TweakieTool::DesktopAct { request, mode } => serde_json::json!({
            "verb": request.verb,
            "target": request.target,
            "args": request.args,
            "mode": mode.as_str(),
        }),
        TweakieTool::DesktopActBatch { steps, mode } => serde_json::json!({
            "steps": steps
                .iter()
                .map(|request| serde_json::json!({
                    "verb": request.verb,
                    "target": request.target,
                    "args": request.args,
                }))
                .collect::<Vec<_>>(),
            "mode": mode.as_str(),
        }),
        // Unknown arguments are echoed as they arrived, but a provider's `tool_use` input must be
        // a JSON object: malformed or non-object text is echoed as `{}` rather than `null`, and
        // the matching `<tool_notes>` explains why the call did not run (#431 review F2).
        TweakieTool::Unknown { input, .. } => serde_json::from_str(input)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| serde_json::json!({})),
    }
}

/// A tool name in the Chat Completions function-name form: `[A-Za-z0-9_-]`, at most 64 bytes.
pub(crate) fn function_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

/// A provider's call as the typed surface, accepting either the catalog spelling (`content.read`)
/// or the function-name spelling (`content_read`) a Chat Completions model saw. Otherwise like
/// [`parse_tool`].
pub(crate) fn parse_function(name: &str, input: &Value) -> TweakieTool {
    let direct = parse_tool(name, input);
    if matches!(direct, TweakieTool::Unknown { .. }) && name.contains('_') {
        return parse_tool(&name.replace('_', "."), input);
    }
    direct
}

/// A provider's call as the typed surface. An unknown name or malformed arguments become
/// `TweakieTool::Unknown` carrying the specific problem: it is answered with an error result the
/// model can correct, never executed (P2 §6.4).
pub(crate) fn parse_tool(name: &str, input: &Value) -> TweakieTool {
    let parsed = match ToolName::parse(name) {
        Some(ToolName::WorkspaceCurrent) => Ok(TweakieTool::WorkspaceCurrent),
        Some(ToolName::ContentRead) => parse_content_read(input),
        Some(ToolName::ContentEdit) => parse_content_edit(input),
        Some(ToolName::DesktopSnapshot) => parse_snapshot(input),
        Some(ToolName::DesktopRead) => parse_desktop_read(input),
        Some(ToolName::DesktopWindows) => Ok(TweakieTool::DesktopWindows),
        Some(ToolName::DesktopAct) => parse_act(input),
        None => Err(format!("`{name}` is not a tool this run offers")),
    };
    match parsed {
        Ok(tool) => tool,
        Err(problem) => TweakieTool::Unknown {
            name: name.to_owned(),
            input: input.to_string(),
            problem,
        },
    }
}

/// A required argument: present? a non-blank string? The problem names the argument.
fn required_text(object: &Map<String, Value>, key: &str) -> Result<String, String> {
    match object.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(format!("`{key}` must be a non-blank string")),
        Some(_) => Err(format!("`{key}` must be a string")),
        None => Err(format!("missing required argument `{key}`")),
    }
}

/// A present optional string: absent or `null` is `Ok(None)`, a non-blank string is
/// `Ok(Some(..))`, and a blank string or another type is an error so the call becomes `Unknown`.
fn optional_text(object: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        Some(Value::String(_)) => Err(format!("`{key}` must be a non-blank string")),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// A read's explicit background choice: absent is `false`, a boolean is read, and any other
/// type is refused with the reason.
fn parse_background(input: &Value) -> Result<bool, String> {
    match input.get("background") {
        None => Ok(false),
        Some(Value::Bool(background)) => Ok(*background),
        Some(_) => Err("`background` must be a boolean".into()),
    }
}

/// `content.read`: the workspace, target, ref and cursor are all optional, but a present one must
/// be a non-blank string, and a target must name one of the parts a read knows.
fn parse_content_read(input: &Value) -> Result<TweakieTool, String> {
    let object = input
        .as_object()
        .ok_or("the arguments must be a JSON object")?;
    let mut target = match optional_text(object, "target")? {
        Some(value) => Some(ContentTarget::parse(&value).ok_or(
            "`target` must be one of `selection`, `paragraph`, `page`, `region` or `range`",
        )?),
        None => None,
    };
    let range = optional_text(object, "range")?;
    match (&target, &range) {
        (Some(ContentTarget::Range), None) => {
            return Err("`target=range` needs a `range` such as `C1:C2`".into());
        }
        (Some(other), Some(_)) if *other != ContentTarget::Range => {
            return Err(format!(
                "`range` is read with `target=range`, not `target={}`",
                other.as_str()
            ));
        }
        (None, Some(_)) => target = Some(ContentTarget::Range),
        _ => {}
    }
    Ok(TweakieTool::ContentRead {
        workspace: optional_text(object, "workspace")?.map(WorkspaceId),
        target,
        range,
        reference: optional_text(object, "ref")?.map(ContentRef),
        cursor: optional_text(object, "cursor")?,
    })
}

/// `content.edit`: the node, the operation, the value and the mode are required; the prior read
/// is named by an optional `expected_version` or `proposal_id`. A missing or malformed argument
/// is refused with its own name, so the model can correct the call instead of repeating it. An
/// apply by `proposal_id` still sends the proposal's own ref, op and value.
fn parse_content_edit(input: &Value) -> Result<TweakieTool, String> {
    let object = input
        .as_object()
        .ok_or("the arguments must be a JSON object")?;
    let missing: Vec<String> = ["ref", "op", "value", "mode"]
        .iter()
        .filter(|key| !object.contains_key(**key))
        .map(|key| format!("`{key}`"))
        .collect();
    if !missing.is_empty() {
        let mut problem = format!("missing required argument(s) {}", missing.join(", "));
        if object.get("proposal_id").is_some_and(|id| !id.is_null()) {
            problem.push_str(
                "; an apply by `proposal_id` still sends the proposal's own `ref`, `op` and `value`",
            );
        }
        return Err(problem);
    }
    let reference = ContentRef(required_text(object, "ref")?);
    let op = match object["op"].as_str() {
        Some("replace") => EditOp::Replace,
        Some("insert") => EditOp::Insert,
        _ => return Err("`op` must be `replace` or `insert`".into()),
    };
    let value = match &object["value"] {
        Value::String(value) => value.clone(),
        _ => return Err("`value` must be a string".into()),
    };
    let mode = match object["mode"].as_str() {
        Some("propose") => EditMode::Propose,
        Some("apply") => EditMode::Apply,
        _ => return Err("`mode` must be `propose` or `apply`".into()),
    };
    let position = match object.get("position") {
        None | Some(Value::Null) => InsertPosition::Before,
        Some(Value::String(value)) => match value.as_str() {
            "before" => InsertPosition::Before,
            "after" => InsertPosition::After,
            _ => return Err("`position` must be `before` or `after`".into()),
        },
        Some(_) => return Err("`position` must be `before` or `after`".into()),
    };
    let expected_version = match object.get("expected_version") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let version: TargetVersion = serde_json::from_value(value.clone()).map_err(|_| {
                "`expected_version` must be an object with `workspace_id`, `document_id`, \
                 `target_anchor` and `target_hash`"
            })?;
            if !version.is_well_formed() {
                return Err(
                    "`expected_version` must have non-blank `workspace_id`, `document_id`, \
                     `target_anchor` and `target_hash`"
                        .into(),
                );
            }
            Some(version)
        }
    };
    let proposal_id = optional_text(object, "proposal_id")?;
    Ok(TweakieTool::ContentEdit {
        request: ContentEditRequest {
            reference,
            op,
            value,
            mode,
            position,
            expected_version,
            proposal_id,
        },
    })
}

/// `desktop.snapshot`: a scope and a background choice. A foreground scope and a background
/// read contradict each other, so that combination is refused.
fn parse_snapshot(input: &Value) -> Result<TweakieTool, String> {
    let object = input
        .as_object()
        .ok_or("the arguments must be a JSON object")?;
    let scope = match object.get("scope") {
        Some(Value::String(scope)) => match scope.as_str() {
            "foreground" => SnapshotScope::Foreground,
            "bound-window" => SnapshotScope::BoundWindow,
            _ => return Err("`scope` must be `foreground` or `bound-window`".into()),
        },
        Some(_) => return Err("`scope` must be `foreground` or `bound-window`".into()),
        None => return Err("missing required argument `scope`".into()),
    };
    let background = parse_background(input)?;
    if background && scope == SnapshotScope::Foreground {
        return Err("a `foreground` snapshot cannot be background".into());
    }
    Ok(TweakieTool::DesktopSnapshot { scope, background })
}

/// `desktop.read`: the snapshot and node ids are required non-blank strings.
fn parse_desktop_read(input: &Value) -> Result<TweakieTool, String> {
    let object = input
        .as_object()
        .ok_or("the arguments must be a JSON object")?;
    let snapshot = required_text(object, "snapshot")?;
    let node = required_text(object, "node")?;
    Ok(TweakieTool::DesktopRead {
        reference: NodeRef {
            snapshot: contracts::SnapshotId(snapshot),
            node: contracts::NodeId(node),
        },
        background: parse_background(input)?,
    })
}

/// `desktop.act`'s arguments as an [`ActionRequest`]: a non-blank verb, one target and an
/// optional object of arguments. Anything else is refused with the reason, so the dispatcher
/// answers with a note instead of running a half-specified action.
fn parse_act(input: &Value) -> Result<TweakieTool, String> {
    let object = input
        .as_object()
        .ok_or("the arguments must be a JSON object")?;
    // A caller that puts a choice under another spelling would have it dropped silently, and an
    // action would run inline instead. Only the declared keys are read; anything else is refused.
    const CALL_KEYS: [&str; 5] = ["verb", "target", "args", "steps", "mode"];
    if let Some(key) = object.keys().find(|key| !CALL_KEYS.contains(&key.as_str())) {
        return Err(format!(
            "unknown argument `{key}`; allowed: `verb`, `target`, `args`, `steps`, `mode`"
        ));
    }
    // The mode is the model's explicit choice; an omitted mode is inline and an unknown value
    // is refused, never inferred from focus, verb or history (ADR-0012).
    let mode = match object.get("mode") {
        None => ActMode::Inline,
        Some(Value::String(mode)) => {
            ActMode::parse(mode).ok_or("`mode` must be `inline` or `background`")?
        }
        Some(_) => return Err("`mode` must be `inline` or `background`".into()),
    };
    if let Some(steps) = object.get("steps") {
        // A batch names its steps and one mode, and nothing else: a call that sends both shapes
        // is ambiguous, so it is refused rather than guessing which one the model meant.
        if ["verb", "target", "args"]
            .iter()
            .any(|key| object.contains_key(*key))
        {
            return Err(
                "a batch names `steps`; it cannot also name `verb`, `target` or `args`".into(),
            );
        }
        let steps = steps.as_array().ok_or("`steps` must be an array")?;
        if steps.len() < 2 {
            return Err("`steps` must name at least two actions".into());
        }
        if steps.len() > contracts::MAX_ACTIONS_PER_RUN as usize {
            return Err(format!(
                "`steps` must name at most {} actions",
                contracts::MAX_ACTIONS_PER_RUN
            ));
        }
        let mut requests = Vec::with_capacity(steps.len());
        for step in steps {
            // One mode covers the batch. A step that names its own mode — or any key outside
            // the declared step shape — is refused rather than dropped and run inline.
            const STEP_KEYS: [&str; 3] = ["verb", "target", "args"];
            if let Some(key) = step
                .as_object()
                .and_then(|step| step.keys().find(|key| !STEP_KEYS.contains(&key.as_str())))
            {
                return Err(format!(
                    "a `steps` entry may only name `verb`, `target` and `args`, not `{key}`"
                ));
            }
            requests.push(parse_act_step(step)?);
        }
        return Ok(TweakieTool::DesktopActBatch {
            steps: requests,
            mode,
        });
    }
    Ok(TweakieTool::DesktopAct {
        request: parse_act_step(input)?,
        mode,
    })
}

/// One action's arguments: a non-blank verb, one target and an optional object of arguments.
fn parse_act_step(input: &Value) -> Result<contracts::ActionRequest, String> {
    let object = input.as_object().ok_or("an action must be a JSON object")?;
    let verb = object
        .get("verb")
        .ok_or("missing required argument `verb`")?
        .as_str()
        .filter(|verb| !verb.trim().is_empty())
        .ok_or("`verb` must be a non-blank string")?;
    let target = serde_json::from_value::<contracts::ActionTarget>(
        object
            .get("target")
            .ok_or("missing required argument `target`")?
            .clone(),
    )
    .map_err(|_| "`target` must be an action target object".to_string())?;
    let args = match object.get("args") {
        None => serde_json::json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => return Err("`args` must be an object".into()),
    };
    Ok(contracts::ActionRequest {
        verb: verb.to_owned(),
        target: Some(target),
        args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(anchor: &str, hash: &str) -> Value {
        serde_json::json!({
            "workspace_id": "w-1",
            "document_id": "d-1",
            "target_anchor": anchor,
            "target_hash": hash,
        })
    }

    #[test]
    fn workspace_current_parses_with_its_catalog_name() {
        let tool = parse_tool("workspace.current", &serde_json::json!({}));
        assert_eq!(tool, TweakieTool::WorkspaceCurrent);
        assert_eq!(tool.name(), "workspace.current");
        assert_eq!(tool_input(&tool), serde_json::json!({}));
    }

    #[test]
    fn content_read_parses_its_optional_arguments() {
        let tool = parse_tool(
            "content.read",
            &serde_json::json!({ "workspace": "w-1", "ref": "r-1", "cursor": "c-1" }),
        );
        assert_eq!(
            tool,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: Some(WorkspaceId("w-1".into())),
                reference: Some(ContentRef("r-1".into())),
                cursor: Some("c-1".into()),
            }
        );
        assert_eq!(tool.name(), "content.read");
        assert_eq!(
            tool_input(&tool),
            serde_json::json!({ "workspace": "w-1", "ref": "r-1", "cursor": "c-1" })
        );
        let bare = parse_tool("content.read", &serde_json::json!({}));
        assert_eq!(
            bare,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: None,
                cursor: None,
            }
        );
        assert_eq!(tool_input(&bare), serde_json::json!({}));
        let paged = parse_tool("content.read", &serde_json::json!({ "target": "page" }));
        assert_eq!(
            paged,
            TweakieTool::ContentRead {
                workspace: None,
                target: Some(ContentTarget::Page),
                range: None,
                reference: None,
                cursor: None,
            }
        );
        assert_eq!(tool_input(&paged), serde_json::json!({ "target": "page" }));
        let range = parse_tool(
            "content.read",
            &serde_json::json!({ "target": "range", "range": "C1:C2" }),
        );
        assert_eq!(
            range,
            TweakieTool::ContentRead {
                workspace: None,
                target: Some(ContentTarget::Range),
                range: Some("C1:C2".into()),
                reference: None,
                cursor: None,
            }
        );
        assert_eq!(
            tool_input(&range),
            serde_json::json!({ "target": "range", "range": "C1:C2" }),
            "a range read echoes both arguments"
        );
        assert_eq!(
            parse_tool("content.read", &serde_json::json!({ "range": "C1:C2" })),
            range,
            "a bare range names the range target"
        );
        for input in [
            serde_json::json!({ "ref": " " }),
            serde_json::json!({ "ref": 7 }),
            serde_json::json!({ "cursor": {} }),
            serde_json::json!({ "target": "document" }),
            serde_json::json!({ "target": "range" }),
            serde_json::json!({ "target": "page", "range": "C1:C2" }),
            serde_json::json!({ "range": " " }),
        ] {
            let tool = parse_tool("content.read", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "content.read"),
                "{input} parsed to {tool:?}"
            );
        }
    }

    #[test]
    fn content_edit_parses_a_proposal_and_echoes_it() {
        let input = serde_json::json!({
            "ref": "r-1",
            "op": "replace",
            "value": "shorter",
            "mode": "propose"
        });
        let tool = parse_tool("content.edit", &input);
        assert_eq!(tool.name(), "content.edit");
        let TweakieTool::ContentEdit { request } = &tool else {
            panic!("content.edit parsed to {tool:?}");
        };
        assert_eq!(request.reference, ContentRef("r-1".into()));
        assert_eq!(request.op, EditOp::Replace);
        assert_eq!(request.value, "shorter");
        assert_eq!(request.mode, EditMode::Propose);
        assert_eq!(request.expected_version, None);
        assert_eq!(request.proposal_id, None);
        assert_eq!(tool_input(&tool), input);
    }

    #[test]
    fn null_optional_fields_parse_as_absent() {
        let read = parse_tool(
            "content.read",
            &serde_json::json!({ "workspace": null, "ref": null, "cursor": null, "range": null }),
        );
        assert_eq!(
            read,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: None,
                cursor: None,
            }
        );
        let edit = parse_tool(
            "content.edit",
            &serde_json::json!({
                "ref": "r-1",
                "op": "replace",
                "value": "x",
                "mode": "apply",
                "proposal_id": "proposal-1",
                "expected_version": null
            }),
        );
        let TweakieTool::ContentEdit { request } = &edit else {
            panic!("content.edit parsed to {edit:?}");
        };
        assert_eq!(request.expected_version, None);
        assert_eq!(request.proposal_id.as_deref(), Some("proposal-1"));
    }

    #[test]
    fn content_edit_parses_an_apply_naming_its_prior_read() {
        let tool = parse_tool(
            "content.edit",
            &serde_json::json!({
                "ref": "r-1",
                "op": "insert",
                "value": "more",
                "mode": "apply",
                "expected_version": version("p:2", "h-1")
            }),
        );
        let TweakieTool::ContentEdit { request } = &tool else {
            panic!("content.edit parsed to {tool:?}");
        };
        assert_eq!(
            request.expected_version,
            Some(TargetVersion {
                workspace_id: WorkspaceId("w-1".into()),
                document_id: contracts::DocumentId("d-1".into()),
                target_anchor: contracts::TargetAnchor("p:2".into()),
                target_hash: contracts::TargetHash("h-1".into()),
            })
        );
        assert!(tool_input(&tool)["expected_version"].is_object());

        let staged = parse_tool(
            "content.edit",
            &serde_json::json!({
                "ref": "r-1",
                "op": "replace",
                "value": "x",
                "mode": "apply",
                "proposal_id": "proposal-1"
            }),
        );
        let TweakieTool::ContentEdit { request } = &staged else {
            panic!("content.edit parsed to {staged:?}");
        };
        assert_eq!(request.proposal_id.as_deref(), Some("proposal-1"));
        assert_eq!(tool_input(&staged)["proposal_id"], "proposal-1");
    }

    #[test]
    fn content_edit_parses_an_insert_position_and_defaults_to_before() {
        let after = parse_tool(
            "content.edit",
            &serde_json::json!({
                "ref": "r-1", "op": "insert", "value": "x", "mode": "propose",
                "position": "after"
            }),
        );
        let TweakieTool::ContentEdit { request } = &after else {
            panic!("content.edit parsed to {after:?}");
        };
        assert_eq!(request.position, InsertPosition::After);
        assert_eq!(tool_input(&after)["position"], "after");

        let default = parse_tool(
            "content.edit",
            &serde_json::json!({ "ref": "r-1", "op": "insert", "value": "x", "mode": "propose" }),
        );
        let TweakieTool::ContentEdit { request } = &default else {
            panic!("content.edit parsed to {default:?}");
        };
        assert_eq!(request.position, InsertPosition::Before);
        assert_eq!(tool_input(&default)["position"], "before");
    }

    #[test]
    fn a_malformed_content_edit_is_unknown() {
        for input in [
            serde_json::json!({}),
            serde_json::json!({ "ref": "r-1", "op": "replace", "value": "x" }),
            serde_json::json!({ "ref": "r-1", "op": "move", "value": "x", "mode": "propose" }),
            serde_json::json!({
                "ref": "r-1", "op": "insert", "value": "x", "mode": "propose", "position": "caret"
            }),
            serde_json::json!({ "ref": "r-1", "op": "replace", "value": 7, "mode": "propose" }),
            serde_json::json!({ "ref": " ", "op": "replace", "value": "x", "mode": "propose" }),
            serde_json::json!({
                "ref": "r-1", "op": "replace", "value": "x", "mode": "apply",
                "expected_version": { "workspace_id": "w-1" }
            }),
            serde_json::json!({
                "ref": "r-1", "op": "replace", "value": "x", "mode": "apply",
                "expected_version": {
                    "workspace_id": "w-1", "document_id": "d-1",
                    "target_anchor": "p:1", "target_hash": ""
                }
            }),
            serde_json::json!({
                "ref": "r-1", "op": "replace", "value": "x", "mode": "propose",
                "expected_version": {
                    "workspace_id": "w-1", "document_id": "d-1",
                    "target_anchor": "p:1", "target_hash": "h-1", "revision": "rev-2"
                }
            }),
        ] {
            let tool = parse_tool("content.edit", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "content.edit"),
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
                scope: SnapshotScope::BoundWindow,
                background: false,
            }
        );
        assert_eq!(snapshot.name(), "desktop.snapshot");
        assert_eq!(
            tool_input(&snapshot),
            serde_json::json!({ "scope": "bound-window", "background": false })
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
                },
                background: false,
            }
        );
        assert_eq!(
            tool_input(&read),
            serde_json::json!({ "snapshot": "s-1", "node": "uia-rt:1.2", "background": false })
        );

        let windows = parse_tool("desktop.windows", &serde_json::json!({}));
        assert_eq!(windows, TweakieTool::DesktopWindows);
        assert_eq!(windows.name(), "desktop.windows");
        assert_eq!(tool_input(&windows), serde_json::json!({}));
    }

    #[test]
    fn a_function_name_spelling_parses_to_the_catalog_tool() {
        assert_eq!(function_name("desktop.windows"), "desktop_windows");
        assert_eq!(function_name("fetch URL"), "fetch_URL");
        assert_eq!(function_name(&"x".repeat(80)).len(), 64);
        assert_eq!(
            parse_function("desktop_windows", &serde_json::json!({})),
            TweakieTool::DesktopWindows
        );
        assert_eq!(
            parse_function("content.read", &serde_json::json!({ "ref": "r-1" })).name(),
            "content.read"
        );
    }

    #[test]
    fn a_background_read_is_explicit_and_kept() {
        let snapshot = parse_tool(
            "desktop.snapshot",
            &serde_json::json!({ "scope": "bound-window", "background": true }),
        );
        assert!(
            matches!(&snapshot, TweakieTool::DesktopSnapshot { background, .. } if *background),
            "{snapshot:?}"
        );
        assert_eq!(tool_input(&snapshot)["background"], true);

        let read = parse_tool(
            "desktop.read",
            &serde_json::json!({ "snapshot": "s-1", "node": "n-1", "background": true }),
        );
        assert!(
            matches!(&read, TweakieTool::DesktopRead { background, .. } if *background),
            "{read:?}"
        );
        assert_eq!(tool_input(&read)["background"], true);
    }

    #[test]
    fn a_contradictory_or_malformed_background_request_is_refused() {
        for (name, input) in [
            // A foreground scope names whatever window is in front; background names the bound
            // window. Sending both is ambiguous.
            (
                "desktop.snapshot",
                serde_json::json!({ "scope": "foreground", "background": true }),
            ),
            (
                "desktop.snapshot",
                serde_json::json!({ "scope": "bound-window", "background": "yes" }),
            ),
            (
                "desktop.read",
                serde_json::json!({ "snapshot": "s-1", "node": "n-1", "background": 1 }),
            ),
        ] {
            let tool = parse_tool(name, &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name: seen, .. } if seen == name),
                "{input} parsed to {tool:?}"
            );
        }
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
    fn desktop_act_parses_into_a_node_request_and_echoes_its_arguments() {
        let input = serde_json::json!({
            "verb": "invoke",
            "target": { "node": { "snapshot": "s-1", "node": "uia-rt:1.2" } },
            "args": {},
            "mode": "inline",
        });
        let tool = parse_tool("desktop.act", &input);
        assert_eq!(tool.name(), "desktop.act");
        let TweakieTool::DesktopAct { request, mode } = &tool else {
            panic!("desktop.act parsed to {tool:?}");
        };
        assert_eq!(*mode, contracts::ActMode::Inline);
        assert_eq!(request.verb, "invoke");
        assert_eq!(
            request.target,
            Some(contracts::ActionTarget::Node(NodeRef {
                snapshot: contracts::SnapshotId("s-1".into()),
                node: contracts::NodeId("uia-rt:1.2".into()),
            }))
        );
        assert_eq!(tool_input(&tool), input);
    }

    #[test]
    fn an_incomplete_or_malformed_desktop_act_is_unknown() {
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
            let tool = parse_tool("desktop.act", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "desktop.act"),
                "{input} parsed to {tool:?}"
            );
        }
    }

    #[test]
    fn an_omitted_mode_is_inline_and_a_named_one_is_kept() {
        let target = serde_json::json!({ "node": { "snapshot": "s-1", "node": "n-1" } });
        let inline = parse_tool(
            "desktop.act",
            &serde_json::json!({ "verb": "invoke", "target": target }),
        );
        assert!(
            matches!(&inline, TweakieTool::DesktopAct { mode, .. } if *mode == contracts::ActMode::Inline),
            "{inline:?}"
        );
        let background = parse_tool(
            "desktop.act",
            &serde_json::json!({ "verb": "invoke", "target": target, "mode": "background" }),
        );
        let TweakieTool::DesktopAct { mode, .. } = &background else {
            panic!("desktop.act parsed to {background:?}");
        };
        assert_eq!(*mode, contracts::ActMode::Background);
        assert_eq!(tool_input(&background)["mode"], "background");

        // One mode covers the whole batch, and it is echoed on the batch call.
        let batch = parse_tool(
            "desktop.act",
            &serde_json::json!({
                "steps": [
                    { "verb": "invoke", "target": target },
                    { "verb": "toggle", "target": target },
                ],
                "mode": "background",
            }),
        );
        let TweakieTool::DesktopActBatch { mode, .. } = &batch else {
            panic!("desktop.act parsed to {batch:?}");
        };
        assert_eq!(*mode, contracts::ActMode::Background);
        assert_eq!(tool_input(&batch)["mode"], "background");
    }

    #[test]
    fn an_unknown_or_non_string_mode_is_refused_never_inferred() {
        let target = serde_json::json!({ "node": { "snapshot": "s-1", "node": "n-1" } });
        for mode in [
            serde_json::json!("foreground"),
            serde_json::json!("Inline"),
            serde_json::json!(""),
            serde_json::json!(1),
            serde_json::json!(null),
            serde_json::json!(["inline"]),
        ] {
            let input = serde_json::json!({ "verb": "invoke", "target": target, "mode": mode });
            let tool = parse_tool("desktop.act", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "desktop.act"),
                "{input} parsed to {tool:?}"
            );
        }
        let batch = parse_tool(
            "desktop.act",
            &serde_json::json!({
                "steps": [
                    { "verb": "invoke", "target": target },
                    { "verb": "toggle", "target": target },
                ],
                "mode": "quiet",
            }),
        );
        assert!(
            matches!(&batch, TweakieTool::Unknown { .. }),
            "a batch with an unknown mode parsed to {batch:?}"
        );
    }

    #[test]
    fn a_mode_outside_its_declared_place_is_refused_not_dropped() {
        let target = serde_json::json!({ "node": { "snapshot": "s-1", "node": "n-1" } });
        for input in [
            // A step cannot choose its own mode; the batch has one.
            serde_json::json!({
                "steps": [
                    { "verb": "invoke", "target": target, "mode": "background" },
                    { "verb": "toggle", "target": target },
                ],
            }),
            // A misspelt call-level key would otherwise be dropped and run inline.
            serde_json::json!({ "verb": "invoke", "target": target, "Mode": "background" }),
            // Any other key outside the declared shape is refused the same way.
            serde_json::json!({ "verb": "invoke", "target": target, "quietly": true }),
            serde_json::json!({
                "steps": [
                    { "verb": "invoke", "target": target, "why": "background" },
                    { "verb": "toggle", "target": target },
                ],
            }),
        ] {
            let tool = parse_tool("desktop.act", &input);
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == "desktop.act"),
                "{input} parsed to {tool:?}"
            );
        }
    }

    #[test]
    fn the_old_names_are_not_offered() {
        for retired in ["act", "context.expand", "context.hunt"] {
            let tool = parse_tool(
                retired,
                &serde_json::json!({ "handle": "h-1", "goal": "save" }),
            );
            assert!(
                matches!(&tool, TweakieTool::Unknown { name, .. } if name == retired),
                "{retired} parsed to {tool:?}"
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
                problem: "`web.search` is not a tool this run offers".into(),
            }
        );
        // Echoed unchanged, so the provider can match the call it made.
        assert_eq!(unknown.name(), "web.search");
        assert_eq!(tool_input(&unknown), serde_json::json!({ "q": "x" }));

        let malformed = parse_tool("content.read", &serde_json::json!({ "ref": 1 }));
        assert!(
            matches!(malformed, TweakieTool::Unknown { ref name, .. } if name == "content.read")
        );
        // A valid but unexpected object is echoed unchanged; only non-object text falls back.
        assert_eq!(tool_input(&malformed), serde_json::json!({ "ref": 1 }));
        let broken = TweakieTool::Unknown {
            name: "content.read".into(),
            input: "{not json".into(),
            problem: "test".into(),
        };
        assert_eq!(tool_input(&broken), serde_json::json!({}));
        let scalar = TweakieTool::Unknown {
            name: "content.read".into(),
            input: "42".into(),
            problem: "test".into(),
        };
        assert_eq!(tool_input(&scalar), serde_json::json!({}));
    }

    #[test]
    fn a_malformed_edit_names_the_arguments_to_correct() {
        let tool = parse_tool(
            "content.edit",
            &serde_json::json!({ "ref": "r-1", "mode": "apply", "proposal_id": "proposal-1" }),
        );
        let TweakieTool::Unknown { problem, .. } = tool else {
            panic!("the call parsed to {tool:?}");
        };
        assert!(problem.contains("`op`"), "{problem}");
        assert!(problem.contains("`value`"), "{problem}");
        assert!(
            problem.contains("proposal's own"),
            "an apply by proposal says to send its fields: {problem}"
        );

        let tool = parse_tool(
            "content.edit",
            &serde_json::json!({ "ref": "r-1", "op": "append", "value": "x", "mode": "apply",
                                 "expected_version": version("a", "h") }),
        );
        let TweakieTool::Unknown { problem, .. } = tool else {
            panic!("the call parsed to {tool:?}");
        };
        assert!(
            problem.contains("`op` must be `replace` or `insert`"),
            "{problem}"
        );

        let tool = parse_tool(
            "content.edit",
            &serde_json::json!({ "ref": "r-1", "op": "replace", "value": "x", "mode": "apply" }),
        );
        assert!(
            matches!(&tool, TweakieTool::ContentEdit { request } if request.mode == EditMode::Apply),
            "an apply without a version still parses; the handler names the missing read: {tool:?}"
        );
    }
}
