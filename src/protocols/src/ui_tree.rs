//! The UI tree as the context compiler's first tier (#105, part of #4): the tree a driver reads
//! becomes one `Evidence` item the assembler can rank, budget and fence.
//!
//! The text is deliberately compact: one line per element, two spaces per level, the normalized
//! role first, then the name, bounds, a text field's value, and focus or disabled state. Snapshot
//! lines additionally carry the node's stable id, its reported platform state and its semantic
//! actions, for an executor to reference. Element names and values come from other apps and their
//! pages, so the evidence is `Trust::Untrusted` (spec §6 rule 10); fencing is the assembler's job.

use std::time::{Duration, Instant, SystemTime};

use contracts::{
    Budget, CaptureMethod, Confidence, Evidence, EvidenceContent, EvidenceHandle, Issue, IssueKind,
    Provenance, Redaction, RedactionStatus, Tier, Trust,
};
use driver::{DriverError, NodeActionKind, OsDriver, UiNode, UiRole, UiTreeRequest};

/// The hardened upper bound on one block. The caller's token budget is the assembler's job; this
/// only keeps one huge tree from producing an unbounded string.
pub(crate) const MAX_TEXT_CHARS: usize = 20_000;

/// Per-name and per-value caps: a provider-supplied string never fills the block on its own. The
/// name cap is shared with the scroll-to verbs, which match names in the same rendered form.
const MAX_NAME_CHARS: usize = driver::SNAPSHOT_NAME_CHARS;
const MAX_VALUE_CHARS: usize = 320;
/// An identity is echoed for `desktop.read`; a provider-supplied automation id is capped too.
const MAX_ID_CHARS: usize = 160;

/// Appended when the character cap stops the walk, leaving the result within [`MAX_TEXT_CHARS`].
const TRUNCATED: &str = "… ui tree truncated";

/// Read the foreground window's UI tree through `driver` and wrap it as evidence.
///
/// `handle` is minted by the caller; the evidence cache resolves it. Errors become an [`Issue`]
/// with the driver's message, never a hard failure (spec §6 rule 8).
pub fn ui_tree_evidence(
    driver: &dyn OsDriver,
    request: &UiTreeRequest,
    handle: EvidenceHandle,
) -> Result<Evidence, Issue> {
    let started = Instant::now();
    let tree = driver.ui_tree(request).map_err(issue_from)?;
    let rendered = render(&tree);
    let elapsed = started.elapsed();
    // A tree the character cap stopped is partial: say so rather than presenting it as a
    // complete read (#4 reads this to decide whether another tier is worth trying). The driver
    // does not report whether its own `max_depth`/`max_nodes` stopped the walk, so only this
    // cap is visible here.
    let confidence = if rendered.truncated {
        Confidence::Low
    } else {
        Confidence::High
    };
    Ok(evidence_from(
        tree.name.as_deref(),
        rendered.text,
        handle,
        confidence,
        elapsed,
    ))
}

fn evidence_from(
    window_title: Option<&str>,
    text: String,
    handle: EvidenceHandle,
    confidence: Confidence,
    elapsed: Duration,
) -> Evidence {
    Evidence {
        handle,
        tier: Tier::UiTree,
        content: EvidenceContent::Text(text),
        provenance: Provenance {
            tool: "ui_tree".into(),
            source: window_title
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned),
            at: SystemTime::now(),
            method: CaptureMethod::UiTree,
            confidence,
        },
        trust: Trust::Untrusted,
        redaction: Redaction {
            status: RedactionStatus::None,
        },
        cost: Budget {
            time: Some(elapsed),
            ..Budget::default()
        },
        // The assembler estimates text itself (#109); the tree's producer does not price it.
        estimate_tokens: None,
    }
}

pub(crate) fn issue_from(error: DriverError) -> Issue {
    let kind = match &error {
        DriverError::Unsupported { .. } => IssueKind::Unsupported,
        DriverError::PermissionDenied(_) => IssueKind::PermissionDenied,
        // A stale capture binding is not a platform failure (#418).
        DriverError::Expired { .. } => IssueKind::Expired,
        DriverError::Skipped { .. } => IssueKind::Downgraded,
        DriverError::Ambiguous { .. } => IssueKind::Ambiguous,
        DriverError::HotKeyTaken(_) | DriverError::Os { .. } => IssueKind::Failed,
    };
    Issue::new(kind, error.to_string())
}

