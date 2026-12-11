//! The content protocol (W): what a bounded read returns and what an edit names.
//!
//! A read returns [`ContentNode`]s carrying an opaque [`ContentRef`] and the [`TargetVersion`]
//! that ref is bound to. The model never parses or builds a ref; it passes back the one it was
//! given. The version is the target slice only — workspace, document, anchor and hash — so an
//! edit elsewhere in the same document does not invalidate a proposal, while an edit at the
//! target does. The document revision is diagnostic and takes no part in invalidation.
//!
//! Nothing here executes or authorizes anything: these are the values an adapter produces and
//! the model echoes back. `Unsupported` and `Unknown` are ordinary outcomes at the tool
//! boundary, not exceptions.

use serde::{Deserialize, Serialize};

/// A workspace the ask is bound to. Opaque: shared code compares and echoes it, never parses it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkspaceId(pub String);

/// The document, message thread or page inside a workspace. Opaque.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DocumentId(pub String);

/// Where the target slice sits inside the document. Its spelling is the adapter's business;
/// shared code only compares it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetAnchor(pub String);

/// A hash of the target slice's text, so an edit between read and write is detectable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetHash(pub String);

/// The validation tuple a read returns and an edit must echo back. A ref is valid only while
/// this matches the current read of the same slice (R5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetVersion {
    pub workspace_id: WorkspaceId,
    pub document_id: DocumentId,
    pub target_anchor: TargetAnchor,
    pub target_hash: TargetHash,
}

impl TargetVersion {
    /// Whether two reads address the same unchanged slice. The document revision is not part of
    /// the tuple, so a change there alone does not make a ref stale. A malformed version on
    /// either side never matches, even though two equally blank versions compare equal.
    pub fn matches(&self, other: &Self) -> bool {
        self.is_well_formed() && other.is_well_formed() && self == other
    }

    /// Every part names the slice: an empty or blank part is a malformed version, not a match
    /// for anything.
    pub fn is_well_formed(&self) -> bool {
        [
            &self.workspace_id.0,
            &self.document_id.0,
            &self.target_anchor.0,
            &self.target_hash.0,
        ]
        .into_iter()
        .all(|part| !part.trim().is_empty())
    }
}

/// The model-facing reference to a node. Opaque by construction: it is returned by a read and
/// passed back unchanged; nothing shared or model-side interprets its spelling.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentRef(pub String);

/// What kind of thing a node is. Text, table, message and button nodes share one protocol; only
/// kind and declared actions differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    /// A whole editable document, such as a Word file.
    Document,
    TextRange,
    Paragraph,
    Table,
    Cell,
    Slide,
    Message,
    Thread,
    Page,
    Field,
    Button,
    Link,
}

impl ContentKind {
    /// The serde name, so an evidence block spells a kind exactly as the protocol does.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::TextRange => "text_range",
            Self::Paragraph => "paragraph",
            Self::Table => "table",
            Self::Cell => "cell",
            Self::Slide => "slide",
            Self::Message => "message",
            Self::Thread => "thread",
            Self::Page => "page",
            Self::Field => "field",
            Self::Button => "button",
            Self::Link => "link",
        }
    }
}

/// The part of the workspace a read targets when it names no ref or cursor. The default is the
/// current selection; a paragraph or the current page is an explicit choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentTarget {
    Selection,
    Paragraph,
    Page,
    /// The whole region a grid workspace reports holding content, such as a spreadsheet's used
    /// range. Word-like workspaces have no region target.
    Region,
}

impl ContentTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Paragraph => "paragraph",
            Self::Page => "page",
            Self::Region => "region",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "selection" => Some(Self::Selection),
            "paragraph" => Some(Self::Paragraph),
            "page" => Some(Self::Page),
            "region" => Some(Self::Region),
            _ => None,
        }
    }
}

/// A node's typed value. `text` is the plain rendering; the value carries the structured form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentValue {
    Text(String),
    Formula(String),
    RichText(String),
}

/// What a node allows. v1: read, replace, insert; invoke and send come with v2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentAction {
    Read,
    Replace,
    Insert,
}

impl ContentAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Replace => "replace",
            Self::Insert => "insert",
        }
    }
}

/// The channel a read actually used. A receipt records it; the model never chooses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentSource {
    Api,
    Com,
    Dom,
    Ax,
    Uia,
    Input,
}

impl ContentSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Com => "com",
            Self::Dom => "dom",
            Self::Ax => "ax",
            Self::Uia => "uia",
            Self::Input => "input",
        }
    }
}

