//! Usage accounting for model calls (context supply v2, §7.1): counts only, never content.
//!
//! A [`UsageRecord`] is one call, kept in memory for the session's recent list; a
//! [`UsageBucket`] is the persisted aggregate for one `(hour, mode)` pair, so an hourly token
//! budget survives a restart. Nothing here names a question, a title, a URL or a document.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Which part of the product spent the call.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum UsageMode {
    /// A user-initiated dialogue turn.
    #[default]
    Dialogue,
    /// The cat's proactive look (not built yet).
    Proactive,
}

/// What caused the call. Recorded so thresholds can be tuned from data rather than guesses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageTrigger {
    /// The ask hotkey or panel submit.
    #[default]
    Hotkey,
    /// The scheduled look found the interval was due.
    Baseline,
}

/// How the call ended, from the user's point of view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageOutcome {
    /// The model produced an answer or a bubble.
    Spoke,
    /// The call ended in a tool call: a step-by-step round that asked for a tool and said
    /// nothing visible. It is real work, not the model choosing to stay quiet.
    Tool,
    /// The model chose to stay quiet.
    #[default]
    Silent,
    /// The provider failed.
    Error,
    /// The local budget refused the call.
    OverBudget,
}

/// One model call. Details live in memory only; the persisted ledger keeps [`UsageBucket`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// When the call finished.
    pub at: SystemTime,
    pub mode: UsageMode,
    pub trigger: UsageTrigger,
    /// The provider/model id, when the caller knows it. Never a prompt or a response.
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Input tokens served from a provider cache, when reported.
    pub cached_tokens: u64,
    /// Images sent with the call.
    pub images: u64,
    /// How many characters of visible text were sent. A length, never the text.
    pub body_chars: u64,
    pub outcome: UsageOutcome,
    pub latency_ms: u64,
}

impl Default for UsageRecord {
    fn default() -> Self {
        Self {
            at: SystemTime::UNIX_EPOCH,
            mode: UsageMode::default(),
            trigger: UsageTrigger::default(),
            model: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            images: 0,
            body_chars: 0,
            outcome: UsageOutcome::default(),
            latency_ms: 0,
        }
    }
}

/// The persisted aggregate for one hour and mode. One row per `(hour, mode)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBucket {
    /// Unix seconds at the start of the hour (UTC), truncated to the hour.
    pub hour: u64,
    pub mode: UsageMode,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub images: u64,
    pub spoke: u64,
    /// Calls that ended in a tool call without visible text (step-by-step rounds).
    pub tool: u64,
    pub silent: u64,
    pub errors: u64,
    /// Calls the local budget refused. They spend no tokens and do not count as calls.
    pub over_budget: u64,
}

impl UsageBucket {
    /// Tokens charged against an hourly budget (cached input still counts as input).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_sums_input_and_output_without_saturation_regret() {
        let bucket = UsageBucket {
            input_tokens: 812,
            output_tokens: 28,
            ..UsageBucket::default()
        };
        assert_eq!(bucket.total_tokens(), 840);
        let huge = UsageBucket {
            input_tokens: u64::MAX,
            output_tokens: 1,
            ..UsageBucket::default()
        };
        assert_eq!(huge.total_tokens(), u64::MAX);
    }

    #[test]
    fn records_serialize_as_counts_only() {
        let record = UsageRecord {
            body_chars: 400,
            ..UsageRecord::default()
        };
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"body_chars\":400"));
        assert!(json.contains("\"mode\":\"dialogue\""));
        assert!(!json.contains("question"));
        assert!(!json.contains("url"));
    }
}
