use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// One line of "what Tweakie saw and did" (spec §6 rule 12): the only upward channel, one-way,
/// never control flow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub at: SystemTime,
    /// The box that emitted it, e.g. "hunter.executor".
    pub source: String,
    pub message: String,
}
