//! User settings: which agent, which model endpoint, which shortcut. Saved as JSON in the app
//! config directory. API keys are never here; they live in the OS secret store.

use std::path::{Path, PathBuf};

use contracts::ModelMode;
use driver::{HotKey, Key, Modifiers};
use model_call::api::{AgentChoice, ModelConfig};
use serde::{Deserialize, Serialize};

use crate::i18n::{LanguageSetting, fill, tr};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// The interface language. `system` follows the OS; a change applies after a relaunch.
    #[serde(default, deserialize_with = "language_from_json")]
    pub language: LanguageSetting,
    /// `None` until the user picks an agent (first launch opens Settings).
    pub agent: Option<AgentChoice>,
    /// Base URL, model id and image support for the API choices. Shared by both API providers.
    pub model: ModelConfig,
    pub hotkey: HotKeyPreset,
    /// The execution shape a new conversation starts with. Existing conversations keep their
    /// own stored mode; an old conversation with no mode replays single-turn (ADR-0011).
    #[serde(default = "single_turn", deserialize_with = "lenient_mode")]
    pub default_mode: ModelMode,
    /// Keep the in-memory buffer of recent activity (ADR-0003). Off until the user turns it on.
    pub record_activity: bool,
    /// Keep the text of pages that stayed still beside the screens (spec §2.2). On by default:
    /// the ring is memory only and follows every clearing policy, so text adds no new exposure.
    /// Off leaves screens and events only, and applies at once.
    pub remember_text: bool,
    /// Set once recent activity has been turned on (or its note shown at launch). Until then the
    /// tray's switch opens Settings, where the note on the macOS screen-access prompt sits above
    /// the switch.
    pub record_notice_shown: bool,
    /// Set when recording-off turned proactive looks off but `rules.toml` could not be written
    /// (a pending hand edit or a failed save). The next launch or reload forces the switch off
    /// even with recording on, so re-enabling recording cannot resurrect a look the user did not
    /// turn back on (#420 F5).
    #[serde(default)]
    pub proactive_auto_off: bool,
    /// Apps whose pixels and text may leave the device. Empty denies every app (#177).
    #[serde(default, deserialize_with = "allowed_apps_from_json")]
    pub allowed_apps: Vec<AllowedApp>,
    /// Where the Proactive page writes its evaluation exports. `None` is the default: a
    /// `Tweakie` folder inside the user's download folder, created on first export (#534).
    #[serde(default, deserialize_with = "export_dir_from_json")]
    pub export_dir: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: LanguageSetting::default(),
            agent: None,
            model: ModelConfig::default(),
            hotkey: HotKeyPreset::default(),
            default_mode: ModelMode::SingleTurn,
            record_activity: false,
            // Remembering page text is on unless the file says otherwise: a settings file from
            // before this switch existed must keep the behaviour it had.
            remember_text: true,
            record_notice_shown: false,
            proactive_auto_off: false,
            allowed_apps: Vec::new(),
            export_dir: None,
        }
    }
}

/// The serde default for [`Settings::default_mode`]; a file written before the field existed
/// keeps the behaviour it had.
fn single_turn() -> ModelMode {
    ModelMode::SingleTurn
}

/// Reads a stored default mode without letting one unknown name (written by a newer build)
/// discard every other setting: it falls back to the direct answer, exactly as a conversation
/// that never chose replays (ADR-0011).
fn lenient_mode<'de, D>(deserializer: D) -> Result<ModelMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let stored = serde_json::Value::deserialize(deserializer)?;
    Ok(match stored.as_str() {
        Some("agent-loop") => ModelMode::AgentLoop,
        _ => ModelMode::SingleTurn,
    })
}

/// One app the user explicitly allows. The stable id is the only matching key; the label is
/// display-only and is never used to grant access.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedApp {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
}

impl AllowedApp {
    pub fn key(&self) -> &str {
        &self.id
    }
}

/// Reads the language tolerantly: one unknown tag must not invalidate the rest of the file and
/// reset the agent, model, shortcut and allowlist to their defaults (#377 F2).
fn language_from_json<'de, D>(deserializer: D) -> Result<LanguageSetting, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[allow(dead_code)]
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Tag(String),
        Other(serde_json::Value),
    }
    Ok(match Saved::deserialize(deserializer)? {
        Saved::Tag(tag) => LanguageSetting::from_tag(&tag),
        Saved::Other(_) => LanguageSetting::System,
    })
}

