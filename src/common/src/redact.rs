//! Mask recognized secrets in text a read may hand the model.
//!
//! Recognition is deliberately narrow, so ordinary prose survives: a private-key block, a token
//! with a well-known prefix, and a `name=value` or `name: value` assignment whose name — as a
//! whole or as an underscore-separated part — says it holds a secret. Over-masking a document
//! would make a read useless; under-masking leaks a credential. This is the one rule set every
//! content lane reuses, so a pattern fixed here is fixed everywhere.

/// The rule name an evidence item reports when this module removed anything.
pub const RULE: &str = "sensitive-pattern";

/// The character offset in masked text of `at`, a character offset into `raw`: mask the raw
/// prefix before `at` and count it, clamped to `masked_chars`. Masking changes length and a
/// prefix cut inside a secret can mask differently, so this only locates a boundary in text
/// that was already masked as a whole; it never leaves a raw secret in the result.
pub fn masked_offset(raw: &str, masked_chars: usize, at: usize) -> usize {
    let prefix: String = raw.chars().take(at).collect();
    let (masked, _) = redact_secrets(&prefix);
    masked.chars().count().min(masked_chars)
}

/// The text with recognized secrets masked, and whether anything was masked.
pub fn redact_secrets(text: &str) -> (String, bool) {
    let mut applied = false;
    let mut current = text.to_owned();
    for mask in [mask_private_keys, mask_tokens, mask_assignments] {
        if let Some(masked) = mask(&current) {
            current = masked;
            applied = true;
        }
    }
    (current, applied)
}

fn mask_private_keys(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    let mut changed = false;
    while let Some(begin) = rest.find("-----BEGIN ") {
        // Only a label that names a private key opens a block to mask; a certificate or PGP
        // header is kept and the search moves past it.
        let label_at = begin + "-----BEGIN ".len();
        let Some(label_len) = rest[label_at..].find("-----") else {
            // A header truncated before its closing dashes cannot be delimited. When the label
            // still names a private key, everything after the marker is key material and is
            // masked to the end, matching the unterminated-block rule above.
            let line_end = rest[label_at..]
                .find(['\r', '\n'])
                .map_or(rest.len(), |at| label_at + at);
            if rest[label_at..line_end].contains("PRIVATE KEY") {
                out.push_str(&rest[..begin]);
                out.push_str("[redacted private key]");
                rest = "";
                changed = true;
            }
            break;
        };
        let after_header = label_at + label_len + "-----".len();
        if !rest[label_at..label_at + label_len].contains("PRIVATE KEY") {
            out.push_str(&rest[..after_header]);
            rest = &rest[after_header..];
            continue;
        }
        // A block with no matching END is masked to the end rather than failed open: a
        // truncated key body is exactly what must not travel in clear text.
        let Some(end_at) = rest[after_header..].find("-----END ") else {
            out.push_str(&rest[..begin]);
            out.push_str("[redacted private key]");
            rest = "";
            changed = true;
            break;
        };
        let end_label_at = after_header + end_at + "-----END ".len();
        let Some(end_label_len) = rest[end_label_at..].find("-----") else {
            out.push_str(&rest[..begin]);
            out.push_str("[redacted private key]");
            rest = "";
            changed = true;
            break;
        };
        if !rest[end_label_at..end_label_at + end_label_len].contains("PRIVATE KEY") {
            out.push_str(&rest[..begin]);
            out.push_str("[redacted private key]");
            rest = "";
            changed = true;
            break;
        }
        let block_end = end_label_at + end_label_len + "-----".len();
        let line_end = rest[block_end..]
            .find('\n')
            .map(|offset| block_end + offset)
            .unwrap_or(rest.len());
        out.push_str(&rest[..begin]);
        out.push_str("[redacted private key]");
        rest = &rest[line_end..];
        changed = true;
    }
    if changed {
        out.push_str(rest);
        Some(out)
    } else {
        None
    }
}

/// Prefixes that only appear on credentials, so matching one is safe.
const TOKEN_PREFIXES: [&str; 12] = [
    "sk-ant-",
    "sk-",
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "AKIA",
    "AIza",
];

/// The shortest body worth masking after a credential prefix.
const MIN_TOKEN_BODY: usize = 16;