/// Render a tree for the generic accessible-text reader (#240): the same bounded text
/// [`ui_tree_evidence`] uses, plus whether the character cap cut it.
pub(crate) fn render_text(root: &UiNode) -> (String, bool) {
    let rendered = render(root);
    (rendered.text, rendered.truncated)
}

/// Render a tree for `desktop.snapshot` (P5): the reader's bounded text plus each node's stable
/// identity, so the model can name a node in `desktop.read`. A node with no stable identity is
/// printed `(unaddressable)` and must not be referenced. The identity is escaped and capped like
/// any other provider-supplied string.
pub fn render_snapshot_tree(root: &UiNode) -> (String, bool) {
    let rendered = render_with(root, true);
    (rendered.text, rendered.truncated)
}

/// One node as the `desktop.snapshot` line a model can reference, without indentation, or
/// `None` when the node carries nothing a model could use. Snapshot results use this exact
/// form, so the escaping and `(unaddressable)` rules stay in one place.
pub fn render_snapshot_line(node: &UiNode) -> Option<String> {
    line_for(node, true)
}

/// The rendered block, and whether the character cap stopped the walk before the tree ended.
struct Rendered {
    text: String,
    truncated: bool,
}

/// Render the tree one line per element, children indented two spaces, within the cap.
fn render(root: &UiNode) -> Rendered {
    render_with(root, false)
}

fn render_with(root: &UiNode, include_ids: bool) -> Rendered {
    let mut text = String::new();
    let mut chars = 0;
    let mut truncated = false;
    write_node(root, 0, &mut text, &mut chars, &mut truncated, include_ids);
    if truncated {
        text.push_str(TRUNCATED);
        text.push('\n');
    }
    Rendered { text, truncated }
}

fn write_node(
    node: &UiNode,
    depth: usize,
    out: &mut String,
    chars: &mut usize,
    truncated: &mut bool,
    include_ids: bool,
) {
    if *truncated {
        return;
    }
    if let Some(line) = line_for(node, include_ids) {
        let indent = "  ".repeat(depth);
        let line_chars = indent.chars().count() + line.chars().count() + 1;
        let limit = MAX_TEXT_CHARS - TRUNCATED.chars().count() - 1;
        if *chars + line_chars > limit {
            *truncated = true;
            return;
        }
        out.push_str(&indent);
        out.push_str(&line);
        out.push('\n');
        *chars += line_chars;
    }
    for child in &node.children {
        write_node(child, depth + 1, out, chars, truncated, include_ids);
        if *truncated {
            return;
        }
    }
}

