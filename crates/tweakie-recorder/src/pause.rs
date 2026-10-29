//! Pauses recording during Secure Input and on lock (ADR-0003, Privacy). While paused the buffer
//! is cleared and nothing is recorded. An excluded app (#164) does not pause: it leaves no name
//! or input, and its pixels are left out by the driver.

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

/// The note while the app in front is excluded, or cannot be identified against the list (#164).
/// It never names the app: the note itself is context.
pub(crate) fn excluded() -> Issue {
    Issue::new(
        IssueKind::PermissionDenied,
        "recent activity: the frontmost app is excluded or cannot be identified, so its name and \
         input are left out",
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
        assert_eq!(
            excluded().message,
            "recent activity: the frontmost app is excluded or cannot be identified, so its name \
             and input are left out"
        );
        assert_eq!(excluded().kind, IssueKind::PermissionDenied);
    }
}