/// One bounded read result. `revision` is for display and diagnosis only; it is not part of
/// [`TargetVersion`] and never invalidates a ref.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentNode {
    #[serde(rename = "ref")]
    pub reference: ContentRef,
    pub kind: ContentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<ContentValue>,
    pub actions: Vec<ContentAction>,
    pub version: TargetVersion,
    pub source: ContentSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ContentNode>,
}

impl ContentNode {
    /// Whether the node declares this action. A caller must refuse an undeclared one instead of
    /// blind-trying it.
    pub fn declares(&self, action: ContentAction) -> bool {
        self.actions.contains(&action)
    }
}

/// Where the caret and selection sit in the workspace, in the adapter's own position units.
/// Metadata only: the text is a separate, bounded read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSelection {
    /// The selection start; equal to `end` for a collapsed selection.
    pub start: u32,
    /// The selection end, one past the last selected unit.
    pub end: u32,
    /// The caret's position where the channel reports the active end; a channel that only sees
    /// a normalized range reports the selection end, so a backward selection reads as its end.
    pub caret: u32,
}

/// What `workspace.current` returns: the bound workspace's identity and state, never its body
/// text. `dirty` is `None` when the app could not report it; `secure` is conservative — an
/// unknown protection state is reported as secure, so no write capability is offered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceInfo {
    pub workspace_id: WorkspaceId,
    pub document_id: DocumentId,
    pub kind: ContentKind,
    /// A display name the app reports, when it is not already the document id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    pub secure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<WorkspaceSelection>,
    /// The current location inside the workspace as the app names it, such as an Excel sheet.
    /// Display metadata only; the location's contents are a separate bounded read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// The current selection as the app addresses it, such as an Excel range address, when the
    /// channel reports an address instead of numeric offsets. Metadata only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_address: Option<String>,
    /// The region the app reports holding content, such as an Excel used range. Metadata only;
    /// no cell contents are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_region: Option<String>,
    pub actions: Vec<ContentAction>,
    pub source: ContentSource,
}

impl WorkspaceInfo {
    /// Whether the adapter declared this action for the workspace.
    pub fn declares(&self, action: ContentAction) -> bool {
        self.actions.contains(&action)
    }
}

/// How an edit is asked for. A proposal has no external effect; an apply writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditMode {
    Propose,
    Apply,
}

impl EditMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Propose => "propose",
            Self::Apply => "apply",
        }
    }
}

/// What an edit does to the target span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditOp {
    Replace,
    Insert,
}

impl EditOp {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Insert => "insert",
        }
    }

    /// The node action an edit with this op needs declared.
    pub const fn action(self) -> ContentAction {
        match self {
            Self::Replace => ContentAction::Replace,
            Self::Insert => ContentAction::Insert,
        }
    }
}

/// Where an insert lands relative to the referenced slice. The default is `Before`, the
/// original semantics; `After` writes at the slice's end and needs no caret anchor (#546).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    #[default]
    Before,
    After,
}

impl InsertPosition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// One edit request as the model sent it. An apply must name the read it is based on, either as
/// `expected_version` or as a runtime-held `proposal_id`; a request naming neither is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentEditRequest {
    #[serde(rename = "ref")]
    pub reference: ContentRef,
    pub op: EditOp,
    pub value: String,
    pub mode: EditMode,
    /// For `insert`: where the value lands relative to the slice. Ignored by `replace`.
    #[serde(default)]
    pub position: InsertPosition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<TargetVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
}

/// Why an edit request cannot run. A refusal is an outcome the model reads, not an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditRequestRefusal {
    /// An apply names neither `expected_version` nor a non-blank `proposal_id`.
    MissingVersion,
    /// An apply carries an `expected_version` with a blank part. It is refused wherever the
    /// request was built, not only where the JSON was parsed.
    MalformedVersion,
}

impl EditRequestRefusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::MissingVersion => {
                "an apply edit must name the read it is based on, as expected_version or \
                 proposal_id"
            }
            Self::MalformedVersion => {
                "the expected_version of an apply edit must name a workspace, document, anchor \
                 and hash"
            }
        }
    }
}

