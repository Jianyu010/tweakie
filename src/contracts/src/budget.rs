use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What a call may spend (spec §6 rule 9). Every facade call takes one and a callee never spends
/// more than it was given; `None` means no limit on that axis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub time: Option<Duration>,
    pub tokens: Option<u64>,
    /// Model and API cost, in millionths of a US dollar.
    pub cost_micro_usd: Option<u64>,
    /// Actions on the user's screen (the Tweaker's budget).
    pub actions: Option<u32>,
}
