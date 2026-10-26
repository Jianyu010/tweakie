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

impl Settings {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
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
    fn presets_map_to_driver_hotkeys() {
        assert_eq!(
            HotKeyPreset::CtrlOptSpace.hotkey().to_string(),
            "Ctrl+Alt+Space"
        );
        assert_eq!(HotKeyPreset::OptBacktick.hotkey().to_string(), "Alt+`");
    }
}
