//! Interface language: the setting, the system-language detection, and the Simplified Chinese
//! catalog shared by Rust strings and the webviews.
//!
//! English is the source language and stays inline at every call site (`tr("key", "English")`),
//! so a missing catalog entry can only fall back to text the UI already showed. The Chinese
//! catalog (`ui/i18n/zh-Hans.json`) is flat — one key per string — and doubles as the injection
//! for the pages: `init_script` hands it to `i18n.js` before any page script runs, so switching
//! language never flashes English first.
//!
//! The language is resolved once per launch. Changing it writes `settings.json` and asks for a
//! relaunch; every window, tray item and native title is rebuilt from the same value at startup.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// A language the interface is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    #[default]
    En,
    ZhHans,
}

impl Language {
    /// The catalog id, matching `settings.json` and `document.documentElement.lang`.
    pub fn tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhHans => "zh-Hans",
        }
    }

    /// The BCP 47 tag for `Intl` (dates, numbers, relative times).
    pub fn locale_tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhHans => "zh-CN",
        }
    }
}

/// The user's choice in `settings.json`. `System` follows the OS interface language; the
/// explicit values are for people whose OS language is not the one they want Tweakie in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LanguageSetting {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-Hans")]
    ZhHans,
}

impl LanguageSetting {
    /// Every choice, in the order the General page offers them.
    pub const ALL: [Self; 3] = [Self::System, Self::En, Self::ZhHans];

    /// Lenient read for `settings.json`: an unknown value (a hand edit, or a tag from a newer
    /// build) follows the system instead of invalidating the rest of the file. The command
    /// argument still deserializes strictly, so a bad request cannot save an unknown value.
    pub fn from_tag(tag: &str) -> Self {
        match tag.trim() {
            "en" => Self::En,
            "zh-Hans" => Self::ZhHans,
            _ => Self::System,
        }
    }

    pub fn language(self) -> Language {
        match self {
            Self::System => detect_system_language(),
            Self::En => Language::En,
            Self::ZhHans => Language::ZhHans,
        }
    }
}

static LANGUAGE: OnceLock<Language> = OnceLock::new();

/// Resolves the setting once at startup. The language never changes under a running app: a
/// change saves the choice and relaunches, so every cached title and catalog lookup is stable.
pub fn init(setting: LanguageSetting) {
    let _ = LANGUAGE.set(setting.language());
}

pub fn current() -> Language {
    *LANGUAGE.get().unwrap_or(&Language::En)
}

/// The string for `key` in the running language, or `en` when the catalog has no entry.
pub fn tr(key: &str, en: &str) -> String {
    tr_in(current(), key, en)
}

/// [`tr`] for an explicit language; tests use this without touching the process-wide setting.
pub fn tr_in(language: Language, key: &str, en: &str) -> String {
    if language == Language::En {
        return en.to_owned();
    }
    catalog().get(key).cloned().unwrap_or_else(|| en.to_owned())
}

/// `{name}` placeholders, filled without touching braces the template uses for anything else.
pub fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

fn catalog() -> &'static HashMap<String, String> {
    static CATALOG: OnceLock<HashMap<String, String>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../ui/i18n/zh-Hans.json")).unwrap_or_else(|error| {
            eprintln!("tweakie: i18n catalog: {error}; the interface stays in English");
            HashMap::new()
        })
    })
}

/// The script the webviews receive before their own scripts: the language, the locale and, for
/// Chinese, the whole catalog. Small enough to inline; no fetch, no flash of English.
pub fn init_script() -> String {
    let messages = match current() {
        Language::En => "{}".to_owned(),
        // The catalog is a JSON object; inlining it as an object literal keeps the Rust and JS
        // lookups on exactly the same data.
        Language::ZhHans => include_str!("../ui/i18n/zh-Hans.json").trim().to_owned(),
    };
    format!(
        "window.__TWEAKIE_I18N={{lang:{:?},locale:{:?},messages:{messages}}};",
        current().tag(),
        current().locale_tag()
    )
}

/// Windows reports the UI language as a LANGID; the primary language is its low 10 bits.
#[cfg(windows)]
fn detect_system_language() -> Language {
    let langid = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    language_for_langid(langid)
}

#[cfg(windows)]
fn language_for_langid(langid: u16) -> Language {
    // LANG_CHINESE is 0x04. Only a Simplified Chinese interface is offered, so any Chinese
    // system language — Simplified, Traditional, Hong Kong or Macau — selects it (#377).
    if langid & 0x03ff == 0x04 {
        Language::ZhHans
    } else {
        Language::En
    }
}

/// macOS lists the user's preferred languages, best first.
#[cfg(target_os = "macos")]
fn detect_system_language() -> Language {
    use objc2_foundation::NSLocale;

    objc2::rc::autoreleasepool(|_| {
        for tag in NSLocale::preferredLanguages().iter() {
            if let Some(language) = language_for_bcp47(&tag.to_string()) {
                return language;
            }
        }
        Language::En
    })
}

