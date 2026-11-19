//! The one text-token basis the probe assembler and the runtime's context engine share
//! (#109, #301).
//!
//! Accounting is in quarters so one rule drives both an estimate and a truncation length: Latin
//! text packs about four characters into a token, and a non-ASCII character (CJK, emoji) costs
//! about one token. The basis is calibrated on the evaluation set (#15), not a tokenizer, so it
//! is stable and cheap; every lane must price text with it or its figures stop being comparable.

/// A Latin character's cost in quarter tokens.
pub const QUARTERS_PER_TOKEN: u64 = 4;

/// What `text` costs in tokens, rounding a partial token up.
pub fn text_tokens(text: &str) -> u64 {
    text_quarters(text).div_ceil(QUARTERS_PER_TOKEN)
}

/// A character's cost in quarters: Latin text packs four characters into a token; CJK, emoji and
/// other non-ASCII characters cost about one token each.
pub fn char_quarters(c: char) -> u64 {
    if c.is_ascii() { 1 } else { QUARTERS_PER_TOKEN }
}

fn text_quarters(text: &str) -> u64 {
    text.chars().map(char_quarters).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The convention both crates rely on: four Latin characters per token, one token per
    /// non-ASCII character, with the sum rounded up once at the end.
    #[test]
    fn the_shared_basis_covers_ascii_cjk_and_mixed_text() {
        for (text, tokens) in [
            ("", 0),
            ("a", 1),
            ("abcd", 1),
            ("abcde", 2),
            ("abcdefgh", 2),
            ("中文", 2),
            ("中文测试", 4),
            ("中文测试abcdefgh", 6),
            ("a中", 2),
            ("😀", 1),
        ] {
            assert_eq!(text_tokens(text), tokens, "{text:?}");
        }
    }

    #[test]
    fn a_character_costs_a_quarter_or_a_whole_token() {
        assert_eq!(char_quarters('a'), 1);
        assert_eq!(char_quarters(' '), 1);
        assert_eq!(char_quarters('中'), QUARTERS_PER_TOKEN);
        assert_eq!(char_quarters('😀'), QUARTERS_PER_TOKEN);
    }
}