/// One element as a line, or `None` for a leaf that carries nothing a model could use (an
/// unnamed icon, a spacer pane).
fn line_for(node: &UiNode, include_ids: bool) -> Option<String> {
    let name = node
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let value = if node.role == UiRole::TextField {
        node.value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    } else {
        None
    };
    if name.is_none()
        && value.is_none()
        && node.bounds.is_none()
        && !node.focused
        && node.children.is_empty()
    {
        return None;
    }

    let mut line = String::new();
    if include_ids {
        // Only an id that can be copied back verbatim is offered. A fallback, a missing id, or
        // an id that would need escaping or truncation to print is `(unaddressable)`: the model
        // must not be handed a reference that cannot round-trip through `desktop.read` (P5
        // review F3).
        match node
            .id
            .as_ref()
            .filter(|_| !node.id_is_fallback)
            .and_then(|id| snapshot_id_text(&id.0))
        {
            Some(id) => {
                line.push('[');
                line.push_str(&id);
                line.push_str("] ");
            }
            None => line.push_str("(unaddressable) "),
        }
    }
    line.push_str(&format!("{:?}", node.role));
    if node.role == UiRole::Unknown && !node.platform_role.is_empty() {
        line.push(' ');
        line.push_str(&quoted(&node.platform_role, MAX_NAME_CHARS));
    }
    if let Some(name) = name {
        line.push(' ');
        line.push_str(&quoted(name, MAX_NAME_CHARS));
    }
    if let Some(bounds) = node.bounds {
        line.push_str(&format!(
            " [{:.2},{:.2} {:.2}x{:.2}]",
            bounds.x, bounds.y, bounds.width, bounds.height
        ));
    }
    if let Some(value) = value {
        line.push_str(" value=");
        line.push_str(&quoted(value, MAX_VALUE_CHARS));
    }
    // Only snapshot lines carry state and actions, for the executor that references them; the
    // generic reader text stays as before. An absent facet means unknown or unprobed, never a
    // default value, and an empty action set is not "unsupported".
    if include_ids {
        if let Some(selected) = node.state.selected {
            line.push_str(if selected { " selected" } else { " unselected" });
        }
        if let Some(expanded) = node.state.expanded {
            line.push(' ');
            line.push_str(expanded.code());
        }
        if let Some(toggled) = node.state.toggled {
            line.push_str(" toggled=");
            line.push_str(toggled.code());
        }
        // A text field's value is already the line's `value=`; only other nodes add this one.
        if node.role != UiRole::TextField
            && let Some(value) = node.state.value.as_deref()
        {
            line.push_str(" value=");
            line.push_str(&quoted(value, MAX_VALUE_CHARS));
        }
        if !node.actions.is_empty() {
            line.push_str(" actions=");
            line.push_str(&action_codes(&node.actions));
        }
    }
    if node.focused {
        line.push_str(" focused");
    }
    if !node.enabled {
        line.push_str(" disabled");
    }
    Some(line)
}

/// The short comma-separated codes for a node's probed actions.
fn action_codes(actions: &[NodeActionKind]) -> String {
    actions
        .iter()
        .map(|action| action.code())
        .collect::<Vec<_>>()
        .join(",")
}

/// One printable node id, or `None` when printing it would change it: a character that needs
/// escaping, the bracket that closes the reference, or a value beyond the display cap cannot be
/// copied back verbatim. The id is then shown as `(unaddressable)` instead of a reference that
/// fails later.
fn snapshot_id_text(id: &str) -> Option<String> {
    let mut out = String::with_capacity(id.len());
    for character in id.chars() {
        // `char::escape_debug` escapes for a char literal, so it leaves a double quote alone
        // even though `str::escape_debug`, used by the quoting path, would escape it. Reject the
        // quote explicitly so an id is never printed in a form a reader could mis-copy.
        let escaped: String = character.escape_debug().collect();
        if escaped != character.to_string() || matches!(character, '[' | ']' | '"') {
            return None;
        }
        out.push(character);
    }
    // Surrounding whitespace would be read back differently from the raw id, so it is not
    // printable verbatim either.
    (out.trim() == out.as_str() && !out.is_empty() && out.chars().count() <= MAX_ID_CHARS)
        .then_some(out)
}

/// Render one node for `desktop.read` (P5): role, escaped name and value, bounds and state.
/// Provider-supplied text is escaped and capped exactly like the tree renderer, so a node's
/// name or value can never break the line or fill the result. `value_cap` bounds a text field's
/// value; the returned flag says whether any field was clipped.
pub fn render_node_detail(node: &UiNode, value_cap: usize) -> (String, bool) {
    let mut text = format!("role: {:?}\n", node.role);
    let mut truncated = false;
    let (platform, clipped) = quoted_with_clip(&node.platform_role, MAX_NAME_CHARS);
    truncated |= clipped;
    text.push_str(&format!("platform: {platform}\n"));
    if let Some(name) = node.name.as_deref().filter(|name| !name.trim().is_empty()) {
        let (name, clipped) = quoted_with_clip(name, MAX_NAME_CHARS);
        truncated |= clipped;
        text.push_str(&format!("name: {name}\n"));
    }
    if let Some(value) = node.value.as_deref().filter(|value| !value.is_empty()) {
        let (value, clipped) = quoted_with_clip(value, value_cap);
        truncated |= clipped;
        text.push_str(&format!("value: {value}\n"));
    }
    if let Some(bounds) = node.bounds {
        text.push_str(&format!(
            "bounds: {:.2},{:.2} {:.2}x{:.2}\n",
            bounds.x, bounds.y, bounds.width, bounds.height
        ));
    }
    if node.focused {
        text.push_str("focused\n");
    }
    if !node.enabled {
        text.push_str("disabled\n");
    }
    // Known platform state only; an absent facet is unknown and gets no line.
    if let Some(selected) = node.state.selected {
        text.push_str(&format!("selected: {selected}\n"));
    }
    if let Some(expanded) = node.state.expanded {
        text.push_str(&format!("expanded: {}\n", expanded.code()));
    }
    if let Some(toggled) = node.state.toggled {
        text.push_str(&format!("toggled: {}\n", toggled.code()));
    }
    if node.role != UiRole::TextField
        && let Some(value) = node.state.value.as_deref()
    {
        let (value, clipped) = quoted_with_clip(value, value_cap);
        truncated |= clipped;
        text.push_str(&format!("state value: {value}\n"));
    }
    (text, truncated)
}

