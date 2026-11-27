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
}