fn mask_tokens(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut last = 0;
    let mut i = 0;
    let mut changed = false;
    while i < bytes.len() {
        if !text.is_char_boundary(i) || (i > 0 && is_word_byte(bytes[i - 1])) {
            i += 1;
            continue;
        }
        let Some(prefix) = TOKEN_PREFIXES
            .iter()
            .find(|prefix| text[i..].starts_with(**prefix))
        else {
            i += 1;
            continue;
        };
        let mut end = i + prefix.len();
        while end < bytes.len() && is_token_byte(bytes[end]) {
            end += 1;
        }
        if end - (i + prefix.len()) < MIN_TOKEN_BODY {
            i += 1;
            continue;
        }
        out.push_str(&text[last..i]);
        out.push_str("[redacted token]");
        last = end;
        i = end;
        changed = true;
    }
    if changed {
        out.push_str(&text[last..]);
        Some(out)
    } else {
        None
    }
}

/// Names whose assignment holds a secret. `token` also matches `access_token` at its start, and
/// the boundary check keeps it from matching the tail of a longer name.
const SECRET_NAMES: [&str; 9] = [
    "client_secret",
    "access_token",
    "password",
    "passwd",
    "secret",
    "api_key",
    "apikey",
    "token",
    "pwd",
];

/// Names whose colon form is a credential even when the value is all letters. The generic
/// `token`/`api_key` names stay out, so prose such as "the token: schema is fixed" survives.
const STRONG_SECRET_NAMES: [&str; 6] = [
    "client_secret",
    "access_token",
    "password",
    "passwd",
    "pwd",
    "secret",
];

/// The shortest value worth masking; a prose "token: the" stays as it is.
const MIN_SECRET_LEN: usize = 6;

