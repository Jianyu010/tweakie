use std::fmt;

use serde::{Deserialize, Serialize};

use crate::evidence::EvidenceHandle;

/// Why part of a result is missing: today's `ContextPacket::capture_issues`, generalised
/// (spec §6 rule 8). Every stage returns what it has plus an `Issue` for what it lacks; a short
/// note the user can read, never a hard failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub kind: IssueKind,
    pub message: String,
    /// The item this issue is about, when it is about one: a truncated or dropped item keeps
    /// the handle it was cached under, so `context.expand` can still return it whole (#4, slice
    /// E). None for an issue that is not about a cached item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<EvidenceHandle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IssueKind {
    /// Not built yet, or not on this platform.
    Unsupported,
    /// The OS or the user's policy said no.
    PermissionDenied,
    /// A call was made and failed.
    Failed,
    /// The budget ran out first.
    OverBudget,
    /// The caller cancelled.
    Cancelled,
    /// A higher tier was unavailable, empty or unsure; the next one was used instead (#4).
    Downgraded,
    /// A drill-down handle outlived the evidence cache (#4).
    Expired,
    /// A reference names no single stable target (P5): the node has no stable identity, or a
    /// duplicate identity matches more than one node. Callers must not map it by position.
    Ambiguous,
}

impl Issue {
    pub fn new(kind: IssueKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            handle: None,
        }
    }

    /// The issue is about the item cached under `handle`.
    pub fn with_handle(mut self, handle: EvidenceHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// `"<operation> is not supported yet"`, the note an unbuilt facade method returns.
    pub fn unsupported(operation: &str) -> Self {
        Self::new(
            IssueKind::Unsupported,
            format!("{operation} is not supported yet"),
        )
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Issue {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_is_a_short_note() {
        let issue = Issue::unsupported("hunt");
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert_eq!(issue.to_string(), "hunt is not supported yet");
    }

    #[test]
    fn an_issue_about_an_item_names_its_handle() {
        let issue = Issue::new(IssueKind::OverBudget, "dropped")
            .with_handle(EvidenceHandle("h-1-2".into()));
        let json = serde_json::to_string(&issue).unwrap();
        assert!(json.contains(r#""handle":"h-1-2""#), "{json}");
        assert_eq!(serde_json::from_str::<Issue>(&json).unwrap(), issue);
        // An issue written before the field, or one not about an item, has no handle.
        let plain: Issue = serde_json::from_str(r#"{"kind":"failed","message":"x"}"#).unwrap();
        assert_eq!(plain.handle, None);
    }

    #[test]
    fn serializes_as_a_value() {
        let json = serde_json::to_string(&Issue::unsupported("act")).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"unsupported","message":"act is not supported yet"}"#
        );
        assert_eq!(
            serde_json::from_str::<Issue>(&json).unwrap(),
            Issue::unsupported("act")
        );
    }
}
