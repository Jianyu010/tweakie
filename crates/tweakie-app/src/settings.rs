//! User settings: which agent, which model endpoint, which shortcut. Saved as JSON in the app
//! config directory. API keys are never here; they live in the OS secret store.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tweakie_agent_bridge::api::{AgentChoice, ModelConfig};
use tweakie_driver::{HotKey, Key, Modifiers, RunningApp};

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
    /// Apps whose pixels and text never leave the device (#164). Each entry carries the stable
    /// id once known; entries saved before stable ids keep only a name and match by it.
    #[serde(deserialize_with = "excluded_apps_from_json")]
    pub denied_apps: Vec<ExcludedApp>,
}

/// One excluded app (#164). `id` is the matching key (bundle id on macOS, executable path on
/// Windows); a `None` id is an entry saved before stable ids, whose text is matched against both
/// ids and names and which Settings flags until it is tied to an app. `label` is for display
/// only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExcludedApp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Defaulted so a hand-edited entry with only an id still loads; the loader fills it in.
    #[serde(default)]
    pub label: String,
}

impl ExcludedApp {
    /// The key handed to the driver policy: the stable id when there is one, else the entry's
    /// text. [`Settings::load`] trims both and never leaves the key empty.
    pub fn key(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.label)
    }

    /// Whether the entry has no stable id yet, so Settings flags it and the next apply tries to
    /// tie it to an app. The text still matches ids and names.
    pub fn is_legacy(&self) -> bool {
        self.id.is_none()
    }
}

/// Reads both the old `deniedApps: ["Mail"]` and the new `[{ "id": …, "label": … }]`.
fn excluded_apps_from_json<'de, D>(deserializer: D) -> Result<Vec<ExcludedApp>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Name(String),
        App(ExcludedApp),
    }
    Ok(Vec::<Entry>::deserialize(deserializer)?
        .into_iter()
        .map(|entry| match entry {
            Entry::Name(name) => ExcludedApp {
                id: None,
                label: name,
            },
            Entry::App(app) => app,
        })
        .collect())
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
fn clean_denied_apps(apps: Vec<ExcludedApp>) -> Vec<ExcludedApp> {
    let mut out: Vec<ExcludedApp> = Vec::new();
    for app in apps {
        let app = normalize_path_id(app, cfg!(target_os = "windows"));
        let id = app
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let label = app.label.trim();
        let key = id.as_deref().unwrap_or(label);
        if key.is_empty() {
            continue;
        }
        if out
            .iter()
            .any(|seen| seen.key().to_lowercase() == key.to_lowercase())
        {
            continue;
        }
        let label = if label.is_empty() {
            key.to_owned()
        } else {
            label.to_owned()
        };
        out.push(ExcludedApp { id, label });
    }
    out
}

/// Whether an id is a file path (the Windows executable path) rather than a bundle id; such an
/// id can be checked for existence.
pub(crate) fn looks_like_path(id: &str) -> bool {
    id.contains(['/', '\\'])
}

/// Windows keys an app by its executable path, so a path id is a stable id there, written with
/// `\`: an id, or a legacy text, written with `/` is folded to that form, so dedup, the picker,
/// the legacy tie and the driver all see one key for one path. Elsewhere the stable id is the
/// bundle id and a path can never match an app, so the id is dropped and the full path becomes
/// the entry's text, which Settings flags, until the app is picked — the path's basename would
/// be a name that likely matches nothing and might match the wrong app (#164).
pub(crate) fn normalize_path_id(mut app: ExcludedApp, ids_are_paths: bool) -> ExcludedApp {
    if ids_are_paths {
        if let Some(id) = app.id.as_mut().filter(|id| looks_like_path(id)) {
            *id = id.replace('/', "\\");
        } else if app.id.is_none() {
            let text = app.label.trim();
            if looks_like_path(text) {
                app.label = text.replace('/', "\\");
            }
        }
    } else if let Some(path) = app.id.take_if(|id| looks_like_path(id)) {
        app.label = path;
    }
    app
}