/// Reads a non-string export folder as the default instead of failing the whole file: a number
/// or object in a hand edit must not reset the agent, model and allowlist (#539 F3).
fn export_dir_from_json<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[allow(dead_code)]
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Dir(String),
        Other(serde_json::Value),
    }
    Ok(match Saved::deserialize(deserializer)? {
        Saved::Dir(dir) => Some(dir),
        Saved::Other(_) => None,
    })
}

/// Drops malformed grant entries without discarding the rest of the settings file (#177 F5).
fn allowed_apps_from_json<'de, D>(deserializer: D) -> Result<Vec<AllowedApp>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[allow(dead_code)]
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        App(AllowedApp),
        Invalid(serde_json::Value),
    }
    Ok(Vec::<Entry>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::App(app) => Some(app),
            Entry::Invalid(_) => None,
        })
        .collect())
}

/// The rules data file (`rules.toml` in the app config directory), or the documented defaults.
/// A file that fails to parse is reported and ignored — a typo must not widen a budget at run
/// time — but the fallback must not be silent: the second value is a note for Settings so the
/// user sees that their Visual list and tighter values are not in effect.
pub fn load_rules(config_dir: &Path) -> (rules::RuleSet, Option<String>) {
    match std::fs::read_to_string(config_dir.join("rules.toml")) {
        Ok(text) => match rules::RuleSet::from_toml(&text) {
            Ok(rules) => (rules, None),
            Err(error) => {
                eprintln!("tweakie: rules.toml: {error}; using the default rules");
                (
                    rules::RuleSet::default(),
                    Some(fill(
                        &tr(
                            "rules.note-broken",
                            "rules.toml could not be used ({error}), so the built-in defaults are in effect. Fix the file and restart Tweakie, or save from these pages to replace it.",
                        ),
                        &[("error", &error.to_string())],
                    )),
                )
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (rules::RuleSet::default(), None)
        }
        Err(error) => {
            eprintln!("tweakie: could not read rules.toml: {error}; using the default rules");
            (
                rules::RuleSet::default(),
                Some(fill(
                    &tr(
                        "rules.note-unreadable",
                        "rules.toml could not be read ({error}), so the built-in defaults are in effect.",
                    ),
                    &[("error", &error.to_string())],
                )),
            )
        }
    }
}

/// Turns off the allow switches a pre-#417 rules file listed as never captured: the deny list
/// won over an allow switch, so removing it must not make an app the user chose never to capture
/// capturable. The list is read from the raw file before the loader strips it and then removed
/// from the file in the same pass, so this runs once — a later re-enable is the user's answer and
/// stays. A file the loader rejects never applied its list either, so it is left alone. Returns
/// the labels it turned off, so the caller can save Settings and tell the user; empty when
/// nothing changed.
pub fn migrate_legacy_denied_apps(config_dir: &Path, settings: &mut Settings) -> Vec<String> {
    let path = config_dir.join("rules.toml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    // Migrate from the set the loader accepted; a rejected file never had its list in effect.
    let Ok(loaded) = rules::RuleSet::from_toml(&text) else {
        return Vec::new();
    };
    let denied: Vec<String> = rules::legacy_denied_apps(&text)
        .iter()
        .map(|id| common::app_key(id))
        .collect();
    if denied.is_empty() {
        return Vec::new();
    }
    // Rewrite before touching Settings: a file that still lists these ids would repeat the
    // migration next launch and undo a re-enable. `loaded` keeps every setting the file owns.
    if let Err(error) = save_rules(&path, &loaded) {
        eprintln!("tweakie: could not rewrite rules.toml without the never-captured list: {error}");
    }
    let mut turned_off = Vec::new();
    settings.allowed_apps.retain(|app| {
        if denied.contains(&common::app_key(&app.id)) {
            turned_off.push(if app.label.is_empty() {
                app.id.clone()
            } else {
                app.label.clone()
            });
            false
        } else {
            true
        }
    });
    turned_off
}

/// Writes the rule tables to `rules.toml`. The caller validates the set first, so an invalid
/// combination never reaches the file.
pub fn save_rules(path: &Path, rules: &rules::RuleSet) -> Result<(), String> {
    let text = rules.to_toml().map_err(|error| error.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    // Write beside the file and swap it in: a crash mid-write must not leave a truncated
    // rules.toml, because the fallback is the built-in defaults, which may be wider than the
    // values the user saved.
    let mut beside = path.as_os_str().to_owned();
    beside.push(".tmp");
    let beside = PathBuf::from(beside);
    if let Err(error) = std::fs::write(&beside, text) {
        let _ = std::fs::remove_file(&beside);
        return Err(error.to_string());
    }
    std::fs::rename(&beside, path).map_err(|error| {
        let _ = std::fs::remove_file(&beside);
        error.to_string()
    })
}

/// Keep the list and its entries small: the Recorder checks them on every focus poll.
pub(crate) const MAX_ALLOWED_APPS: usize = 100;
pub(crate) const MAX_ALLOWED_APP_CHARS: usize = 1024;

impl Settings {
    pub fn load(path: &Path) -> Self {
        let mut settings: Self = std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        settings.allowed_apps = clean_allowed_apps(settings.allowed_apps);
        settings
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_vec_pretty(self)?)
    }

    pub fn path(config_dir: PathBuf) -> PathBuf {
        config_dir.join("settings.json")
    }
}

/// Invalid or excessive hand-edited grants are dropped: retaining them could broaden access.
fn clean_allowed_apps(apps: Vec<AllowedApp>) -> Vec<AllowedApp> {
    let mut out: Vec<AllowedApp> = Vec::new();
    for app in apps {
        let Some(app) = normalize_path_id(app, cfg!(target_os = "windows")) else {
            continue;
        };
        let id = app.id.trim();
        if id.is_empty() || id.chars().count() > MAX_ALLOWED_APP_CHARS {
            continue;
        }
        if out
            .iter()
            .any(|seen| seen.key().to_lowercase() == id.to_lowercase())
        {
            continue;
        }
        if out.len() == MAX_ALLOWED_APPS {
            break;
        }
        let label = if app.label.trim().is_empty() {
            id.to_owned()
        } else {
            app.label.trim().to_owned()
        };
        out.push(AllowedApp {
            id: id.to_owned(),
            label,
        });
    }
    out
}

/// Whether an id is a file path (the Windows executable path) rather than a bundle id; such an
/// id can be checked for existence.
pub(crate) fn looks_like_path(id: &str) -> bool {
    id.contains(['/', '\\'])
}

/// Windows folds executable paths to the driver's `\` form. A path is not a bundle id on macOS,
/// so it cannot be used as an allowance there.
pub(crate) fn normalize_path_id(mut app: AllowedApp, ids_are_paths: bool) -> Option<AllowedApp> {
    if looks_like_path(app.id.trim()) {
        if !ids_are_paths {
            return None;
        }
        app.id = app.id.replace('/', "\\");
    }
    Some(app)
}

/// The shortcuts offered in Settings. Same choices as the Swift app's `HotKeyPreset`, with
/// ⌥ mapped to Alt on Windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HotKeyPreset {
    #[default]
    CtrlOptT,
    CtrlOptK,
    OptBacktick,
    CtrlOptSpace,
}

impl HotKeyPreset {
    pub const ALL: [Self; 4] = [
        Self::CtrlOptT,
        Self::CtrlOptK,
        Self::OptBacktick,
        Self::CtrlOptSpace,
    ];

    pub fn hotkey(self) -> HotKey {
        let ctrl_alt = Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        let (key, modifiers) = match self {
            Self::CtrlOptT => (Key::Letter('T'), ctrl_alt),
            Self::CtrlOptK => (Key::Letter('K'), ctrl_alt),
            Self::OptBacktick => (
                Key::Grave,
                Modifiers {
                    alt: true,
                    ..Default::default()
                },
            ),
            Self::CtrlOptSpace => (Key::Space, ctrl_alt),
        };
        HotKey { key, modifiers }
    }

    /// "⌃⌥T" on macOS, "Ctrl+Alt+T" elsewhere.
    pub fn title(self) -> String {
        if cfg!(target_os = "macos") {
            match self {
                Self::CtrlOptT => "⌃⌥T",
                Self::CtrlOptK => "⌃⌥K",
                Self::OptBacktick => "⌥`",
                Self::CtrlOptSpace => "⌃⌥Space",
            }
            .into()
        } else {
            self.hotkey().to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(id: &str, label: &str) -> AllowedApp {
        AllowedApp {
            id: id.into(),
            label: label.into(),
        }
    }

    #[test]
    fn round_trips_and_defaults() {
        let dir = std::env::temp_dir().join(format!("tweakie-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        assert_eq!(Settings::load(&path), Settings::default());
        let s = Settings {
            language: LanguageSetting::ZhHans,
            agent: Some(AgentChoice::AnthropicApi),
            model: ModelConfig {
                base_url: Some("https://api.example.com/v1".into()),
                model: Some("deepseek-chat".into()),
                supports_images: false,
            },
            hotkey: HotKeyPreset::OptBacktick,
            default_mode: ModelMode::AgentLoop,
            record_activity: true,
            remember_text: false,
            record_notice_shown: true,
            proactive_auto_off: false,
            allowed_apps: vec![
                named("com.bank.app", "Bank"),
                named("com.apple.mail", "Mail"),
            ],
            export_dir: Some("/tmp/tweakie-exports".into()),
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""language": "zh-Hans""#), "{raw}");
        assert!(raw.contains(r#""agent": "anthropic-api""#), "{raw}");
        assert!(raw.contains(r#""supportsImages": false"#), "{raw}");
        assert!(raw.contains(r#""defaultMode": "agent-loop""#), "{raw}");
        assert!(raw.contains(r#""recordActivity": true"#), "{raw}");
        assert!(raw.contains(r#""rememberText": false"#), "{raw}");
        assert!(!raw.contains("companionEnabled"), "{raw}");
        assert!(raw.contains(r#""allowedApps""#), "{raw}");
        assert!(!raw.contains("deniedApps"), "{raw}");
        assert!(raw.contains(r#""exportDir""#), "{raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_without_model_fields_still_load() {
        let settings: Settings = serde_json::from_str(r#"{"agent":"anthropic-api"}"#).unwrap();
        assert_eq!(settings.language, LanguageSetting::System, "follow the OS");
        assert_eq!(settings.agent, Some(AgentChoice::AnthropicApi));
        assert_eq!(settings.model, ModelConfig::default());
        assert!(!settings.record_activity);
        assert!(
            settings.remember_text,
            "a file from before this switch keeps remembering text"
        );
        assert!(!settings.record_notice_shown);
        assert!(settings.allowed_apps.is_empty());
        assert_eq!(
            settings.export_dir, None,
            "the built-in export folder is the default"
        );
    }

    #[test]
    fn the_default_mode_defaults_and_ignores_an_unknown_name() {
        let settings: Settings = serde_json::from_str(r#"{"agent":"anthropic-api"}"#).unwrap();
        assert_eq!(settings.default_mode, ModelMode::SingleTurn);
        let settings: Settings =
            serde_json::from_str(r#"{"defaultMode":"agent-loop","rememberText":false}"#).unwrap();
        assert_eq!(settings.default_mode, ModelMode::AgentLoop);
        assert!(!settings.remember_text);
        // One newer build's name must not discard the rest of the file.
        let settings: Settings =
            serde_json::from_str(r#"{"defaultMode":"turbo","rememberText":false}"#).unwrap();
        assert_eq!(settings.default_mode, ModelMode::SingleTurn);
        assert!(!settings.remember_text);
    }

    #[test]
    fn an_unknown_language_does_not_reset_the_other_settings() {
        let settings: Settings = serde_json::from_str(
            r#"{"language":"zh-Hant","agent":"anthropic-api","rememberText":false}"#,
        )
        .unwrap();
        assert_eq!(
            settings.language,
            LanguageSetting::System,
            "fall back, not fail"
        );
        assert_eq!(settings.agent, Some(AgentChoice::AnthropicApi));
        assert!(!settings.remember_text);
    }

    #[test]
    fn a_non_string_language_does_not_reset_the_other_settings() {
        for value in ["null", "42", r#"{"tag":"zh-Hans"}"#] {
            let settings: Settings = serde_json::from_str(&format!(
                r#"{{"language":{value},"agent":"anthropic-api","rememberText":false}}"#
            ))
            .unwrap();
            assert_eq!(
                settings.language,
                LanguageSetting::System,
                "a {value} language follows the system"
            );
            assert_eq!(settings.agent, Some(AgentChoice::AnthropicApi));
            assert!(!settings.remember_text);
        }
    }

    #[test]
    fn old_denied_apps_never_become_allowances() {
        let strings: Settings =
            serde_json::from_str(r#"{"deniedApps":["Mail","com.bank.app"]}"#).unwrap();
        let entries: Settings =
            serde_json::from_str(r#"{"deniedApps":[{"id":"com.bank.app","label":"Bank"}]}"#)
                .unwrap();
        assert!(strings.allowed_apps.is_empty());
        assert!(entries.allowed_apps.is_empty());
    }

    #[test]
    fn a_non_string_export_dir_does_not_reset_the_other_settings() {
        for value in ["42", "null", r#"{"path":"/tmp"}"#, "true"] {
            let settings: Settings = serde_json::from_str(&format!(
                r#"{{"exportDir":{value},"agent":"anthropic-api","rememberText":false}}"#
            ))
            .unwrap();
            assert_eq!(settings.export_dir, None, "a {value} folder is the default");
            assert_eq!(settings.agent, Some(AgentChoice::AnthropicApi));
            assert!(!settings.remember_text);
        }
        let settings: Settings = serde_json::from_str(r#"{"exportDir":" /tmp/exports "}"#).unwrap();
        assert_eq!(settings.export_dir.as_deref(), Some(" /tmp/exports "));
    }

    #[test]
    fn malformed_grants_do_not_reset_the_other_settings() {
        let settings: Settings = serde_json::from_str(
            r#"{"agent":"anthropic-api","hotkey":"ctrlOptK","allowedApps":[{"label":"Mail"},{"id":42,"label":"Bank"}]}"#,
        )
        .unwrap();
        assert_eq!(settings.agent, Some(AgentChoice::AnthropicApi));
        assert_eq!(settings.hotkey, HotKeyPreset::CtrlOptK);
        assert!(clean_allowed_apps(settings.allowed_apps).is_empty());
    }

    #[test]
    fn a_loaded_allow_list_drops_invalid_entries_and_duplicates() {
        let cleaned = clean_allowed_apps(vec![
            named(" ", "Blank"),
            named(" Café ", " First "),
            named("CAFÉ", "Duplicate"),
            named("com.bank.app", " "),
        ]);
        assert_eq!(
            cleaned,
            [
                named("Café", "First"),
                named("com.bank.app", "com.bank.app")
            ]
        );
    }

    #[test]
    fn loaded_excessive_grants_fail_closed() {
        let long = "x".repeat(MAX_ALLOWED_APP_CHARS + 1);
        assert!(clean_allowed_apps(vec![named(&long, "Too long")]).is_empty());
        let apps = (0..=MAX_ALLOWED_APPS)
            .map(|i| named(&format!("com.example.app-{i}"), "App"))
            .collect();
        assert_eq!(clean_allowed_apps(apps).len(), MAX_ALLOWED_APPS);
    }

    #[test]
    fn a_path_id_is_normalized_for_the_platform() {
        let mac = normalize_path_id(
            named("/Applications/Mail.app/Contents/MacOS/Mail", "Mail"),
            false,
        );
        assert!(mac.is_none(), "a path is not a macOS bundle id");
        let folded = normalize_path_id(named("C:/Apps/bank.exe", "Bank"), true).unwrap();
        assert_eq!(folded.id, "C:\\Apps\\bank.exe");
        let backslash = normalize_path_id(named("C:\\Apps\\bank.exe", "Bank"), true).unwrap();
        assert_eq!(backslash.id, "C:\\Apps\\bank.exe");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn slash_and_backslash_forms_of_one_path_collapse_on_windows() {
        let cleaned = clean_allowed_apps(vec![
            named("C:/Apps/bank.exe", "Bank"),
            named("C:\\Apps\\bank.exe", "Bank"),
        ]);
        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].id, "C:\\Apps\\bank.exe");
    }

    #[test]
    fn an_entry_with_only_an_id_loads_with_the_id_as_its_label() {
        let settings: Settings =
            serde_json::from_str(r#"{"allowedApps":[{"id":"com.bank.app"}]}"#).unwrap();
        assert_eq!(
            clean_allowed_apps(settings.allowed_apps),
            [named("com.bank.app", "com.bank.app")]
        );
    }

    #[test]
    fn a_rules_file_loads_and_a_broken_one_falls_back_to_the_defaults() {
        let dir = std::env::temp_dir().join(format!("tweakie-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rules.toml"), "[proactive]\nbody-tokens = 300\n").unwrap();
        let (loaded, note) = load_rules(&dir);
        assert_eq!(loaded.proactive.body_tokens.tokens(), 300);
        assert!(note.is_none(), "a readable file needs no note");
        std::fs::write(dir.join("rules.toml"), "[proactive]\nbody-tokens = 199\n").unwrap();
        let (broken, note) = load_rules(&dir);
        assert_eq!(broken, rules::RuleSet::default());
        assert!(
            note.is_some_and(|note| note.contains("built-in defaults")),
            "a broken file must say so instead of silently dropping the setting"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_legacy_look_interval_keeps_the_other_rules() {
        let dir = std::env::temp_dir().join(format!("tweakie-625-pace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("rules.toml"),
            "[proactive]\nlook-every-secs = 300\nbody-tokens = 600\n",
        )
        .unwrap();
        let (loaded, note) = load_rules(&dir);
        assert_eq!(loaded.proactive.look_every_secs, 600);
        assert_eq!(loaded.proactive.body_tokens.tokens(), 600);
        assert!(note.is_none(), "a migrated file is usable, not broken");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_legacy_deny_list_turns_the_matching_allow_switches_off() {
        let dir = std::env::temp_dir().join(format!("tweakie-417-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("rules.toml"),
            "[privacy]\ndenied-apps = [\" com.bank.app \", \"BankApp\"]\n\
             [proactive]\nlook-every-secs = 600\n",
        )
        .unwrap();
        let mut settings = Settings {
            allowed_apps: vec![
                named("com.bank.app", "Bank (bundle)"),
                named("BankApp", "Bank (path)"),
                named("com.apple.mail", "Mail"),
            ],
            ..Settings::default()
        };
        let turned_off = migrate_legacy_denied_apps(&dir, &mut settings);
        assert_eq!(turned_off, ["Bank (bundle)", "Bank (path)"]);
        assert_eq!(settings.allowed_apps, [named("com.apple.mail", "Mail")]);
        let rewritten = std::fs::read_to_string(dir.join("rules.toml")).unwrap();
        assert!(
            !rewritten.contains("denied-apps"),
            "the file must lose the list so the migration runs once: {rewritten}"
        );
        assert!(
            rewritten.contains("look-every-secs"),
            "every setting the file owns stays: {rewritten}"
        );
        let (loaded, note) = load_rules(&dir);
        assert_eq!(loaded.proactive.look_every_secs, 600);
        assert!(note.is_none(), "the rewritten file must load cleanly");
        // A re-enable after the migration is the user's answer, not something the old list
        // gets to overrule on the next launch.
        settings
            .allowed_apps
            .push(named("com.bank.app", "Bank (bundle)"));
        assert!(
            migrate_legacy_denied_apps(&dir, &mut settings).is_empty(),
            "the removed list must not turn the switch off again"
        );
        assert_eq!(
            settings.allowed_apps,
            [
                named("com.apple.mail", "Mail"),
                named("com.bank.app", "Bank (bundle)")
            ]
        );

        // A file the loader rejects never applied its deny list, so it must not turn a switch off.
        std::fs::write(dir.join("rules.toml"), "not toml").unwrap();
        let mut settings = Settings {
            allowed_apps: vec![named("com.bank.app", "Bank")],
            ..Settings::default()
        };
        assert!(migrate_legacy_denied_apps(&dir, &mut settings).is_empty());
        assert_eq!(settings.allowed_apps, [named("com.bank.app", "Bank")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saved_rules_load_back_and_apply_at_once() {
        let dir = std::env::temp_dir().join(format!("tweakie-rules-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut set = rules::RuleSet::default();
        set.proactive.body_tokens = contracts::TextBudget::from_tokens(500);
        set.proactive.enabled = true;
        save_rules(&dir.join("rules.toml"), &set).unwrap();
        assert!(
            !dir.join("rules.toml.tmp").exists(),
            "the swap must not leave a temp file"
        );
        let (loaded, note) = load_rules(&dir);
        assert!(note.is_none(), "a written file must load back cleanly");
        assert_eq!(loaded.proactive.body_tokens.tokens(), 500);
        assert!(loaded.proactive.enabled);
        assert_eq!(loaded.usage, rules::UsageRules::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn presets_map_to_driver_hotkeys() {
        assert_eq!(
            HotKeyPreset::CtrlOptSpace.hotkey().to_string(),
            "Ctrl+Alt+Space"
        );
        assert_eq!(HotKeyPreset::OptBacktick.hotkey().to_string(), "Alt+`");
    }
}
