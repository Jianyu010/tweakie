//! The append-only audit log: Guard appends through [`AuditPort`](crate::api::AuditPort) and
//! never reads it back. A line carries the decision only: no screen content, title, URL or text.

use std::time::SystemTime;

use contracts::TraceEvent;

/// The box name every Guard audit line carries.
pub(crate) const SOURCE: &str = "guard";

pub(crate) fn event(message: &str) -> TraceEvent {
    TraceEvent {
        at: SystemTime::now(),
        source: SOURCE.into(),
        message: message.into(),
    }
}
