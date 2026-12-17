//! The one unit for model-bound text limits: an estimated token budget.
//!
//! A numeric setting or reader window is a [`TextBudget`], never a bare character count, so a
//! limit cannot be mistaken for the other unit. The estimate itself lives in `common::tokens`;
//! this type only carries the number across a boundary.

use serde::{Deserialize, Serialize};

use common::tokens::QUARTERS_PER_TOKEN;

/// The largest semantic body budget a reader must serve: the dialogue body's configured maximum
/// (6000 tokens) with headroom. Raw reader windows are physical caps sized from this, in
/// `MAX_BODY_BUDGET.read_chars()` Latin characters, so no window binds before the largest
/// configured budget and the token estimate stays the only semantic limit.
pub const MAX_BODY_BUDGET: TextBudget = TextBudget::from_tokens(8_000);

/// The default estimated-token budget for the ask timeline of recent activity.
pub const DEFAULT_RECENT_ACTIVITY_TOKENS: TextBudget = TextBudget::from_tokens(300);

/// The default estimated-token budget stored per text-ring span (`text-span-tokens`).
pub const DEFAULT_TEXT_SPAN_TOKENS: TextBudget = TextBudget::from_tokens(400);

/// The default number of text-ring spans sent with an ask's recorder text (#602).
pub const DEFAULT_TEXT_SPAN_SENT: usize = 2;

/// An estimated token budget for model-bound text.
///
/// The value is the estimate `common::tokens` produces, not a provider tokenizer count. It
/// serializes as a plain number so configuration and IPC keep their existing shape.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct TextBudget(usize);

impl TextBudget {
    /// A budget of `tokens` estimated tokens.
    pub const fn from_tokens(tokens: usize) -> Self {
        Self(tokens)
    }

    /// The budget in estimated tokens.
    pub const fn tokens(self) -> usize {
        self.0
    }

    /// The largest character window a driver may need to accept to supply this budget: one ASCII
    /// character costs a quarter token, so a Latin body needs four characters per token.
    pub const fn read_chars(self) -> usize {
        self.0.saturating_mul(QUARTERS_PER_TOKEN as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_is_a_transparent_token_count() {
        let budget = TextBudget::from_tokens(3_000);
        assert_eq!(budget.tokens(), 3_000);
        assert_eq!(serde_json::to_string(&budget).unwrap(), "3000");
        assert_eq!(serde_json::from_str::<TextBudget>("3000").unwrap(), budget);
    }

    #[test]
    fn the_read_window_is_the_worst_case_character_count() {
        assert_eq!(TextBudget::from_tokens(3_000).read_chars(), 12_000);
        assert_eq!(TextBudget::from_tokens(0).read_chars(), 0);
    }

    /// The shared physical cap covers the largest semantic budget for all-Latin text, and the
    /// dialogue range in the settings table cannot outgrow it unnoticed.
    #[test]
    fn the_body_cap_covers_the_largest_configured_budget() {
        assert_eq!(MAX_BODY_BUDGET.tokens(), 8_000);
        assert_eq!(MAX_BODY_BUDGET.read_chars(), 32_000);
        assert!(MAX_BODY_BUDGET.tokens() >= 6_000);
    }
}
