//! Why a Chromium DevTools Protocol read did not complete.

use contracts::{Issue, IssueKind};

/// A CDP transport failure. The caller turns this into an [`Issue`] with
/// [`CdpError::issue`]; nothing here panics or logs page content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdpError {
    /// This platform has no controlled-browser channel.
    Unsupported,
    /// The caller cancelled while the channel was reading.
    Cancelled,
    /// A hard deadline expired before the browser answered.
    Timeout,
    /// The browser, endpoint or evaluation failed. The text is a short diagnostic, never page
    /// content.
    Failed(String),
}

impl CdpError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }

    /// The note a reader or tool reports for this failure.
    pub fn issue(&self, operation: &str) -> Issue {
        match self {
            Self::Unsupported => Issue::new(
                IssueKind::Unsupported,
                format!("{operation} is not supported on this platform"),
            ),
            Self::Cancelled => Issue::new(
                IssueKind::Cancelled,
                format!("{operation} was cancelled; its partial result was dropped"),
            ),
            Self::Timeout => Issue::new(
                IssueKind::OverBudget,
                format!("{operation} did not finish before its deadline"),
            ),
            Self::Failed(message) => {
                Issue::new(IssueKind::Failed, format!("{operation} failed: {message}"))
            }
        }
    }
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("not supported on this platform"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Timeout => f.write_str("timed out"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CdpError {}

impl From<std::io::Error> for CdpError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_failure_keeps_its_contract_kind() {
        assert_eq!(
            CdpError::Unsupported.issue("cdp").kind,
            IssueKind::Unsupported
        );
        assert_eq!(CdpError::Cancelled.issue("cdp").kind, IssueKind::Cancelled);
        assert_eq!(CdpError::Timeout.issue("cdp").kind, IssueKind::OverBudget);
        assert_eq!(
            CdpError::failed("connection closed").issue("cdp").kind,
            IssueKind::Failed
        );
    }
}
