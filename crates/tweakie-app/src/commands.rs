//! Commands the panel and Settings pages call.

use std::time::UNIX_EPOCH;

use serde::Serialize;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, State};
use tweakie_agent_bridge::api::{AgentChoice, AgentError, AnthropicProvider, ClaudeCodeProvider};
use tweakie_driver::{Permission, PermissionState};
use tweakie_runtime::api::PanelState;

use crate::settings::HotKeyPreset;
use crate::{App, PANEL, PANEL_WIDTH, lock};

// ---- panel ---------------------------------------------------------------------------------

pub fn emit_panel(app: &AppHandle) {
    let state = app.state::<App>();
    let snapshot = lock(&state.session).snapshot(state.panel_notes());
    let _ = app.emit_to(PANEL, "panel-state", snapshot);
}

pub fn abort_task(state: &App) {
    if let Some(task) = lock(&state.task).take() {
        task.abort();
    }
}

/// Debug builds under `TWEAKIE_SMOKE_QUESTION`: log the panel state once an answer ends.
fn log_smoke(state: &App) {
    if cfg!(debug_assertions) && std::env::var_os("TWEAKIE_SMOKE_QUESTION").is_some() {
        let shown = lock(&state.session).snapshot(state.panel_notes());
        if !shown.busy {
            eprintln!(
                "tweakie smoke: {}",
                serde_json::to_string(&shown).unwrap_or_default()
            );
        }
    }
}

#[tauri::command]
pub fn panel_state(state: State<'_, App>) -> PanelState {
    lock(&state.session).snapshot(state.panel_notes())
}

#[tauri::command]
pub fn submit(app: AppHandle, state: State<'_, App>, question: String) {
    let Some((run, request)) = lock(&state.session).begin(&question) else {
        return;
    };
    let Some(provider) = lock(&state.provider).clone() else {
        lock(&state.session).fail(run, AgentError::NotConfigured.to_string());
        return emit_panel(&app);
    };
    emit_panel(&app);

    let handle = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        let state = handle.state::<App>();
        let mut stream = provider.ask(request);
        while let Some(item) = stream.next().await {
            let mut session = lock(&state.session);
            let live = match item {
                Ok(output) => session.apply(run, output),
                Err(e) => session.fail(run, e.to_string()),
            };
            drop(session);
            log_smoke(&state);
            if !live {
                return;
            }
            emit_panel(&handle);
        }
        let finished = lock(&state.session).finish(run);
        if let Some(conversation) = finished {
            if let Err(e) = lock(&state.store).save(&conversation) {
                eprintln!("tweakie: could not save history: {e}");
            }
            emit_panel(&handle);
            log_smoke(&state);
        }
    });
    abort_task(&state);
    *lock(&state.task) = Some(task);
}

#[tauri::command]
pub fn cancel(app: AppHandle, state: State<'_, App>) {
    abort_task(&state);
    lock(&state.session).cancel();
    emit_panel(&app);
}

#[tauri::command]
pub fn close_panel(app: AppHandle) {
    crate::hide_panel(&app);
}

#[tauri::command]
pub fn new_conversation(app: AppHandle, state: State<'_, App>) {
    abort_task(&state);
    lock(&state.session).new_conversation();
    emit_panel(&app);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    id: String,
    title: String,
    turns: usize,
    /// Milliseconds since the Unix epoch.
    updated_at: Option<u64>,
}

#[tauri::command]
pub fn history(state: State<'_, App>) -> Vec<HistoryItem> {
    lock(&state.store)
        .conversations()
        .iter()
        .map(|c| HistoryItem {
            id: c.id.to_string(),
            title: c.title().to_owned(),
            turns: c.turns.len(),
            updated_at: c
                .updated_at()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64),
        })
        .collect()
}

#[tauri::command]
pub fn resume(app: AppHandle, state: State<'_, App>, id: String) -> Result<(), String> {
    let past = lock(&state.store)
        .conversations()
        .iter()
        .find(|c| c.id.to_string().eq_ignore_ascii_case(&id))
        .cloned()
        .ok_or("That conversation is no longer in history.")?;
    abort_task(&state);
    lock(&state.session).resume(past);
    emit_panel(&app);
    Ok(())
}

#[tauri::command]
pub fn clear_history(state: State<'_, App>) -> Result<(), String> {
    lock(&state.store).clear().map_err(|e| e.to_string())
}

