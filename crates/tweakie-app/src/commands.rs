//! Commands the panel and Settings pages call.

use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, State};
use tweakie_agent_bridge::api::{AgentChoice, AgentError, ClaudeCodeProvider, ModelConfig};
use tweakie_contracts::{Issue, IssueKind};
use tweakie_driver::{Permission, PermissionState};
use tweakie_runtime::api::{Cancel, HuntInput, Lane, PanelState, fallback, hunt};
use tweakie_store::api::EvidenceCachePort;

use crate::settings::{
    ExcludedApp, HotKeyPreset, MAX_DENIED_APP_CHARS, MAX_DENIED_APPS, looks_like_path,
    normalize_path_id,
};
use crate::{App, PANEL, PANEL_WIDTH, lock};

// ---- panel ---------------------------------------------------------------------------------

pub fn emit_panel(app: &AppHandle) {
    let state = app.state::<App>();
    // Notes and snapshot under one lock: notes for one run never show under another.
    let snapshot = state.panel_snapshot();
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
        let shown = state.panel_snapshot();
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
    state.panel_snapshot()
}

#[tauri::command]
pub fn submit(app: AppHandle, state: State<'_, App>, question: String) {
    // The cache session this ask belongs to, captured before anything else can switch the
    // conversation: a later clear makes it stale and the hunt's inserts are refused (#4).
    let cache_session = state.evidence_cache.session();
    // The previous finished turn's base for this ask's text diff (#4, slice F), read under the
    // same lock as `begin`: a turn finishing between the two would otherwise leave this ask with
    // the turn before it as its base. Once `begin` takes the run, a later `finish` of the old
    // run is refused, so the cloned base is the one the model sees last in history.
    let Some((run, previous)) = ({
        let mut session = lock(&state.session);
        let previous = session.baseline();
        session.begin(&question).map(|run| (run, previous))
    }) else {
        return;
    };
    // A stale return tail from an abandoned submit must not keep recording. Do this only after
    // `begin` accepted the question: a second submit while one is running must not cancel the
    // first one's tail.
    state.cancel_return_tail();
    state.refresh_proxy();
    // The hunt's notes and trace belong to this ask.
    lock(&state.hunt_notes).take();
    lock(&state.hunt_trace).take();
    let Some(provider) = lock(&state.provider).clone() else {
        lock(&state.session).fail(run, AgentError::NotConfigured.to_string());
        return emit_panel(&app);
    };
    // The tail captured after the previous turn belongs to this one.
    if let Some(tail) = state.take_post_tail() {
        lock(&state.session).attach_tail(run, tail);
    }
    emit_panel(&app);

    let recording = state.recorder.is_recording();
    let supports_images = provider.supports_images();
    let tails = state.tails.clone();
    let tail_cancel = Cancel::default();
    *lock(&state.return_tail_cancel) = Some((run, tail_cancel.clone()));
    let hunt_cancel = Cancel::default();
    *lock(&state.hunt_cancel) = Some((run, hunt_cancel.clone()));
    let asked = question.trim().to_owned();
    let handle = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        let state = handle.state::<App>();
        // The hunt reads the packet captured before any Tweakie UI appeared, never the screen
        // again (invariant 6), so it runs on a blocking worker beside the grace (#4). The copies
        // happen here, off the command thread: the packet and clip carry screen frames.
        let (packet, clip) = {
            let session = lock(&state.session);
            (session.context().clone(), session.clip())
        };
        // Shared with the hunt: if it panics or is aborted, the ask still sends what the capture
        // had rather than an empty bundle (#4).
        let packet = Arc::new(packet);
        let hunting = Arc::clone(&packet);
        // The ask's full items go here, so its handles can be expanded later in this session
        // (#4, slice E).
        let cache = Arc::clone(&state.evidence_cache);
        let hunt = tauri::async_runtime::spawn_blocking(move || {
            hunt(
                HuntInput {
                    packet: &hunting,
                    clip,
                    question: &asked,
                    lane: Lane::Quick,
                    supports_images,
                    recording,
                    cache_session,
                    previous,
                },
                cache,
                hunt_cancel,
            )
        });
        // The grace and the tail block; keep them off the async workers.
        let tail = if recording {
            let cancel = tail_cancel.clone();
            tauri::async_runtime::spawn_blocking(move || tails.settle_return(cancel))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        // The user stayed in Tweakie: the first departure after this turn goes to the next.
        let stay = recording && tail.is_none();
        if !state.settle_return_tail(run, stay) {
            // A cancel, close, new conversation or resume already ended the run, so `fail` is a
            // no-op there. Turning recording off only cancels the tail, so end the run here
            // instead of leaving the panel busy with no answer.
            let ended = lock(&state.session).fail(
                run,
                "Recent activity was turned off while waiting for the after-asking tail.".into(),
            );
            if ended {
                emit_panel(&handle);
            }
            return;
        }
        if let Some(tail) = tail {
            if !lock(&state.session).attach_tail(run, tail) {
                return;
            }
            emit_panel(&handle);
        }

        // The question waits for both: the hunt's bundle and the settled tails. The session puts
        // the return tail on the bundle, as its own block (#4, slice D).
        let hunted = hunt.await;
        // A newer submit owns the slot by now if this run was abandoned: its notes and its hunt
        // are not ours to touch.
        {
            let mut slot = lock(&state.hunt_cancel);
            match slot.as_ref() {
                Some((owner, _)) if *owner == run => *slot = None,
                _ => {
                    // The hunt was stopped after the grace settled — recording turned off, a
                    // close, a new conversation. If the run is still live, end it here: nothing
                    // else would, and the panel would stay busy with no answer.
                    let ended = lock(&state.session).fail(
                        run,
                        "The hunt was stopped before this question could be sent.".into(),
                    );
                    if ended {
                        emit_panel(&handle);
                    }
                    return;
                }
            }
        }
        // Build the fallback only for a run that still owns its slot: an abandoned run's bundle
        // is never sent, so it must not spend the cache's room or copy its images (#4).
        let outcome = match hunted {
            Ok(outcome) => outcome,
            // A panicked or cancelled hunt must not cost the ask its context: send the capture
            // unfiltered and say why (#4).
            Err(e) => fallback(
                &packet,
                Issue::new(IssueKind::Failed, format!("the hunt did not finish: {e}")),
                state.evidence_cache.as_ref(),
                cache_session,
            ),
        };
        let notes: Vec<String> = outcome
            .issues
            .iter()
            .map(|issue| issue.message.clone())
            .collect();
        // The trace is the hunt's only upward channel (#170 rule 12): keep what the plan and the
        // executor decided beside the issues.
        let trace: Vec<String> = outcome
            .trace
            .iter()
            .map(|event| {
                let box_name = event
                    .source
                    .strip_prefix("hunter.")
                    .unwrap_or(&event.source);
                format!("{box_name}: {}", event.message)
            })
            .collect();
        // Keyed to this run, and written only while it is still the panel's: a task preempted by
        // a new conversation, a resume or a newer submit must not put its notes back over that
        // one's. The session lock comes first, as in `App::panel_snapshot` (#4).
        {
            let session = lock(&state.session);
            if session.run_id() == run {
                *lock(&state.hunt_notes) = Some((run, notes));
                *lock(&state.hunt_trace) = Some((run, trace));
            }
        }
        let Some(request) = lock(&state.session).request(run, outcome.bundle) else {
            // The run ended between the slot check and here: its hunt's notes describe an ask
            // that will never be sent. Clear only what this run wrote: a newer ask may already
            // own the slots.
            for slot in [&state.hunt_notes, &state.hunt_trace] {
                let mut slot = lock(slot);
                if slot.as_ref().is_some_and(|(owner, _)| *owner == run) {
                    *slot = None;
                }
            }
            return;
        };
        emit_panel(&handle);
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
    state.cancel_tails();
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
    state.cancel_tails();
    abort_task(&state);
    // The previous hunt's notes and trace describe a context this conversation no longer has.
    lock(&state.hunt_notes).take();
    lock(&state.hunt_trace).take();
    // So do its handles: the new conversation's items start a new cache session (#4, slice E).
    state.evidence_cache.clear();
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
    state.cancel_tails();
    abort_task(&state);
    // A resumed conversation brings its own context; the previous hunt's notes do not apply.
    lock(&state.hunt_notes).take();
    lock(&state.hunt_trace).take();
    // And its handles are gone with the session that minted them (#4, slice E).
    state.evidence_cache.clear();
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
    /// Base URL, model id and image support shared by the API choices. Flat so the page reads
    /// `s.baseUrl`, `s.model` and `s.supportsImages` directly.
    base_url: Option<String>,
    model: Option<String>,
    supports_images: bool,
    api_key_saved: bool,
    /// True when the key would come from the environment instead of secret storage.
    key_from_env: bool,
    /// Why secret storage cannot be used, e.g. while the driver is a stub.
    secret_note: Option<String>,
    hotkey: HotKeyPreset,
    hotkeys: Vec<Choice>,
    hotkey_note: Option<String>,
    record_activity: bool,
    /// False where the driver cannot pause recording; Settings then hides the switch.
    record_supported: bool,
    /// Apps excluded from every model-bound capture, by stable id where one is known.
    denied_apps: Vec<ExcludedApp>,
    /// Excluded ids that are file paths which no longer exist, so they cannot match an app.
    stale_apps: Vec<String>,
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
    let stored = match agent.secret_account() {
        Some(account) => state.stored_secret(account),
        None => Ok(None),
    };
    let key_from_env = match agent {
        AgentChoice::AnthropicApi => env_present(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]),
        AgentChoice::OpenAiCompatible => env_present(&["OPENAI_API_KEY"]),
        // The CLI's own login and the key saved in Settings are its only credentials.
        AgentChoice::ClaudeCode | AgentChoice::ClaudeCodeApiKey => false,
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
        base_url: settings.model.base_url,
        model: settings.model.model,
        supports_images: settings.model.supports_images,
        api_key_saved: matches!(stored, Ok(Some(_))),
        key_from_env,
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
        record_activity: settings.record_activity && state.can_record(),
        record_supported: state.can_record(),
        stale_apps: stale_apps(&settings.denied_apps),
        denied_apps: settings.denied_apps,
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

fn clean(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn env_present(names: &[&str]) -> bool {
    names.iter().any(|name| {
        std::env::var(name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    })
}

fn validate_model(agent: AgentChoice, config: &ModelConfig) -> Result<(), String> {
    if let Some(url) = config.base_url()
        && !(url.starts_with("https://") || url.starts_with("http://"))
    {
        return Err("The base URL must start with https:// or http://.".into());
    }
    if agent == AgentChoice::OpenAiCompatible && config.model().is_none() {
        return Err("Enter the model id for this OpenAI-compatible endpoint.".into());
    }
    Ok(())
}

#[tauri::command]
pub fn save_model(
    state: State<'_, App>,
    base_url: Option<String>,
    model: Option<String>,
    supports_images: bool,
) -> Result<(), String> {
    let agent = lock(&state.settings)
        .agent
        .unwrap_or_else(AgentChoice::detect);
    let config = ModelConfig {
        base_url: clean(base_url),
        model: clean(model),
        supports_images,
    };
    validate_model(agent, &config)?;
    lock(&state.settings).model = config;
    state.save_settings()?;
    state.reload_provider();
    Ok(())
}

/// Check the API endpoint with the values currently in Settings, without saving them. An
/// entered key is used for the check only; otherwise the saved key (or development environment
/// fallback) is used.
#[tauri::command]
pub async fn test_connection(
    state: State<'_, App>,
    base_url: Option<String>,
    model: Option<String>,
    supports_images: bool,
    api_key: Option<String>,
) -> Result<String, String> {
    let agent = lock(&state.settings)
        .agent
        .unwrap_or_else(AgentChoice::detect);
    let config = ModelConfig {
        base_url: clean(base_url),
        model: clean(model),
        supports_images,
    };
    validate_model(agent, &config)?;
    let key = match clean(api_key) {
        Some(key) => Some(key),
        None => agent
            .secret_account()
            .and_then(|account| state.stored_secret(account).ok().flatten()),
    };
    tweakie_agent_bridge::api::test_connection(agent, &config, key).await
}

#[tauri::command]
pub fn save_api_key(state: State<'_, App>, key: String) -> Result<(), String> {
    let agent = lock(&state.settings)
        .agent
        .unwrap_or_else(AgentChoice::detect);
    let account = agent
        .secret_account()
        .ok_or("Claude Code uses its own login and does not need an API key.")?;
    let key = key.trim();
    if key.is_empty() {
        return Err("Enter an API key first.".into());
    }
    state
        .driver
        .secret_set(account, key)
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
pub fn set_record_activity(
    app: AppHandle,
    state: State<'_, App>,
    enabled: bool,
) -> Result<(), String> {
    state.set_recording(&app, enabled)
}

/// One row of the Settings app picker (#164).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningAppRow {
    id: String,
    label: String,
    /// Visible windows, where the platform counts them.
    windows: Option<usize>,
}

/// The apps running now, for the Settings picker (#164). `async` keeps the window walk and the
/// per-app name lookups off the main thread, so the page does not freeze while they run.
#[tauri::command(async)]
pub fn running_apps(state: State<'_, App>) -> Result<Vec<RunningAppRow>, String> {
    state
        .driver
        .running_apps()
        .map_err(|e| e.to_string())
        .map(|apps| {
            apps.into_iter()
                .map(|app| RunningAppRow {
                    id: app.id,
                    label: app.label,
                    windows: app.windows,
                })
                .collect()
        })
}

/// Path ids that no longer exist. Such an entry can never match an app, so Settings says so.
fn stale_apps(apps: &[ExcludedApp]) -> Vec<String> {
    apps.iter()
        .filter_map(|app| app.id.as_deref())
        .filter(|id| looks_like_path(id) && !std::path::Path::new(id).exists())
        .map(str::to_owned)
        .collect()
}

/// The exclusion list as saved, for the Settings page: entries after any legacy upgrade and the
/// entries whose path no longer exists (#164).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeniedAppsState {
    apps: Vec<ExcludedApp>,
    stale_apps: Vec<String>,
}

/// Replaces the apps kept out of model-bound context (#164). Entries are trimmed, empty ones
/// dropped and duplicates (ignoring case, by id or legacy name) removed. Saved and applied at
/// once, even while recording. Returns what is now saved, after any legacy entry whose text is
/// a running app's id was tied to it, so the page shows the stable ids it will match by.
/// `async` for the same reason as `running_apps`: saving applies the list at once, which may
/// walk the windows.
#[tauri::command(async)]
pub fn set_denied_apps(
    state: State<'_, App>,
    apps: Vec<ExcludedApp>,
) -> Result<DeniedAppsState, String> {
    let previous = lock(&state.settings).denied_apps.clone();
    let apps = normalize_denied_apps(apps, &previous)?;
    let before = {
        let mut settings = lock(&state.settings);
        let before = settings.denied_apps.clone();
        settings.denied_apps = apps;
        before
    };
    if let Err(e) = state.save_settings() {
        lock(&state.settings).denied_apps = before;
        return Err(e);
    }
    state.apply_denied_apps();
    let apps = lock(&state.settings).denied_apps.clone();
    Ok(DeniedAppsState {
        stale_apps: stale_apps(&apps),
        apps,
    })
}

/// Trims, drops blanks, removes case-insensitive duplicates and then enforces the caps. Filtering
/// comes first so blanks or duplicates cannot use up the entry cap; an entry that cannot be kept
/// is an error, never silently dropped, since the app would keep being recorded. A path id is
/// folded to `\` form on Windows, and becomes text where paths are not stable ids (macOS) (#164).
fn normalize_denied_apps(
    apps: Vec<ExcludedApp>,
    previous: &[ExcludedApp],
) -> Result<Vec<ExcludedApp>, String> {
    let mut out: Vec<ExcludedApp> = Vec::new();
    for app in apps {
        let app = normalize_path_id(app, cfg!(target_os = "windows"));
        let id = app
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let label = app.label.trim().to_owned();
        let key = id.as_deref().unwrap_or(&label);
        if key.is_empty() {
            continue;
        }
        let folded = key.to_lowercase();
        // A hand-edited over-long entry is kept at load; let it pass here so it does not block
        // removing or adding a different app. Only a newly introduced over-long entry is refused.
        let already = previous
            .iter()
            .any(|seen| seen.key().to_lowercase() == folded);
        if !already && key.chars().count() > MAX_DENIED_APP_CHARS {
            return Err(format!(
                "Entry is longer than {MAX_DENIED_APP_CHARS} characters."
            ));
        }
        if out.iter().any(|seen| seen.key().to_lowercase() == folded) {
            continue;
        }
        let label = if label.is_empty() {
            key.to_owned()
        } else {
            label
        };
        out.push(ExcludedApp { id, label });
    }
    // A loaded list that is already over the cap must still be editable down; only a change that
    // grows it is rejected.
    if out.len() > MAX_DENIED_APPS && out.len() > previous.len() {
        return Err(format!(
            "At most {MAX_DENIED_APPS} apps can be denied; remove one first."
        ));
    }
    Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_state_exposes_flat_model_fields() {
        let state = SettingsState {
            agent: AgentChoice::OpenAiCompatible,
            agents: Vec::new(),
            provider: Some("OpenAI-compatible (mock)".into()),
            base_url: Some("https://api.example.com/v1".into()),
            model: Some("mock".into()),
            supports_images: false,
            api_key_saved: true,
            key_from_env: false,
            secret_note: None,
            hotkey: HotKeyPreset::CtrlOptT,
            hotkeys: Vec::new(),
            hotkey_note: None,
            record_activity: false,
            record_supported: false,
            denied_apps: vec![legacy("Mail")],
            stale_apps: Vec::new(),
            permissions: Vec::new(),
            platform: "Windows",
        };
        let json = serde_json::to_value(state).unwrap();
        assert_eq!(json["baseUrl"], "https://api.example.com/v1");
        assert_eq!(json["model"], "mock");
        assert_eq!(json["supportsImages"], false);
        assert_eq!(json["apiKeySaved"], true);
        assert_eq!(json["keyFromEnv"], false);
        assert_eq!(json["deniedApps"], serde_json::json!([{ "label": "Mail" }]));
    }

    fn legacy(label: &str) -> ExcludedApp {
        ExcludedApp {
            id: None,
            label: label.into(),
        }
    }

    fn named(id: &str, label: &str) -> ExcludedApp {
        ExcludedApp {
            id: Some(id.into()),
            label: label.into(),
        }
    }

    #[test]
    fn only_a_missing_path_id_is_flagged() {
        let missing = std::env::temp_dir()
            .join(format!("tweakie-missing-app-{}", std::process::id()))
            .join("gone.exe");
        let apps = [
            named(&missing.to_string_lossy(), "Gone"),
            named("com.bank.app", "Bank"),
            legacy("Mail"),
        ];
        assert_eq!(stale_apps(&apps), [missing.to_string_lossy().into_owned()]);
    }

    #[test]
    fn denied_apps_are_trimmed_and_deduplicated() {
        assert_eq!(
            normalize_denied_apps(
                vec![
                    legacy(" Mail "),
                    legacy(""),
                    legacy("mail"),
                    named(" com.bank.app ", " Bank "),
                    named("  ", "  "),
                ],
                &[]
            )
            .unwrap(),
            vec![legacy("Mail"), named("com.bank.app", "Bank")]
        );
    }

    #[test]
    fn an_entry_without_a_label_shows_its_id() {
        assert_eq!(
            normalize_denied_apps(vec![named("com.bank.app", " ")], &[]).unwrap(),
            [named("com.bank.app", "com.bank.app")]
        );
    }

    #[test]
    fn blanks_cannot_use_up_the_deny_list_cap() {
        let mut apps = vec![legacy(""); MAX_DENIED_APPS];
        apps.push(legacy("Mail"));
        assert_eq!(
            normalize_denied_apps(apps, &[]).unwrap(),
            vec![legacy("Mail")]
        );
    }

    #[test]
    fn an_entry_that_cannot_be_kept_is_an_error() {
        let long = "secret".repeat(MAX_DENIED_APP_CHARS);
        let error = normalize_denied_apps(vec![legacy(&long)], &[]).unwrap_err();
        assert!(!error.contains(&long), "the value is not echoed back");

        let too_many: Vec<ExcludedApp> = (0..=MAX_DENIED_APPS)
            .map(|i| legacy(&format!("app-{i}")))
            .collect();
        assert!(normalize_denied_apps(too_many, &[]).is_err());
    }

    #[test]
    fn a_stored_over_long_entry_does_not_block_other_edits() {
        let long = "x".repeat(MAX_DENIED_APP_CHARS + 1);
        let previous = vec![legacy(&long), legacy("Mail")];
        let edited = vec![legacy(&long), legacy("Mail"), legacy("Bank")];
        assert!(normalize_denied_apps(edited, &previous).is_ok());

        let new_long = "y".repeat(MAX_DENIED_APP_CHARS + 1);
        assert!(normalize_denied_apps(vec![legacy(&new_long)], &[]).is_err());
    }

    #[test]
    fn a_loaded_list_over_the_cap_can_shrink() {
        let previous: Vec<ExcludedApp> = (0..=MAX_DENIED_APPS)
            .map(|i| legacy(&format!("app-{i}")))
            .collect();
        let mut shrinking = previous.clone();
        shrinking.remove(0);
        assert!(normalize_denied_apps(shrinking, &previous).is_ok());
        let mut growing = previous.clone();
        growing.push(legacy("another"));
        assert!(normalize_denied_apps(growing, &previous).is_err());
    }
}
