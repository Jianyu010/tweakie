//! Pauses recording during Secure Input, on lock and for a denied app (ADR-0003, Privacy). While
//! paused the buffer is cleared and nothing is recorded.

use tweakie_common::one_line;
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

/// The note while the app in front is on the user's deny list.
pub(crate) fn denied(name: Option<&str>, id: Option<&str>) -> Issue {
    let app = name
        .and_then(app_label)
        .or_else(|| id.and_then(app_label))
        .unwrap_or_else(|| "the frontmost app".into());
    Issue::new(
        IssueKind::PermissionDenied,
        format!("recent activity paused: {app} is on your deny list"),
    )
}

/// A window/app name or id as one sanitized line, or `None` when nothing readable is left.
fn app_label(value: &str) -> Option<String> {
    let value = one_line(value, 80);
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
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
            denied(Some("Bank"), None).message,
            "recent activity paused: Bank is on your deny list"
        );
        assert_eq!(
            denied(None, Some("com.bank.app")).message,
            "recent activity paused: com.bank.app is on your deny list"
        );
    }
}
