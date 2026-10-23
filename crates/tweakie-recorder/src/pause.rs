//! Pauses recording during Secure Input and on lock (ADR-0003, Privacy). While paused the buffer
//! is cleared and nothing is recorded. The deny list comes later (#100).

use tweakie_contracts::{Issue, IssueKind};
use tweakie_driver::{DriverError, PauseReason};

/// The note a snapshot carries while recording is paused.
pub(crate) fn issue(reason: PauseReason) -> Issue {
    let why = match reason {
        PauseReason::SecureInput => "a password field is active",
        PauseReason::ScreenLocked => "the screen is locked",
    };
    Issue::new(
        IssueKind::PermissionDenied,
        format!("recent activity paused: {why}"),
    )
}

/// The note while the driver cannot say when to pause, so nothing is recorded.
pub(crate) fn unavailable(error: &DriverError) -> Issue {
    let kind = match error {
        DriverError::Unsupported { .. } => IssueKind::Unsupported,
        _ => IssueKind::Failed,
    };
    Issue::new(
        kind,
        format!(
            "recent activity is not recording: it cannot tell when a password field or the lock \
             screen is up ({error})"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_notes_say_why() {
        assert_eq!(
            issue(PauseReason::SecureInput).message,
            "recent activity paused: a password field is active"
        );
        assert_eq!(
            issue(PauseReason::ScreenLocked).kind,
            IssueKind::PermissionDenied
        );
    }
}
