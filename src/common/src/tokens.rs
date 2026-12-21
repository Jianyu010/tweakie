//! The one token basis the probe assembler and the runtime's context engine share
//! (#109, #301, #404).
//!
//! Text accounting is in quarters so one rule drives both an estimate and a truncation length:
//! Latin text packs about four characters into a token, and a non-ASCII character (CJK, emoji)
//! costs about one token. The basis is calibrated on the evaluation set (#15), not a tokenizer,
//! so it is stable and cheap; every lane must price text with it or its figures stop being
//! comparable. Images are priced from their real dimensions by the spec's `w × h / 750` rule
//! (§2.5), so every lane must price them with [`image_tokens`] for the same reason.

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

/// What an image of `width × height` pixels costs in tokens (§2.5): one token per 750 pixels,
/// rounded up. A 1512×982 display costs 1980; an 800×600 crop costs 640.
///
/// `None` when either dimension is zero — an image from older media, or a capture that could not
/// say its size. The caller then documents its fallback instead of pricing it as an empty image.
pub fn image_tokens(width: u32, height: u32) -> Option<u64> {
    if width == 0 || height == 0 {
        return None;
    }
    Some((u64::from(width) * u64::from(height)).div_ceil(PIXELS_PER_IMAGE_TOKEN))
}

/// Pixels per token for an image, the spec's `w × h / 750` denominator (§2.5).
pub const PIXELS_PER_IMAGE_TOKEN: u64 = 750;

/// The quarter budget a token budget buys.
fn budget_quarters(tokens: usize) -> usize {
    tokens.saturating_mul(QUARTERS_PER_TOKEN as usize)
}

/// The longest prefix of `text` that fits `tokens`, and whether text remains.
pub fn take_prefix(text: &str, tokens: usize) -> (&str, bool) {
    let budget = budget_quarters(tokens);
    let mut used = 0;
    for (at, c) in text.char_indices() {
        let cost = char_quarters(c) as usize;
        if used + cost > budget {
            return (&text[..at], true);
        }
        used += cost;
    }
    (text, false)
}

/// The longest suffix of `text` that fits `tokens`, and whether text remains before it.
pub fn take_suffix(text: &str, tokens: usize) -> (&str, bool) {
    let budget = budget_quarters(tokens);
    let mut used = 0;
    let mut start = text.len();
    for (at, c) in text.char_indices().rev() {
        let cost = char_quarters(c) as usize;
        if used + cost > budget {
            break;
        }
        used += cost;
        start = at;
    }
    (&text[start..], start > 0)
}

/// The longest window starting at `start` that fits `tokens`, as `[start, end)` char indices.
pub fn window_forward(chars: &[char], start: usize, tokens: usize) -> (usize, usize) {
    let start = start.min(chars.len());
    let budget = budget_quarters(tokens);
    let mut used = 0;
    let mut end = start;
    while end < chars.len() {
        let cost = char_quarters(chars[end]) as usize;
        if used + cost > budget {
            break;
        }
        used += cost;
        end += 1;
    }
    (start, end)
}

/// The longest window ending at `end` that fits `tokens`, as `[start, end)` char indices.
pub fn window_backward(chars: &[char], end: usize, tokens: usize) -> (usize, usize) {
    let end = end.min(chars.len());
    let budget = budget_quarters(tokens);
    let mut used = 0;
    let mut start = end;
    while start > 0 {
        let cost = char_quarters(chars[start - 1]) as usize;
        if used + cost > budget {
            break;
        }
        used += cost;
        start -= 1;
    }
    (start, end)
}

/// A window centred on `at` with half the budget before it, then the rest after it. Any budget
/// left over after the end of the text is spent before `at` so a selection near the tail still
/// carries a full window.
pub fn window_around(chars: &[char], at: usize, tokens: usize) -> (usize, usize) {
    let at = at.min(chars.len());
    let budget = budget_quarters(tokens);
    let half = budget / 2;
    let mut used = 0;
    let mut start = at;
    while start > 0 {
        let cost = char_quarters(chars[start - 1]) as usize;
        if used + cost > half {
            break;
        }
        used += cost;
        start -= 1;
    }
    let mut end = at;
    while end < chars.len() {
        let cost = char_quarters(chars[end]) as usize;
        if used + cost > budget {
            break;
        }
        used += cost;
        end += 1;
    }
    while start > 0 {
        let cost = char_quarters(chars[start - 1]) as usize;
        if used + cost > budget {
            break;
        }
        used += cost;
        start -= 1;
    }
    (start, end)
}

