//! User settings: which agent, which model endpoint, which shortcut. Saved as JSON in the app
//! config directory. API keys are never here; they live in the OS secret store.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tweakie_agent_bridge::api::{AgentChoice, ModelConfig};
use tweakie_driver::{HotKey, Key, Modifiers};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// `None` until the user picks an agent (first launch opens Settings).
    pub agent: Option<AgentChoice>,
    /// Base URL, model id and image support for the API choices. Shared by both API providers.
    pub model: ModelConfig,
    pub hotkey: HotKeyPreset,
    /// Keep the in-memory buffer of recent activity (ADR-0003). Off until the user turns it on.
    pub record_activity: bool,
    /// Set once recent activity has been turned on (or its note shown at launch). Until then the
    /// tray's switch opens Settings, where the note on the macOS screen-access prompt sits above
    /// the switch.
    pub record_notice_shown: bool,
    /// Apps kept out of recent activity, by stable id (bundle id, AppUserModelID or executable
    /// path) or name. Matched case-insensitively (ADR-0003).
    pub denied_apps: Vec<String>,
}

/// Keep the list and its entries small: the Recorder checks them on every focus poll.
pub(crate) const MAX_DENIED_APPS: usize = 100;
pub(crate) const MAX_DENIED_APP_CHARS: usize = 1024;

impl Settings {
    pub fn load(path: &Path) -> Self {
        let mut settings: Self = std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        settings.denied_apps = clean_denied_apps(settings.denied_apps);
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

/// A hand-edited file cannot be rejected at load: trim and drop blanks and duplicates, but keep
/// every entry. Dropping an over-long or over-cap entry here would silently stop denying that app,
/// and `open_settings` would write the loss back.
fn clean_denied_apps(apps: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for app in apps {
        let app = app.trim();
        if app.is_empty() {
            continue;
        }
        if out
            .iter()
            .any(|seen| seen.to_lowercase() == app.to_lowercase())
        {
            continue;
        }
        out.push(app.to_owned());
    }
    out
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

    #[test]
    fn round_trips_and_defaults() {
        let dir = std::env::temp_dir().join(format!("tweakie-settings-{}", std::process::id()));
        // Windows reuses process ids: a previous run may have left its file behind.
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        assert_eq!(Settings::load(&path), Settings::default());
        let s = Settings {
            agent: Some(AgentChoice::AnthropicApi),
            model: ModelConfig {
                base_url: Some("https://api.example.com/v1".into()),
                model: Some("deepseek-chat".into()),
                supports_images: false,
            },
            hotkey: HotKeyPreset::OptBacktick,
            record_activity: true,
            record_notice_shown: true,
            denied_apps: vec!["com.bank.app".into(), "Mail".into()],
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""agent": "anthropic-api""#), "{raw}");
        assert!(raw.contains(r#""supportsImages": false"#), "{raw}");
        assert!(raw.contains(r#""recordActivity": true"#), "{raw}");
        assert!(raw.contains(r#""deniedApps""#), "{raw}");
        assert!(
            raw.contains(r#""com.bank.app""#) && raw.contains(r#""Mail""#),
            "{raw}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_without_model_fields_still_load() {
        let raw = r#"{"agent":"anthropic-api","hotkey":"ctrlOptT"}"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(settings.agent, Some(AgentChoice::AnthropicApi));
        assert_eq!(settings.model, ModelConfig::default());
        assert!(
            !settings.record_activity,
            "recent activity is off unless turned on"
        );
        assert!(
            !settings.record_notice_shown,
            "the tray explains the macOS prompt the first time recording is turned on"
        );
        assert!(settings.denied_apps.is_empty());
    }

    #[test]
    fn a_loaded_deny_list_is_cleaned_but_not_truncated() {
        let mut apps = vec![" Mail ".into(), String::new(), "mail".into(), "Bank".into()];
        apps.extend((0..=MAX_DENIED_APPS).map(|i| format!("app-{i}")));
        let cleaned = clean_denied_apps(apps);
        assert_eq!(cleaned.len(), MAX_DENIED_APPS + 3);
        assert_eq!(&cleaned[..2], ["Mail", "Bank"]);
    }

    #[test]
    fn a_loaded_over_long_entry_is_kept() {
        let long = "x".repeat(MAX_DENIED_APP_CHARS + 1);
        assert_eq!(clean_denied_apps(vec![long.clone()]), [long]);
    }

    #[test]
    fn a_loaded_deny_list_uses_unicode_case_folding() {
        let cleaned = clean_denied_apps(vec!["Café".into(), "CAFÉ".into()]);
        assert_eq!(cleaned, ["Café"]);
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