/// The panel sizes itself to its content.
#[tauri::command]
pub fn resize_panel(app: AppHandle, height: f64) {
    if let Some(panel) = app.get_webview_window(PANEL) {
        let _ = panel.set_size(LogicalSize::new(PANEL_WIDTH, height.clamp(60.0, 640.0)));
    }
}

#[tauri::command]
pub fn open_settings_window(app: AppHandle) {
    crate::open_settings(&app);
}

// ---- settings ------------------------------------------------------------------------------

#[derive(Serialize)]
pub struct Choice {
    id: serde_json::Value,
    title: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRow {
    id: &'static str,
    label: &'static str,
    granted: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsState {
    agent: AgentChoice,
    agents: Vec<Choice>,
    /// Name of the connected provider, if the current choice is usable.
    provider: Option<String>,
    api_key_saved: bool,
    /// Why secret storage cannot be used, e.g. while the driver is a stub.
    secret_note: Option<String>,
    hotkey: HotKeyPreset,
    hotkeys: Vec<Choice>,
    hotkey_note: Option<String>,
    permissions: Vec<PermissionRow>,
    platform: &'static str,
}

const PERMISSIONS: [(&str, Permission); 3] = [
    ("screenCapture", Permission::ScreenCapture),
    ("accessibility", Permission::Accessibility),
    ("automation", Permission::Automation),
];

#[tauri::command]
pub fn settings_state(state: State<'_, App>) -> SettingsState {
    let settings = lock(&state.settings).clone();
    let agent = settings.agent.unwrap_or_else(AgentChoice::detect);
    let stored = match agent {
        AgentChoice::AnthropicApi => state.stored_api_key(),
        AgentChoice::ClaudeCode => Ok(None),
    };
    let statuses = state.driver.permissions();
    SettingsState {
        agent,
        agents: AgentChoice::ALL
            .iter()
            .map(|c| Choice {
                id: serde_json::to_value(c).unwrap_or_default(),
                title: c.title().into(),
            })
            .collect(),
        provider: lock(&state.provider).as_ref().map(|p| p.display_name()),
        api_key_saved: matches!(stored, Ok(Some(_))),
        secret_note: stored.err(),
        hotkey: settings.hotkey,
        hotkeys: HotKeyPreset::ALL
            .iter()
            .map(|h| Choice {
                id: serde_json::to_value(h).unwrap_or_default(),
                title: h.title(),
            })
            .collect(),
        hotkey_note: lock(&state.hotkey_note).clone(),
        permissions: PERMISSIONS
            .iter()
            .filter_map(|(id, p)| {
                let status = statuses.iter().find(|s| s.permission == *p)?;
                Some(PermissionRow {
                    id,
                    label: p.label(),
                    granted: match status.state {
                        PermissionState::Granted => Some(true),
                        PermissionState::Denied => Some(false),
                        PermissionState::Unknown => None,
                    },
                })
            })
            .collect(),
        platform: state.driver.platform().name(),
    }
}

#[tauri::command]
pub fn set_agent(state: State<'_, App>, agent: AgentChoice) -> Result<(), String> {
    lock(&state.settings).agent = Some(agent);
    state.reload_provider();
    state.save_settings()
}

#[tauri::command]
pub fn save_api_key(state: State<'_, App>, key: String) -> Result<(), String> {
    state
        .driver
        .secret_set(AnthropicProvider::SECRET_ACCOUNT, key.trim())
        .map_err(|e| format!("Could not save the key: {e}"))?;
    state.reload_provider();
    Ok(())
}

#[tauri::command]
pub async fn claude_code_status() -> String {
    let Some(exe) = ClaudeCodeProvider::locate() else {
        return "Claude Code CLI not found. Install it from claude.com/claude-code.".into();
    };
    if ClaudeCodeProvider::new(&exe).is_logged_in().await {
        format!("✓ Logged in ({})", exe.display())
    } else {
        "Not logged in. Run `claude auth login` in a terminal, then re-check.".into()
    }
}

#[tauri::command]
pub fn set_hotkey(
    app: AppHandle,
    state: State<'_, App>,
    hotkey: HotKeyPreset,
) -> Result<Option<String>, String> {
    lock(&state.settings).hotkey = hotkey;
    state.save_settings()?;
    Ok(state.register_hotkey(&app))
}

#[tauri::command]
pub fn request_permission(state: State<'_, App>, id: String) -> Result<(), String> {
    let (_, permission) = PERMISSIONS
        .iter()
        .find(|(name, _)| *name == id)
        .ok_or("Unknown permission")?;
    state
        .driver
        .request_permission(*permission)
        .map_err(|e| e.to_string())
}