impl ContentEditRequest {
    /// The first reason this request cannot run, if any.
    pub fn refusal(&self) -> Option<EditRequestRefusal> {
        if self.mode != EditMode::Apply {
            return None;
        }
        if let Some(version) = &self.expected_version
            && !version.is_well_formed()
        {
            return Some(EditRequestRefusal::MalformedVersion);
        }
        if self.expected_version.is_none()
            && !self
                .proposal_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
        {
            return Some(EditRequestRefusal::MissingVersion);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(anchor: &str, hash: &str) -> TargetVersion {
        TargetVersion {
            workspace_id: WorkspaceId("w-1".into()),
            document_id: DocumentId("d-1".into()),
            target_anchor: TargetAnchor(anchor.into()),
            target_hash: TargetHash(hash.into()),
        }
    }

    fn node(version: TargetVersion) -> ContentNode {
        ContentNode {
            reference: ContentRef("r-1".into()),
            kind: ContentKind::Paragraph,
            text: Some("hello".into()),
            value: None,
            actions: vec![ContentAction::Read, ContentAction::Replace],
            version,
            source: ContentSource::Com,
            revision: None,
            children: Vec::new(),
        }
    }

    #[test]
    fn a_ref_is_valid_only_while_its_target_version_matches() {
        let read = version("paragraph:3", "h-1");
        // An edit at the target changes the hash (and possibly the anchor): the ref goes stale.
        assert!(!read.matches(&version("paragraph:3", "h-2")));
        assert!(!read.matches(&version("paragraph:4", "h-1")));
        // A read of the same unchanged slice matches.
        assert!(read.matches(&version("paragraph:3", "h-1")));
        // The document revision is not part of the tuple: a node whose revision changed still
        // matches, because an unrelated edit elsewhere never invalidates this ref.
        let mut edited_elsewhere = node(read.clone());
        edited_elsewhere.revision = Some("rev-2".into());
        assert!(edited_elsewhere.version.matches(&read));
    }

    #[test]
    fn a_blank_version_part_is_malformed() {
        assert!(version("paragraph:3", "h-1").is_well_formed());
        assert!(!version(" ", "h-1").is_well_formed());
        assert!(!version("paragraph:3", "").is_well_formed());
    }

    #[test]
    fn a_blank_part_is_not_a_match_for_another_blank_part() {
        // Equality alone would accept two equally malformed versions; `matches` refuses a
        // malformed side, so no caller can treat one as a valid prior read.
        assert_eq!(version("", ""), version("", ""));
        assert!(!version("", "").is_well_formed());
        assert!(!version("", "").matches(&version("", "")));
        assert!(!version("p:1", "h-1").matches(&version("", "")));
    }

    #[test]
    fn a_version_rejects_unknown_or_missing_fields() {
        let json = serde_json::json!({
            "workspace_id": "w-1",
            "document_id": "d-1",
            "target_anchor": "p:1",
            "target_hash": "h-1",
            "document_revision": "rev-9"
        });
        assert!(serde_json::from_value::<TargetVersion>(json).is_err());
        let json = serde_json::json!({
            "workspace_id": "w-1",
            "document_id": "d-1",
            "target_anchor": "p:1"
        });
        assert!(serde_json::from_value::<TargetVersion>(json).is_err());
    }

    #[test]
    fn an_undeclared_action_is_refused() {
        let mut node = node(version("p:1", "h-1"));
        assert!(node.declares(ContentAction::Replace));
        assert!(!node.declares(ContentAction::Insert));
        node.actions.push(ContentAction::Insert);
        assert!(node.declares(ContentAction::Insert));
    }

    #[test]
    fn an_apply_must_name_the_read_it_is_based_on() {
        let base = ContentEditRequest {
            reference: ContentRef("r-1".into()),
            op: EditOp::Replace,
            value: "new".into(),
            mode: EditMode::Apply,
            position: InsertPosition::Before,
            expected_version: None,
            proposal_id: None,
        };
        assert_eq!(base.refusal(), Some(EditRequestRefusal::MissingVersion));
        let blank = ContentEditRequest {
            proposal_id: Some("  ".into()),
            ..base.clone()
        };
        assert_eq!(blank.refusal(), Some(EditRequestRefusal::MissingVersion));
        let staged = ContentEditRequest {
            proposal_id: Some("proposal-1".into()),
            ..base.clone()
        };
        assert_eq!(staged.refusal(), None);
        let named = ContentEditRequest {
            expected_version: Some(version("p:1", "h-1")),
            ..base.clone()
        };
        assert_eq!(named.refusal(), None);
        // A malformed version is refused wherever the request was built, not only when parsed.
        let malformed = ContentEditRequest {
            expected_version: Some(version("", "h-1")),
            proposal_id: Some("proposal-1".into()),
            ..base.clone()
        };
        assert_eq!(
            malformed.refusal(),
            Some(EditRequestRefusal::MalformedVersion)
        );
        // A proposal has no external effect, so it needs no prior read.
        let propose = ContentEditRequest {
            mode: EditMode::Propose,
            ..base
        };
        assert_eq!(propose.refusal(), None);
    }

    #[test]
    fn workspace_metadata_round_trips_and_declares_only_its_actions() {
        let info = WorkspaceInfo {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("doc-1".into()),
            kind: ContentKind::Document,
            label: Some("Document1".into()),
            dirty: None,
            secure: true,
            selection: Some(WorkspaceSelection {
                start: 4,
                end: 4,
                caret: 4,
            }),
            location: None,
            selection_address: None,
            used_region: None,
            actions: vec![ContentAction::Read],
            source: ContentSource::Com,
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["kind"], "document");
        assert_eq!(json["selection"]["caret"], 4);
        assert!(
            json.get("dirty").is_none(),
            "an unknown dirty state is omitted"
        );
        assert!(
            json.get("location").is_none(),
            "an unreported location is omitted"
        );
        assert_eq!(serde_json::from_value::<WorkspaceInfo>(json).unwrap(), info);
        assert!(info.declares(ContentAction::Read));
        assert!(!info.declares(ContentAction::Replace));
    }

    #[test]
    fn workspace_metadata_carries_an_addressed_location_and_region() {
        let info = WorkspaceInfo {
            workspace_id: WorkspaceId("excel".into()),
            document_id: DocumentId("workbook-1".into()),
            kind: ContentKind::Document,
            label: None,
            dirty: Some(true),
            secure: false,
            selection: None,
            location: Some("Sheet1".into()),
            selection_address: Some("$B$2:$D$8".into()),
            used_region: Some("$A$1:$F$120".into()),
            actions: vec![ContentAction::Read],
            source: ContentSource::Com,
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["location"], "Sheet1");
        assert_eq!(json["selection_address"], "$B$2:$D$8");
        assert_eq!(json["used_region"], "$A$1:$F$120");
        assert_eq!(serde_json::from_value::<WorkspaceInfo>(json).unwrap(), info);
    }

    #[test]
    fn as_str_spells_a_value_exactly_as_serde_does() {
        for kind in [
            ContentKind::Document,
            ContentKind::TextRange,
            ContentKind::Paragraph,
            ContentKind::Table,
            ContentKind::Cell,
            ContentKind::Slide,
            ContentKind::Message,
            ContentKind::Thread,
            ContentKind::Page,
            ContentKind::Field,
            ContentKind::Button,
            ContentKind::Link,
        ] {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::String(kind.as_str().into())
            );
        }
        for action in [
            ContentAction::Read,
            ContentAction::Replace,
            ContentAction::Insert,
        ] {
            assert_eq!(
                serde_json::to_value(action).unwrap(),
                serde_json::Value::String(action.as_str().into())
            );
        }
        for source in [
            ContentSource::Api,
            ContentSource::Com,
            ContentSource::Dom,
            ContentSource::Ax,
            ContentSource::Uia,
            ContentSource::Input,
        ] {
            assert_eq!(
                serde_json::to_value(source).unwrap(),
                serde_json::Value::String(source.as_str().into())
            );
        }
        for mode in [EditMode::Propose, EditMode::Apply] {
            assert_eq!(
                serde_json::to_value(mode).unwrap(),
                serde_json::Value::String(mode.as_str().into())
            );
        }
        for op in [EditOp::Replace, EditOp::Insert] {
            assert_eq!(
                serde_json::to_value(op).unwrap(),
                serde_json::Value::String(op.as_str().into())
            );
        }
        assert_eq!(EditOp::Replace.action(), ContentAction::Replace);
        assert_eq!(EditOp::Insert.action(), ContentAction::Insert);
    }

    #[test]
    fn an_insert_position_is_before_unless_named() {
        assert_eq!(InsertPosition::default(), InsertPosition::Before);
        assert_eq!(InsertPosition::Before.as_str(), "before");
        assert_eq!(InsertPosition::After.as_str(), "after");
        assert_eq!(
            serde_json::to_value(InsertPosition::After).unwrap(),
            serde_json::json!("after")
        );
        assert_eq!(
            serde_json::from_str::<InsertPosition>("\"before\"").unwrap(),
            InsertPosition::Before
        );
    }

    #[test]
    fn a_node_round_trips_with_its_opaque_ref() {
        let node = node(version("p:1", "h-1"));
        let json = serde_json::to_string(&node).unwrap();
        assert!(json.contains(r#""ref":"r-1""#));
        assert_eq!(serde_json::from_str::<ContentNode>(&json).unwrap(), node);
    }
}
