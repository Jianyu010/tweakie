//! Pauses recording during Secure Input and on lock (ADR-0003, Privacy). While paused the buffer
//! is cleared and nothing is recorded. The deny list comes later (#100).

use tweakie_contracts::{Issue, IssueKind};
use tweakie_driver::PauseReason;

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