fn mask_assignments(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut last = 0;
    let mut i = 0;
    let mut changed = false;
    while i < bytes.len() {
        if !text.is_char_boundary(i) || (i > 0 && is_word_byte(bytes[i - 1])) {
            i += 1;
            continue;
        }
        let mut name_end = i;
        while name_end < bytes.len() && is_word_byte(bytes[name_end]) {
            name_end += 1;
        }
        if name_end == i {
            i += 1;
            continue;
        }
        // The whole name or any underscore-separated part may name the secret, so `DB_PASSWORD`
        // and `AWS_SECRET_ACCESS_KEY` are recognized like `password` and `secret` are.
        let name = &lower[i..name_end];
        let parts: Vec<&str> = name.split('_').collect();
        let mut named = SECRET_NAMES.contains(&name);
        let mut strong = STRONG_SECRET_NAMES.contains(&name);
        for window in parts.windows(2) {
            let joined = format!("{}_{}", window[0], window[1]);
            named |= SECRET_NAMES.contains(&joined.as_str());
            strong |= STRONG_SECRET_NAMES.contains(&joined.as_str());
        }
        for part in &parts {
            named |= SECRET_NAMES.contains(part);
            strong |= STRONG_SECRET_NAMES.contains(part);
        }
        if !named {
            i = name_end;
            continue;
        }
        let mut cursor = name_end;
        while cursor < bytes.len() && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
            cursor += 1;
        }
        if cursor >= bytes.len() || (bytes[cursor] != b'=' && bytes[cursor] != b':') {
            i = name_end;
            continue;
        }
        let is_assignment = bytes[cursor] == b'=';
        cursor += 1;
        while cursor < bytes.len() && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
            cursor += 1;
        }
        let quote = bytes
            .get(cursor)
            .copied()
            .filter(|byte| matches!(byte, b'"' | b'\''));
        if quote.is_some() {
            cursor += 1;
        }
        let value_start = cursor;
        while cursor < bytes.len()
            && bytes[cursor] != b'\n'
            && Some(bytes[cursor]) != quote
            && (quote.is_some() || !bytes[cursor].is_ascii_whitespace())
        {
            cursor += 1;
        }
        let value = &bytes[value_start..cursor];
        // Prose writes "token: schema"; a secret value carries a digit, a symbol or quotes, or
        // follows a name that is a credential by itself.
        let looks_secret = quote.is_some()
            || is_assignment
            || strong
            || value
                .iter()
                .any(|byte| byte.is_ascii_digit() || !byte.is_ascii_alphanumeric());
        if value.len() < MIN_SECRET_LEN || !looks_secret {
            i = name_end;
            continue;
        }
        out.push_str(&text[last..value_start]);
        out.push_str("[redacted]");
        last = cursor;
        i = cursor;
        changed = true;
    }
    if changed {
        out.push_str(&text[last..]);
        Some(out)
    } else {
        None
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_text_is_returned_unchanged() {
        for text in [
            "",
            "Quarterly report draft",
            "the token: schema is fixed",
            "password rules are in the appendix",
        ] {
            assert_eq!(redact_secrets(text), (text.to_owned(), false), "{text:?}");
        }
    }

    #[test]
    fn an_assignment_named_like_a_secret_masks_only_its_value() {
        let (text, applied) = redact_secrets("user=alice password=hunter2 trailing");
        assert!(applied);
        assert_eq!(text, "user=alice password=[redacted] trailing");
        let (text, applied) = redact_secrets("api_key: \"abcdef123456\"");
        assert!(applied);
        assert_eq!(text, "api_key: \"[redacted]\"");
        // A quoted value keeps its quotes, and a short value is prose, not a secret.
        assert_eq!(redact_secrets("token=abc"), ("token=abc".into(), false));
    }

    #[test]
    fn an_underscore_prefixed_name_component_is_recognized() {
        let (text, applied) = redact_secrets(
            "DB_PASSWORD=hunter2 OPENAI_API_KEY=sk-live-123456 AWS_SECRET_ACCESS_KEY=abcd1234",
        );
        assert!(applied);
        assert_eq!(
            text,
            "DB_PASSWORD=[redacted] OPENAI_API_KEY=[redacted] AWS_SECRET_ACCESS_KEY=[redacted]"
        );
        // A name that merely contains the word is not the word itself.
        assert_eq!(
            redact_secrets("passwordless=1 secretary=2"),
            ("passwordless=1 secretary=2".into(), false)
        );
    }

    #[test]
    fn a_colon_assignment_to_a_strong_secret_name_masks_a_letter_only_value() {
        let (text, applied) =
            redact_secrets("user: alice\npassword: correcthorse\nsecret: mysecretphrase");
        assert!(applied);
        assert_eq!(
            text,
            "user: alice\npassword: [redacted]\nsecret: [redacted]"
        );
        // A generic name with an all-letter value is still prose.
        assert_eq!(
            redact_secrets("token: schema"),
            ("token: schema".into(), false)
        );
    }

    #[test]
    fn a_prefixed_token_is_masked_but_a_short_one_is_not() {
        let (text, applied) = redact_secrets("key sk-ant-api03-abcdef0123456789 end");
        assert!(applied);
        assert_eq!(text, "key [redacted token] end");
        let (text, applied) = redact_secrets("starts with sk- and stops");
        assert!(!applied);
        assert_eq!(text, "starts with sk- and stops");
    }

    #[test]
    fn a_private_key_block_is_masked_whole() {
        let text =
            "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----\nafter";
        let (redacted, applied) = redact_secrets(text);
        assert!(applied);
        assert_eq!(redacted, "before\n[redacted private key]\nafter");
    }

    #[test]
    fn a_certificate_before_a_private_key_is_kept() {
        let text = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n\
                    -----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----";
        let (redacted, applied) = redact_secrets(text);
        assert!(applied);
        assert_eq!(
            redacted,
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n\
             [redacted private key]"
        );
    }

    #[test]
    fn an_unterminated_private_key_is_masked_to_the_end() {
        let (text, applied) = redact_secrets("before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow");
        assert!(applied);
        assert_eq!(text, "before\n[redacted private key]");
    }

    #[test]
    fn a_header_truncated_before_its_closing_dashes_is_masked() {
        let (text, applied) = redact_secrets("before\n-----BEGIN RSA PRIVATE KEY\nMIIEow");
        assert!(applied, "a truncated private-key header fails closed");
        assert_eq!(text, "before\n[redacted private key]");

        let (text, applied) = redact_secrets("-----BEGIN CERTIFICATE\nMIIB");
        assert!(!applied, "a truncated non-private header is not a key");
        assert_eq!(text, "-----BEGIN CERTIFICATE\nMIIB");
    }

    #[test]
    fn masking_keeps_every_other_byte() {
        let (text, _) = redact_secrets("中文 password=秘密秘密 secret=abcd1234");
        assert_eq!(text, "中文 password=[redacted] secret=[redacted]");
    }

    #[test]
    fn a_masked_offset_counts_the_masked_prefix() {
        let raw = "key sk-1234567890abcdef tail";
        let (masked, _) = redact_secrets(raw);
        let len = masked.chars().count();
        assert_eq!(masked_offset(raw, len, 4), 4);
        assert_eq!(masked_offset(raw, len, 24), 21);
        assert_eq!(masked_offset(raw, len, 100), len);
    }
}
