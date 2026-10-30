use std::fmt;

use serde::{Deserialize, Serialize};

/// Why part of a result is missing: today's `ContextPacket::capture_issues`, generalised
/// (spec §6 rule 8). Every stage returns what it has plus an `Issue` for what it lacks; a short
/// note the user can read, never a hard failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub kind: IssueKind,
    pub message: String,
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
}

impl Issue {
    pub fn new(kind: IssueKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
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
