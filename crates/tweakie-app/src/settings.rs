//! User settings: which agent, which shortcut. Saved as JSON in the app config directory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tweakie_agent_bridge::api::AgentChoice;
use tweakie_driver::{HotKey, Key, Modifiers};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// `None` until the user picks an agent (first launch opens Settings).
    pub agent: Option<AgentChoice>,
    pub hotkey: HotKeyPreset,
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
        let path = std::env::temp_dir()
            .join(format!("tweakie-settings-{}", std::process::id()))
            .join("settings.json");
        assert_eq!(Settings::load(&path), Settings::default());
        let s = Settings {
            agent: Some(AgentChoice::AnthropicApi),
            hotkey: HotKeyPreset::OptBacktick,
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""agent": "anthropic-api""#), "{raw}");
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