/// The character offset of `needle` in `text` when the trimmed needle occurs exactly once.
/// `None` for an empty needle or when it occurs zero or several times, overlapping repeats
/// included: a repeated match does not name one anchor.
pub fn unique_anchor(text: &str, needle: &str) -> Option<usize> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let mut found = None;
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find(needle) {
        let at = search_from + offset;
        if found.is_some() {
            return None;
        }
        found = Some(at);
        // Advance one character past this match's start so an overlapping repeat is counted.
        let step = text[at..].chars().next().map_or(1, char::len_utf8);
        search_from = at + step;
    }
    found.map(|at| text[..at].chars().count())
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

    /// The spec's worked examples, plus the rounding edge: a partial token is still a token.
    #[test]
    fn an_image_costs_one_token_per_750_pixels_rounded_up() {
        assert_eq!(image_tokens(1512, 982), Some(1_980));
        assert_eq!(image_tokens(800, 600), Some(640));
        assert_eq!(image_tokens(1, 1), Some(1));
        assert_eq!(image_tokens(750, 1), Some(1));
        assert_eq!(image_tokens(751, 1), Some(2));
        // A multi-display capture larger than 4K stays well inside `u64` and `u32` products.
        assert_eq!(image_tokens(7_680, 4_320), Some(44_237));
    }

    #[test]
    fn an_image_without_dimensions_has_no_price() {
        assert_eq!(image_tokens(0, 982), None);
        assert_eq!(image_tokens(1512, 0), None);
        assert_eq!(image_tokens(0, 0), None);
    }

    /// The same budget buys four ASCII characters per token or one CJK character per token.
    #[test]
    fn a_prefix_and_suffix_spend_the_same_budget_by_script() {
        assert_eq!(take_prefix("abcdefgh", 2), ("abcdefgh", false));
        assert_eq!(take_prefix("abcdefghi", 2), ("abcdefgh", true));
        assert_eq!(take_prefix("中文测试", 2), ("中文", true));
        assert_eq!(take_prefix("", 2), ("", false));

        assert_eq!(take_suffix("abcdefgh", 2), ("abcdefgh", false));
        assert_eq!(take_suffix("xabcdefgh", 2), ("abcdefgh", true));
        assert_eq!(take_suffix("中文测试", 2), ("测试", true));
        assert_eq!(take_suffix("", 2), ("", false));
    }

    #[test]
    fn a_window_never_splits_a_character_and_counts_the_budget_once() {
        let text: Vec<char> = "abc中文def".chars().collect();
        assert_eq!(window_forward(&text, 0, 2), (0, 4));
        assert_eq!(window_forward(&text, 3, 2), (3, 5));
        assert_eq!(window_backward(&text, text.len(), 2), (4, 8));
        assert_eq!(window_backward(&text, 3, 2), (0, 3));
        assert_eq!(window_forward(&text, 0, 0), (0, 0));
        assert_eq!(window_backward(&text, 0, 2), (0, 0));
    }

    #[test]
    fn a_centred_window_keeps_the_anchor_and_fills_a_short_tail() {
        let text: Vec<char> = "aaaa bbbb cccc dddd eeee".chars().collect();
        let (start, end) = window_around(&text, 10, 6);
        assert!(start < 10, "some context before the anchor");
        assert!(end > 10, "the anchor itself is included");
        assert!(end - start <= 24, "six tokens at one quarter per char");

        let near_tail = window_around(&text, text.len() - 1, 6);
        assert_eq!(near_tail.1, text.len());
        assert_eq!(near_tail.0, text.len() - 24);
    }

    #[test]
    fn a_unique_anchor_needs_exactly_one_non_empty_match() {
        assert_eq!(unique_anchor("before 中 middle 中", "中"), None);
        assert_eq!(unique_anchor("before middle after", "  middle  "), Some(7));
        assert_eq!(unique_anchor("中 before middle", "middle"), Some(9));
        assert_eq!(unique_anchor("before middle", "absent"), None);
        assert_eq!(unique_anchor("before middle", "   "), None);
        // Overlapping repeats are more than one occurrence.
        assert_eq!(unique_anchor("ababab", "abab"), None);
        assert_eq!(unique_anchor("aaa", "aa"), None);
    }
}