/// Resolves a legacy entry when its text is exactly one running app's id, then drops entries
/// that now name the same app. A name alone never rewrites the entry: display names are not
/// unique across apps, and rebinding on one could move the exclusion to a different app than
/// the one the user named, so name text stays a name (matched by name, flagged by Settings).
/// Ambiguous or unknown text stays as it is. Returns whether anything changed, so the caller
/// can save.
pub fn resolve_legacy_apps(apps: &mut Vec<ExcludedApp>, running: &[RunningApp]) -> bool {
    let mut changed = false;
    for app in apps.iter_mut().filter(|app| app.is_legacy()) {
        let text = app.label.trim().to_lowercase();
        if text.is_empty() {
            continue;
        }
        let mut matches = running
            .iter()
            .filter(|candidate| candidate.id.to_lowercase() == text);
        if let Some(found) = matches.next()
            && matches.next().is_none()
        {
            app.id = Some(found.id.clone());
            app.label = found.label.clone();
            changed = true;
        }
    }
    // A text entry that is an id and a picked entry can name the same app; one key is enough,
    // and the first is kept (it carries the oldest label).
    let mut kept: Vec<String> = Vec::with_capacity(apps.len());
    let before = apps.len();
    apps.retain(|app| {
        let key = app.key().to_lowercase();
        if kept.contains(&key) {
            false
        } else {
            kept.push(key);
            true
        }
    });
    changed || apps.len() != before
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
            denied_apps: vec![
                ExcludedApp {
                    id: Some("com.bank.app".into()),
                    label: "Bank".into(),
                },
                ExcludedApp {
                    id: None,
                    label: "Mail".into(),
                },
            ],
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""agent": "anthropic-api""#), "{raw}");
        assert!(raw.contains(r#""supportsImages": false"#), "{raw}");
        assert!(raw.contains(r#""recordActivity": true"#), "{raw}");
        assert!(raw.contains(r#""deniedApps""#), "{raw}");
        assert!(
            raw.contains(r#""id": "com.bank.app""#) && raw.contains(r#""label": "Mail""#),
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

    fn legacy(label: &str) -> ExcludedApp {
        ExcludedApp {
            id: None,
            label: label.into(),
        }
    }

    #[test]
    fn an_old_name_list_migrates_to_legacy_entries() {
        let raw = r#"{"deniedApps":["Mail","com.bank.app"]}"#;
        let settings: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(
            settings.denied_apps,
            [legacy("Mail"), legacy("com.bank.app")]
        );
        assert!(settings.denied_apps.iter().all(ExcludedApp::is_legacy));
    }

    #[test]
    fn a_loaded_deny_list_is_cleaned_but_not_truncated() {
        let mut apps = vec![
            legacy(" Mail "),
            legacy(""),
            legacy("mail"),
            legacy("Bank"),
            ExcludedApp {
                id: Some("com.bank.app".into()),
                label: String::new(),
            },
        ];
        apps.extend((0..=MAX_DENIED_APPS).map(|i| legacy(&format!("app-{i}"))));
        let cleaned = clean_denied_apps(apps);
        assert_eq!(cleaned.len(), MAX_DENIED_APPS + 4);
        assert_eq!(cleaned[0], legacy("Mail"));
        assert_eq!(cleaned[1], legacy("Bank"));
        assert_eq!(
            cleaned[2],
            ExcludedApp {
                id: Some("com.bank.app".into()),
                label: "com.bank.app".into(),
            },
            "an entry with only an id shows the id"
        );
    }

    #[test]
    fn a_loaded_over_long_entry_is_kept() {
        let long = "x".repeat(MAX_DENIED_APP_CHARS + 1);
        assert_eq!(clean_denied_apps(vec![legacy(&long)]), [legacy(&long)]);
    }

    #[test]
    fn a_loaded_deny_list_uses_unicode_case_folding() {
        let cleaned = clean_denied_apps(vec![legacy("Café"), legacy("CAFÉ")]);
        assert_eq!(cleaned, [legacy("Café")]);
    }

    #[test]
    fn a_legacy_text_resolves_only_when_it_is_one_running_apps_id() {
        let running = [
            RunningApp {
                id: "com.apple.mail".into(),
                label: "Mail".into(),
                windows: Some(2),
            },
            RunningApp {
                id: "com.example.notes".into(),
                label: "Notes".into(),
                windows: Some(1),
            },
            RunningApp {
                id: "com.example.notes-preview".into(),
                label: "Notes".into(),
                windows: Some(1),
            },
        ];
        let mut apps = vec![
            legacy(" mail "),
            legacy("com.apple.mail"),
            legacy("Notes"),
            legacy("Gone"),
        ];
        assert!(resolve_legacy_apps(&mut apps, &running));
        assert!(
            apps[0].is_legacy(),
            "a name that matches one running app's label stays a name: display names are not \
             unique, and rebinding on one could move the exclusion to another app"
        );
        assert_eq!(apps[1].id.as_deref(), Some("com.apple.mail"));
        assert_eq!(apps[1].label, "Mail");
        assert!(apps[2].is_legacy(), "a name never rebinds, matched or not");
        assert!(apps[3].is_legacy(), "nothing matches: keep the text");

        // A list with nothing left to resolve reports no change, so it is not saved again.
        assert!(!resolve_legacy_apps(&mut apps, &running));
    }

    #[test]
    fn a_text_entry_and_a_picked_entry_for_the_same_id_collapse() {
        let running = [RunningApp {
            id: "com.apple.mail".into(),
            label: "Mail".into(),
            windows: None,
        }];
        let picked = ExcludedApp {
            id: Some("com.apple.mail".into()),
            label: "Mail".into(),
        };
        let mut apps = vec![legacy("com.apple.mail"), picked.clone()];
        assert!(resolve_legacy_apps(&mut apps, &running));
        assert_eq!(apps, [picked], "one key for one app");
    }

    #[test]
    fn a_path_id_is_normalized_for_the_platform() {
        let converted = normalize_path_id(
            ExcludedApp {
                id: Some("/Applications/Mail.app/Contents/MacOS/Mail".into()),
                label: String::new(),
            },
            false,
        );
        assert!(
            converted.is_legacy(),
            "a path can never match a bundle id: keep it as visible, flagged text"
        );
        assert_eq!(
            converted.label,
            "/Applications/Mail.app/Contents/MacOS/Mail"
        );
        assert_eq!(
            normalize_path_id(
                ExcludedApp {
                    id: Some("C:\\Apps\\bank.exe".into()),
                    label: "Bank".into(),
                },
                false,
            ),
            ExcludedApp {
                id: None,
                label: "C:\\Apps\\bank.exe".into(),
            },
            "the full path stays the text: a basename would be a name that likely matches \
             nothing, or the wrong app"
        );
        // Windows: `/` folds to `\`, so dedup, the picker and the driver see one key per path.
        let folded = normalize_path_id(
            ExcludedApp {
                id: Some("C:/Apps/bank.exe".into()),
                label: "Bank".into(),
            },
            true,
        );
        assert_eq!(folded.id.as_deref(), Some("C:\\Apps\\bank.exe"));
        assert_eq!(folded.label, "Bank");
        let backslash = normalize_path_id(
            ExcludedApp {
                id: Some("C:\\Apps\\bank.exe".into()),
                label: "Bank".into(),
            },
            true,
        );
        assert_eq!(backslash.id.as_deref(), Some("C:\\Apps\\bank.exe"));
    }

    /// On Windows, `/` and `\` forms of one path are one key: loading collapses them.
    #[cfg(target_os = "windows")]
    #[test]
    fn slash_and_backslash_forms_of_one_path_collapse_on_windows() {
        let cleaned = clean_denied_apps(vec![
            ExcludedApp {
                id: Some("C:/Apps/bank.exe".into()),
                label: "Bank".into(),
            },
            ExcludedApp {
                id: Some("C:\\Apps\\bank.exe".into()),
                label: "Bank".into(),
            },
        ]);
        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].id.as_deref(), Some("C:\\Apps\\bank.exe"));
    }

    /// An entry saved before stable ids holds its path in the text; on Windows it is folded to
    /// the form the driver reports, so it can still tie to the app (#164).
    #[cfg(target_os = "windows")]
    #[test]
    fn a_legacy_path_entry_folds_and_ties_on_windows() {
        let settings: Settings =
            serde_json::from_str(r#"{"deniedApps":[" C:/Apps/bank.exe "]}"#).unwrap();
        let mut apps = clean_denied_apps(settings.denied_apps);
        assert_eq!(apps[0].label, "C:\\Apps\\bank.exe");
        let running = [RunningApp {
            id: "C:\\Apps\\bank.exe".into(),
            label: "Bank".into(),
            windows: Some(1),
        }];
        assert!(resolve_legacy_apps(&mut apps, &running));
        assert_eq!(apps[0].id.as_deref(), Some("C:\\Apps\\bank.exe"));
    }

    #[test]
    fn an_entry_with_only_an_id_loads_with_the_id_as_its_label() {
        let settings: Settings =
            serde_json::from_str(r#"{"deniedApps":[{"id":"com.bank.app"}]}"#).unwrap();
        let cleaned = clean_denied_apps(settings.denied_apps);
        assert_eq!(
            cleaned,
            [ExcludedApp {
                id: Some("com.bank.app".into()),
                label: "com.bank.app".into(),
            }]
        );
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