/// Other targets use the POSIX locale variables. Tweakie has no such build today; the mapping
/// keeps the function total and gives the tests a pure form.
#[cfg(not(any(windows, target_os = "macos")))]
fn detect_system_language() -> Language {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name)
            && let Some(language) = language_for_bcp47(&value)
        {
            return language;
        }
    }
    Language::En
}

/// Maps a language tag (`zh-Hans-CN`, `zh_CN.UTF-8`, `en-US`) to an offered language. `None`
/// means "keep looking": a preferred list may lead with a language Tweakie does not speak.
/// Used by the macOS detector and by the tests on every platform.
#[cfg_attr(windows, allow(dead_code))]
fn language_for_bcp47(tag: &str) -> Option<Language> {
    let lower = tag.to_ascii_lowercase().replace('_', "-");
    // Any Chinese tag (`zh`, `zh-Hant-TW`, `zh_CN.UTF-8`) gets the one Chinese interface
    // Tweakie has (#377); other Chinese variants fall back to it rather than to English.
    let primary = lower.split(['-', '.']).next().unwrap_or("");
    match primary {
        "zh" => Some(Language::ZhHans),
        "en" => Some(Language::En),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_parses_and_covers_the_core_rust_strings() {
        let catalog = catalog();
        assert!(!catalog.is_empty(), "ui/i18n/zh-Hans.json must parse");
        for key in [
            "tray.ask",
            "tray.record",
            "tray.settings",
            "tray.quit",
            "permission.accessibility",
            "permission.screen-capture",
            "permission.automation",
            "agent.claude-code",
            "error.save-settings",
            "advanced.unit.tokens",
        ] {
            assert!(
                catalog.contains_key(key),
                "the Rust catalog is missing {key}"
            );
        }
    }

    #[test]
    fn english_is_the_source_and_a_missing_key_falls_back_to_it() {
        assert_eq!(
            tr_in(Language::En, "tray.ask", "Ask Tweakie"),
            "Ask Tweakie"
        );
        assert_eq!(
            tr_in(Language::ZhHans, "no.such.key", "Ask Tweakie"),
            "Ask Tweakie"
        );
        assert_eq!(
            tr_in(Language::ZhHans, "tray.ask", "Ask Tweakie"),
            "问问 Tweakie"
        );
    }

    #[test]
    fn placeholders_are_filled_by_name() {
        let text = fill(
            "Shortcut {shortcut}: {error}",
            &[("shortcut", "Ctrl+Alt+T"), ("error", "in use")],
        );
        assert_eq!(text, "Shortcut Ctrl+Alt+T: in use");
    }

    #[test]
    fn language_tags_map_every_chinese_variant_to_the_chinese_catalog() {
        assert_eq!(language_for_bcp47("zh-Hans-CN"), Some(Language::ZhHans));
        assert_eq!(language_for_bcp47("zh_CN.UTF-8"), Some(Language::ZhHans));
        assert_eq!(language_for_bcp47("zh-SG"), Some(Language::ZhHans));
        assert_eq!(language_for_bcp47("zh"), Some(Language::ZhHans));
        assert_eq!(language_for_bcp47("zh-Hant-TW"), Some(Language::ZhHans));
        assert_eq!(language_for_bcp47("zh_TW.UTF-8"), Some(Language::ZhHans));
        assert_eq!(language_for_bcp47("en-US"), Some(Language::En));
        assert_eq!(language_for_bcp47("fr-FR"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_langids_map_every_chinese_variant_to_the_chinese_catalog() {
        // 0x0804 = zh-CN, 0x1004 = zh-SG, 0x0404 = zh-TW, 0x0C04 = zh-HK, 0x1404 = zh-MO,
        // 0x0409 = en-US.
        assert_eq!(language_for_langid(0x0804), Language::ZhHans);
        assert_eq!(language_for_langid(0x1004), Language::ZhHans);
        assert_eq!(language_for_langid(0x0404), Language::ZhHans);
        assert_eq!(language_for_langid(0x0C04), Language::ZhHans);
        assert_eq!(language_for_langid(0x1404), Language::ZhHans);
        assert_eq!(language_for_langid(0x0409), Language::En);
    }

    #[test]
    fn an_unknown_saved_language_follows_the_system() {
        assert_eq!(LanguageSetting::from_tag("system"), LanguageSetting::System);
        assert_eq!(LanguageSetting::from_tag("en"), LanguageSetting::En);
        assert_eq!(
            LanguageSetting::from_tag(" zh-Hans "),
            LanguageSetting::ZhHans
        );
        assert_eq!(
            LanguageSetting::from_tag("zh-Hant"),
            LanguageSetting::System
        );
        assert_eq!(
            LanguageSetting::from_tag("future-tag"),
            LanguageSetting::System
        );
    }
}