/// A Rust-quoted string, clipped to `cap` **escaped** characters: control characters expand
/// under `escape_debug`, so capping the raw input first would not bound the emitted string.
fn quoted(text: &str, cap: usize) -> String {
    quoted_with_clip(text, cap).0
}

fn quoted_with_clip(text: &str, cap: usize) -> (String, bool) {
    let mut out = String::with_capacity(cap + 3);
    out.push('"');
    let mut emitted = 0;
    let mut clipped = false;
    for character in text.chars() {
        let mut buffer = [0; 4];
        let escaped: String = character.encode_utf8(&mut buffer).escape_debug().collect();
        let width = escaped.chars().count();
        // A source character's escape is atomic: never emit `\u{1` without its `b}`.
        if emitted + width > cap {
            clipped = true;
            break;
        }
        out.push_str(&escaped);
        emitted += width;
    }
    if clipped {
        out.push('…');
    }
    out.push('"');
    (out, clipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver::{
        DisplayId, ExpandedState, HotKey, Key, Modifiers, NodeId, Permission, Platform, Rect,
        ToggleState,
    };

    fn evidence(tree: UiNode) -> Evidence {
        let elapsed = Duration::from_millis(7);
        let rendered = render(&tree);
        let confidence = if rendered.truncated {
            Confidence::Low
        } else {
            Confidence::High
        };
        evidence_from(
            tree.name.as_deref(),
            rendered.text,
            EvidenceHandle("h1".into()),
            confidence,
            elapsed,
        )
    }

    fn node(role: UiRole, name: &str) -> UiNode {
        UiNode {
            role,
            platform_role: format!("{role:?}"),
            name: Some(name.into()),
            enabled: true,
            ..UiNode::default()
        }
    }

    #[test]
    fn renders_hierarchy_roles_bounds_focus_and_values() {
        let mut root = node(UiRole::Window, "Notes");
        root.bounds = Some(Rect {
            x: 0.1,
            y: 0.2,
            width: 0.5,
            height: 0.6,
        });
        let mut body = node(UiRole::Document, "Body");
        body.focused = true;
        let mut field = node(UiRole::TextField, "Search");
        field.value = Some("tweakie".into());
        body.children.push(field);
        let mut menu = node(UiRole::MenuItem, "File");
        menu.enabled = false;
        root.children = vec![body, menu];

        assert_eq!(
            render(&root).text,
            "Window \"Notes\" [0.10,0.20 0.50x0.60]\n  \
             Document \"Body\" focused\n    \
             TextField \"Search\" value=\"tweakie\"\n  \
             MenuItem \"File\" disabled\n"
        );
    }

    #[test]
    fn node_identity_does_not_change_the_reader_text() {
        let mut without = node(UiRole::Window, "Notes");
        without.children = vec![node(UiRole::Button, "Save")];

        let mut with = without.clone();
        with.id = Some(NodeId("uia-rt:1.2".into()));
        with.children[0].id = Some(NodeId("uia-rt:1.3".into()));
        with.id_is_fallback = false;
        with.children[0].id_is_fallback = false;

        assert_eq!(
            render(&with).text,
            render(&without).text,
            "identity is for references, not for the reader's evidence text"
        );
    }

    #[test]
    fn snapshot_text_shows_stable_ids_and_marks_unreadable_nodes() {
        let mut root = node(UiRole::Window, "Notes");
        root.id = Some(NodeId("uia-rt:1.2".into()));
        let mut stable = node(UiRole::Button, "Save");
        stable.id = Some(NodeId("uia-rt:1.3".into()));
        let mut fallback = node(UiRole::StaticText, "Line 1");
        fallback.id = Some(NodeId("position:r/1".into()));
        fallback.id_is_fallback = true;
        root.children = vec![stable, fallback];

        let (text, truncated) = render_snapshot_tree(&root);
        assert!(!truncated);
        assert!(text.contains("[uia-rt:1.2] Window \"Notes\""), "{text}");
        assert!(text.contains("[uia-rt:1.3] Button \"Save\""), "{text}");
        assert!(
            text.contains("(unaddressable) StaticText \"Line 1\""),
            "{text}"
        );
        // The reader's own text stays identity-free.
        assert!(!render(&root).text.contains("uia-rt"));
    }

    #[test]
    fn snapshot_offers_only_identities_that_round_trip_verbatim() {
        let mut root = node(UiRole::Window, "Notes");
        root.id = Some(NodeId("uia-rt:1.2".into()));
        let mut ids = Vec::new();
        for (name, id) in [
            ("Quoted", "ax:a\"b".to_string()),
            ("Newline", "ax:a\nb".to_string()),
            ("Bracket", "ax:a]b".to_string()),
            ("Long", "x".repeat(MAX_ID_CHARS + 1)),
        ] {
            let mut child = node(UiRole::Button, name);
            child.id = Some(NodeId(id));
            ids.push(child);
        }
        root.children = ids;

        let (text, truncated) = render_snapshot_tree(&root);
        assert!(!truncated);
        // An identity that printing would change is unreadable, exactly like a fallback.
        assert!(!text.contains("ax:"), "{text}");
        assert_eq!(text.matches("(unaddressable) Button").count(), 4, "{text}");
    }

    #[test]
    fn snapshot_shows_probed_actions_and_leaves_an_unprobed_set_empty() {
        let mut root = node(UiRole::Window, "Notes");
        root.id = Some(NodeId("uia-rt:1.2".into()));
        let mut button = node(UiRole::Button, "Save");
        button.id = Some(NodeId("uia-rt:1.3".into()));
        button.actions = vec![NodeActionKind::Invoke, NodeActionKind::Value];
        let mut check = node(UiRole::CheckBox, "Bold");
        check.id = Some(NodeId("uia-rt:1.4".into()));
        check.actions = vec![NodeActionKind::Toggle];
        root.children = vec![button, check];

        let (text, truncated) = render_snapshot_tree(&root);
        assert!(!truncated);
        assert!(text.contains("actions=invoke,value"), "{text}");
        assert!(text.contains("actions=toggle"), "{text}");
        assert!(
            !render(&root).text.contains("actions="),
            "the generic reader text stays free of action metadata"
        );

        let mut unprobed = node(UiRole::Button, "Unknown");
        unprobed.id = Some(NodeId("uia-rt:1.5".into()));
        assert!(
            !render_snapshot_line(&unprobed)
                .unwrap()
                .contains("actions="),
            "an empty set is unknown, not a claim of no actions"
        );
    }

    #[test]
    fn snapshot_shows_reported_state_and_leaves_unknown_facets_out() {
        let mut root = node(UiRole::Window, "Notes");
        root.id = Some(NodeId("uia-rt:2.1".into()));
        let mut check = node(UiRole::CheckBox, "Bold");
        check.id = Some(NodeId("uia-rt:2.2".into()));
        check.state.selected = Some(true);
        check.state.toggled = Some(ToggleState::On);
        let mut tab = node(UiRole::ListItem, "General");
        tab.id = Some(NodeId("uia-rt:2.3".into()));
        tab.state.expanded = Some(ExpandedState::Collapsed);
        let mut combo = node(UiRole::ComboBox, "Size");
        combo.id = Some(NodeId("uia-rt:2.4".into()));
        combo.state.value = Some("Large".into());
        let mut unknown = node(UiRole::Button, "Unknown");
        unknown.id = Some(NodeId("uia-rt:2.5".into()));
        root.children = vec![check, tab, combo, unknown.clone()];

        let (text, truncated) = render_snapshot_tree(&root);
        assert!(!truncated);
        assert!(
            text.contains("CheckBox \"Bold\" selected toggled=on"),
            "{text}"
        );
        assert!(text.contains("ListItem \"General\" collapsed"), "{text}");
        assert!(text.contains("ComboBox \"Size\" value=\"Large\""), "{text}");
        let unknown_line = render_snapshot_line(&unknown).unwrap();
        for facet in [
            " selected",
            " unselected",
            " toggled=",
            " collapsed",
            " expanded",
            " value=",
        ] {
            assert!(
                !unknown_line.contains(facet),
                "an unknown facet is not rendered: {unknown_line}"
            );
        }
        // The generic reader text keeps its previous shape; state is snapshot-only.
        let generic = render(&root).text;
        assert!(!generic.contains("toggled="), "{generic}");
        assert!(!generic.contains(" selected"), "{generic}");
    }

    #[test]
    fn node_detail_lists_only_known_state() {
        let mut check = node(UiRole::CheckBox, "Bold");
        check.state.selected = Some(false);
        check.state.expanded = Some(ExpandedState::PartiallyExpanded);
        check.state.toggled = Some(ToggleState::Indeterminate);
        let (text, truncated) = render_node_detail(&check, 32);
        assert!(!truncated);
        assert!(text.contains("selected: false"), "{text}");
        assert!(text.contains("expanded: partially-expanded"), "{text}");
        assert!(text.contains("toggled: indeterminate"), "{text}");

        let unknown = node(UiRole::Button, "Save");
        let (text, _) = render_node_detail(&unknown, 32);
        for facet in ["selected:", "expanded:", "toggled:", "state value:"] {
            assert!(
                !text.contains(facet),
                "an unknown facet gets no line: {text}"
            );
        }
    }

    #[test]
    fn node_detail_escapes_and_caps_provider_text() {
        let mut field = node(UiRole::TextField, "line\nbreak");
        field.platform_role = "P".repeat(MAX_NAME_CHARS + 50);
        field.value = Some("x".repeat(100));

        let (text, truncated) = render_node_detail(&field, 32);
        assert!(truncated);
        assert!(text.contains("role: TextField"), "{text}");
        // The newline is escaped, not emitted as a line break of its own.
        assert!(text.contains("line\\nbreak"), "{text}");
        assert!(!text.contains("line\nbreak"), "{text}");
        assert!(text.contains('…'), "{text}");
        // A value over the caller's cap is clipped and flagged, never emitted whole.
        let value = text
            .lines()
            .find(|line| line.starts_with("value: "))
            .expect("value line");
        assert_eq!(value.matches('x').count(), 32, "{text}");
        assert!(value.ends_with("…\""), "{text}");
    }

    #[test]
    fn skips_leaf_noise_and_keeps_bounded_lines() {
        let mut root = node(UiRole::Group, "");
        root.children = vec![
            UiNode::default(),             // an empty default tree node
            node(UiRole::Image, ""),       // an unnamed leaf
            node(UiRole::Button, "Close"), // a real control
        ];
        assert_eq!(render(&root).text, "Group\n  Button \"Close\"\n");
    }

    #[test]
    fn names_and_values_are_quoted_and_capped() {
        let long = "a".repeat(MAX_NAME_CHARS + 10);
        let mut root = node(UiRole::TextField, &long);
        root.value = Some("line one\nline two".into());
        let text = render(&root).text;
        assert!(text.contains("\\n"), "{text}");
        assert!(
            !text.contains(&format!("\"{long}\"")),
            "the name was not capped"
        );
        assert!(text.contains('…'), "the cap is marked: {text}");
        assert_eq!(text.matches('"').count(), 4, "two quoted strings: {text}");
    }

    #[test]
    fn the_cap_counts_escaped_characters() {
        // Each ESC renders as `\u{1b}` (six characters), so a raw 160-character name would emit
        // 960 characters if the cap were applied before escaping.
        let mut root = node(UiRole::Button, &"\u{1b}".repeat(MAX_NAME_CHARS));
        root.name = Some("\u{1b}".repeat(MAX_NAME_CHARS));
        let text = render(&root).text;
        let line = text.lines().next().expect("one line");
        let quoted = &line[line.find('"').expect("a quoted name")..];
        assert!(
            quoted.chars().count() <= MAX_NAME_CHARS + 3,
            "{} chars: {quoted}",
            quoted.chars().count()
        );
        assert!(quoted.ends_with("…\""), "{quoted}");
        // Every escape before the ellipsis is complete: each is `\u{1b}` (six characters).
        let body = quoted
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix("…\""))
            .expect("quoted with an ellipsis");
        assert_eq!(body.chars().count() % 6, 0, "split escape: {quoted}");
    }

    #[test]
    fn the_cap_never_splits_an_escape_sequence() {
        // The second ESC does not fit, so it is dropped whole instead of emitting `\u{1`.
        assert_eq!(quoted("\u{1b}\u{1b}", 8), "\"\\u{1b}…\"");
    }

    #[test]
    fn unknown_roles_keep_the_platform_name() {
        let mut root = node(UiRole::Unknown, "Custom");
        root.platform_role = "UIA 50042".into();
        assert_eq!(render(&root).text, "Unknown \"UIA 50042\" \"Custom\"\n");
    }

    #[test]
    fn an_empty_tree_renders_nothing() {
        assert_eq!(render(&UiNode::default()).text, "");
    }

    #[test]
    fn the_text_cap_stops_the_walk_and_marks_it() {
        let mut root = node(UiRole::Group, "Root");
        root.children = (0..2_000)
            .map(|i| node(UiRole::Button, &format!("button {i}")))
            .collect();
        let rendered = render(&root);
        let text = rendered.text;
        assert!(
            text.chars().count() <= MAX_TEXT_CHARS,
            "{} chars",
            text.chars().count()
        );
        assert!(
            text.ends_with(&format!("{TRUNCATED}\n")),
            "truncation is marked"
        );
        assert!(text.contains("Button \"button 0\"\n"));
        assert!(rendered.truncated, "the cap reports itself");
    }

    #[test]
    fn a_capped_tree_is_low_confidence_and_a_whole_one_is_high() {
        let mut capped = node(UiRole::Group, "Root");
        capped.children = (0..2_000)
            .map(|i| node(UiRole::Button, &format!("button {i}")))
            .collect();
        assert_eq!(evidence(capped).provenance.confidence, Confidence::Low);

        let whole = node(UiRole::Window, "Notes");
        assert_eq!(evidence(whole).provenance.confidence, Confidence::High);
    }

    #[test]
    fn evidence_is_untrusted_with_provenance_and_cost() {
        let mut root = node(UiRole::Window, "Notepad");
        root.children = vec![node(UiRole::Document, "Text")];
        let evidence = evidence(root);
        assert_eq!(evidence.handle, EvidenceHandle("h1".into()));
        assert_eq!(evidence.tier, Tier::UiTree);
        assert_eq!(evidence.provenance.tool, "ui_tree");
        assert_eq!(evidence.provenance.source.as_deref(), Some("Notepad"));
        assert_eq!(evidence.provenance.method, CaptureMethod::UiTree);
        assert_eq!(evidence.trust, Trust::Untrusted);
        assert_eq!(evidence.redaction.status, RedactionStatus::None);
        assert_eq!(evidence.estimate_tokens, None);
        assert_eq!(evidence.cost.time, Some(Duration::from_millis(7)));
        let EvidenceContent::Text(text) = evidence.content else {
            panic!("the UI tree is text");
        };
        assert!(text.contains("Window \"Notepad\""));
        assert!(text.contains("Document \"Text\""));
    }

    #[test]
    fn a_missing_title_leaves_the_source_empty() {
        let mut root = node(UiRole::Window, "");
        root.name = None;
        let evidence = evidence(root);
        assert_eq!(evidence.provenance.source, None);
    }

    #[test]
    fn driver_errors_become_issues() {
        let cases = [
            (
                DriverError::unsupported("ui_tree", Platform::MacOs),
                IssueKind::Unsupported,
            ),
            (
                DriverError::PermissionDenied(Permission::Accessibility),
                IssueKind::PermissionDenied,
            ),
            (
                DriverError::Os {
                    operation: "ui_tree",
                    message: "provider hung".into(),
                },
                IssueKind::Failed,
            ),
            (
                DriverError::HotKeyTaken(HotKey {
                    key: Key::Letter('T'),
                    modifiers: Modifiers {
                        control: true,
                        alt: true,
                        ..Modifiers::default()
                    },
                }),
                IssueKind::Failed,
            ),
        ];
        for (error, kind) in cases {
            let issue = issue_from(error.clone());
            assert_eq!(issue.kind, kind, "{error}");
            assert_eq!(issue.message, error.to_string());
        }
    }

    #[test]
    fn unsupported_driver_is_an_unsupported_issue() {
        let request = UiTreeRequest::default();
        let error = ui_tree_evidence(
            &driver::UnsupportedDriver,
            &request,
            EvidenceHandle("h".into()),
        )
        .unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported);
        assert!(error.message.contains("ui_tree"));
    }

    #[test]
    fn the_request_is_forwarded_and_the_tree_is_evidence() {
        use std::sync::Mutex;

        struct Fake(Mutex<Option<UiTreeRequest>>);

        impl OsDriver for Fake {
            fn platform(&self) -> Platform {
                Platform::Windows
            }
            fn permissions(&self) -> Vec<driver::PermissionStatus> {
                vec![]
            }
            fn request_permission(&self, _: Permission) -> driver::Result<()> {
                Ok(())
            }
            fn focused_app(&self) -> driver::Result<driver::FocusedApp> {
                Err(DriverError::unsupported("focused_app", Platform::Windows))
            }
            fn selected_text(
                &self,
                _: Option<&driver::FocusedApp>,
            ) -> driver::Result<Option<String>> {
                Ok(None)
            }
            fn browser_url(&self, _: &driver::FocusedApp) -> driver::Result<Option<String>> {
                Ok(None)
            }
            fn cursor(&self) -> driver::Result<driver::CursorPosition> {
                Ok(driver::CursorPosition {
                    display: DisplayId(1),
                    x: 0.0,
                    y: 0.0,
                })
            }
            fn screenshot(
                &self,
                _: &driver::ScreenshotRequest,
            ) -> driver::Result<driver::Screenshot> {
                Err(DriverError::unsupported("screenshot", Platform::Windows))
            }
            fn ui_tree(&self, request: &UiTreeRequest) -> driver::Result<UiNode> {
                *self.0.lock().unwrap() = Some(*request);
                Ok(UiNode {
                    role: UiRole::Window,
                    platform_role: "Window".into(),
                    name: Some("Notepad".into()),
                    enabled: true,
                    ..UiNode::default()
                })
            }
            fn perform(&self, _: &driver::InputAction) -> driver::Result<()> {
                Ok(())
            }
            fn register_hotkey(
                &self,
                _: driver::HotKey,
                _: driver::HotKeyCallback,
            ) -> driver::Result<driver::HotKeyId> {
                Ok(driver::HotKeyId(1))
            }
            fn unregister_hotkey(&self, _: driver::HotKeyId) -> driver::Result<()> {
                Ok(())
            }
            fn secret_get(&self, _: &str) -> driver::Result<Option<String>> {
                Ok(None)
            }
            fn secret_set(&self, _: &str, _: &str) -> driver::Result<()> {
                Ok(())
            }
            fn secret_delete(&self, _: &str) -> driver::Result<()> {
                Ok(())
            }
        }

        let request = UiTreeRequest {
            max_depth: 5,
            max_nodes: 50,
            ..UiTreeRequest::default()
        };
        let fake = Fake(Mutex::new(None));
        let evidence = ui_tree_evidence(&fake, &request, EvidenceHandle("h2".into())).unwrap();
        assert_eq!(*fake.0.lock().unwrap(), Some(request));
        assert_eq!(evidence.provenance.source.as_deref(), Some("Notepad"));
        assert!(evidence.cost.time.is_some());
    }
}
