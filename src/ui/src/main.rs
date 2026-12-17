//! Tweakie tray app. Port of the Swift app's `AppDelegate`: a tray icon with a menu, a global
//! hotkey, and a floating panel that answers questions about what was on screen.
//!
//! Everything OS-specific goes through the platform's [`OsDriver`]; this crate only uses Tauri's
//! cross-platform APIs. Where a platform does not implement part of capture, the driver reports
//! `Unsupported`: the panel shows those notes, and the tray's "Ask Tweakie" item still opens it.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod commands;
mod companion;
mod export;
mod i18n;
mod proactive;
mod reader_job;
mod settings;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ambient_rt::api::{
    ActionGate, ActionOffer, ActionRenewal, ActionView, AnalysisResult, BubbleOutcome, Cancel,
    Consent, ContentOffer, ContentWritePort, DesktopBinding, DraftLane, DraftSource, GateDecision,
    InteractionKind, Ledger, LookHost, LookInput, LookSignals, MAX_IN_FLIGHT, ModelCallOrigin,
    ModelMode, ModelRouter, PanelState, Poll, PollReason, PostTail, Session, Tails, ToolMetrics,
    WindowFrame, current_body_hash, focus_started_at, system_proxy,
};
use contracts::{AttentionTail, ModelRouteKind, OutputGrade, ScreenRect};
use driver::{DisplayId, DriverError, HotKey, HotKeyId, InputEvent, Key, Modifiers, OsDriver};
use engines::api::Engines;
use guard::api::{AuditLog, Guard, PolicyStore};
use media_manager::api::{
    Conversation, ConversationStore, EvidenceCache, MediaManager, UsageStore,
};
use model_call::api::{AgentChoice, AgentProvider, ProxySettings, ToolSupport};
use probe::api::{SensePort, TextSampler, TextSamplerHandle};
use protocols::api::{
    AudioReader, DocumentReader, LivePositionProviders, LiveTextReader, NotepadPositionProvider,
    OfficePositionProvider, PdfReader, ReaderRegistry, VideoReader, WebPageReader,
    WpsPositionProvider,
};
use recorder::api::Recorder;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, PhysicalPosition, RunEvent,
    WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry,
};

use crate::companion::{
    AVATAR, AVATAR_SIZE, AvatarMotionController, AvatarView, BUBBLE, BUBBLE_SIZE, BubbleOrigin,
    ChatboxSide, CompanionCoordinator, CompanionStep, HIGHLIGHT, TeleportAction, TeleportDecision,
    TeleportGate, follow_chatbox_side, is_cursor_near_avatar, is_cursor_over_avatar_body,
    normalize_to_screen_rect, place_chatbox_near_avatar, place_chatbox_on_side,
};
use crate::i18n::{fill, tr};
use crate::reader_job::{LATE_READ_GRACE, ReaderJob};
use crate::settings::Settings;
use serde::Serialize;

pub const PANEL: &str = "panel";
pub const SETTINGS: &str = "settings";
const PANEL_WIDTH: f64 = 460.0;
/// The height of a fresh opening card (signature, one spoken line, input and suggestions); the
/// side is chosen from this on open. The page measures the rest and sends `resize_panel`.
const PANEL_COMPACT_HEIGHT: f64 = 200.0;
const TRAY: &str = "tweakie";
/// How far back an ask reads the recent-activity buffer: the event ring's whole extent, derived
/// from the same rules the Recorder's retention uses (spec §5.1). A fixed shorter window would
/// make a proactive look summarize less history than its own interval (#388).
fn attention_window(rule_set: &rules::RuleSet) -> Duration {
    Duration::from_secs(rule_set.proactive.event_window_secs())
}
/// How long a pointer-over latch survives failed cursor reads before it is treated as lost.
const CHATBOX_HOVER_HOLD_MS: u64 = 250;
#[cfg(target_os = "macos")]
const PANEL_RADIUS: f64 = 16.0;

fn current_driver() -> Arc<dyn OsDriver> {
    #[cfg(target_os = "macos")]
    return Arc::new(driver_macos::MacDriver::new());
    #[cfg(windows)]
    return Arc::new(driver_windows::WindowsDriver::new());
    #[allow(unreachable_code)]
    Arc::new(driver::UnsupportedDriver)
}

/// The read-only readers one look consults, in the order the ladder tries them (spec §2.4.1①).
/// The generic accessible-text reader stays last: it runs only when no specific reader produced
/// evidence (#240). The WPS adapter serves both the document reader's live position and the PDF
/// reader's page seam.
fn build_readers(driver: Arc<dyn OsDriver>) -> Arc<ReaderRegistry> {
    let wps = Arc::new(WpsPositionProvider::new(driver.clone()));
    Arc::new(ReaderRegistry::new(vec![
        Arc::new(WebPageReader::new()),
        Arc::new(VideoReader::new()),
        Arc::new(AudioReader::new()),
        Arc::new(PdfReader::with_page_provider(wps.clone())),
        Arc::new(DocumentReader::with_position_provider(Arc::new(
            LivePositionProviders::new(vec![
                Arc::new(OfficePositionProvider::new()),
                wps as Arc<dyn protocols::api::DocumentPositionProvider>,
                Arc::new(NotepadPositionProvider::new(driver.clone())),
            ]),
        ))),
        Arc::new(LiveTextReader::new(driver)),
    ]))
}

/// The action waiting for the user's confirmation, with the registry that offered it. The
/// registry holds this run's snapshot store, so the reference the model read still resolves when
/// the user confirms. UI-only: neither this nor its ticket leaves the process.
pub struct PendingAction {
    pub offer: ActionOffer,
    pub engines: Arc<Engines>,
    /// Re-checks the capture gates at click time: the confirmation may age on screen.
    pub gate: ActionGate,
    /// Renews the snapshot store after a scroll that ran from the panel rather than the tool.
    pub renewal: ActionRenewal,
    /// The conversation generation the card was offered in, so an authorization click that
    /// arrives after a new or resumed conversation started is refused instead of granting into it.
    pub generation: u64,
    /// The last click asked for a standing authorization, but the verb is irreversible now. The
    /// restored card explains the refusal and disables the standing choice until it is answered.
    pub always_refused: bool,
}

/// The content write waiting for the user's authorization, with the port that will run it. The
/// card belongs to the conversation that offered it, so a click after a new or resumed
/// conversation is refused instead of granting into it. UI-only: the request's value never leaves
/// the process.
pub struct PendingContent {
    pub offer: ContentOffer,
    pub write: Arc<dyn ContentWritePort>,
    pub generation: u64,
}

/// The panel's one card: an action awaiting confirmation or authorization, or a content write
/// awaiting authorization.
pub enum PendingCard {
    Action(Box<PendingAction>),
    Content(Box<PendingContent>),
}

/// The panel's action card and the generation it belongs to, under one lock. A clear (a new ask,
/// a cancel, a new conversation or a resume) and an outcome write therefore cannot interleave: a
/// worker that captured `epoch` before the clear sees the new value and drops its write.
#[derive(Default)]
pub struct ActionState {
    pub pending: Option<PendingCard>,
    pub last: Option<ActionView>,
    /// Bumped whenever the card is dropped.
    pub epoch: u64,
}

/// The action policy of this build: default deny until the settings wiring lands (the next P6
/// slice). Guard still owns the e-stop, budgets and single-use tickets in memory.
/// App-wide state, managed by Tauri.
pub struct App {
    pub driver: Arc<dyn OsDriver>,
    settings_path: PathBuf,
    pub settings: Mutex<Settings>,
    /// The rule tables (`rules.toml`, else the documented defaults). Held behind a mutex so the
    /// settings page can reload them once it writes the file (S6-6).
    pub rules: Mutex<rules::RuleSet>,
    /// Why Settings is using the defaults although a rules file exists, so a typo cannot
    /// silently drop the Visual list or widen a budget.
    pub rules_note: Mutex<Option<String>>,
    /// The one-time #417 allowlist migration's note, shown on Access. Kept apart from
    /// `rules_note`: that one means the rules file was rejected, which this is not.
    pub app_access_note: Mutex<Option<String>>,
    /// Where the settings page writes the rule tables.
    pub rules_path: PathBuf,
    /// Serializes the rule read-edit-write cycles. Every save writes the same temp path and
    /// renames it, so two overlapping saves could install a partial file (F5).
    pub rules_save: Mutex<()>,
    /// The `rules.toml` modification time this app last loaded or wrote. Settings compares it
    /// with the file on disk to offer Reload after a hand edit (S6-6 slice 3).
    pub rules_mtime: Mutex<Option<SystemTime>>,
    /// The proactive switch's authority (`BubbleGate`): consent, the off switch and today's
    /// counts. Settings edits the numbers; only an answered prompt or the switch turns it on.
    pub gate: Mutex<ambient_rt::api::BubbleGate>,
    pub provider: Mutex<Option<Arc<dyn AgentProvider>>>,
    /// Whether the proactive judge has a one-shot agent, and why not when it does not. The agent
    /// is the one `provider` exposes, so both modes share one connection.
    pub judge: Mutex<proactive::JudgeStatus>,
    /// The one proactive draft waiting in the tray, if any. Memory only and session-scoped; the
    /// tray names it and opens it, never showing it on its own.
    pub drafts: Mutex<DraftLane>,
    /// The OS proxy `provider` was built with.
    proxy: Mutex<ProxySettings>,
    pub store: Mutex<ConversationStore>,
    pub session: Mutex<Session>,
    /// The one action-policy gate (P6, ADR-0004). Every `act` invoke passes it inside the
    /// engine registry; the default policy grants nothing.
    pub guard: Arc<Guard>,
    /// The action card: a pending confirmation, the last outcome, and the generation both
    /// belong to.
    pub action: Mutex<ActionState>,
    /// The full items behind this conversation's drill-down handles (#4, slice E). Memory only,
    /// and cleared whenever the panel starts a new conversation or resumes another.
    pub evidence_cache: Arc<EvidenceCache>,
    /// The L1 owner for ephemeral frames and, later, metadata/artifact writes (#243). It opens
    /// lazily, so constructing it writes nothing; in-process capture will inject it through
    /// `ambient_rt::api::media_port` once the desktop Probe client lands (#242).
    pub media: Arc<Mutex<MediaManager>>,
    /// The read-only readers one look consults (spec §2.4.1). Built once; a look samples its
    /// own context and asks them before the panel appears.
    pub readers: Arc<ReaderRegistry>,
    /// The look's reader read still running; submit joins it instead of reading a second time
    /// once the panel is frontmost (spec §3.0).
    pub reader_job: Mutex<Option<Arc<ReaderJob>>>,
    pub task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    /// The in-memory recent-activity buffer (ADR-0003); runs only while the setting is on.
    pub recorder: Arc<Recorder>,
    /// The grace, return tail and post-tail watcher (ADR-0003).
    pub tails: Tails,
    /// The post-tail watcher for this conversation; dropping it cancels the watch.
    pub post_tail: Mutex<Option<PostTail>>,
    /// The run and token that stop a return tail being recorded for the current submit.
    pub return_tail_cancel: Mutex<Option<(u64, Cancel)>>,
    /// Serializes policy changes with the final provider-send check, so a cloned request cannot
    /// cross a revocation boundary.
    policy_change: Mutex<()>,
    /// The run and token that stop the hunt still running for it (#4).
    pub hunt_cancel: Mutex<Option<(u64, Cancel)>>,
    /// The token the current run's tool calls check, cancelled with every ask that ends.
    pub tool_cancel: Mutex<Option<(u64, Cancel)>>,
    /// Why the last hunt could not gather what it wanted, keyed to its run so notes written
    /// after a new conversation or resume cannot show under another ask.
    pub hunt_notes: Mutex<Option<(u64, Vec<String>)>>,
    /// What the last hunt's plan and executor decided (#170 rule 12), shown beside the notes.
    pub hunt_trace: Mutex<Option<(u64, Vec<String>)>>,
    /// Held while the recorder and tray are brought in line with the setting, so overlapping
    /// toggles take turns and the last one decides.
    recorder_control: Mutex<()>,
    hotkey_id: Mutex<Option<HotKeyId>>,
    /// Why the hotkey is not registered, shown in the panel and Settings.
    pub hotkey_note: Mutex<Option<String>>,
    /// The action e-stop's fixed shortcut, registered beside the ask hotkey.
    estop_id: Mutex<Option<HotKeyId>>,
    /// Why the failed-closed default policy is in force, refreshed from Guard on every panel
    /// snapshot, so it clears once the file reads again. A set note means every action is
    /// refused.
    pub guard_note: Mutex<Option<String>>,
    /// Why the e-stop shortcut could not be registered. Separate from [`Self::guard_note`],
    /// because a missing shortcut does not disable actions: the tray and the panel still stop.
    pub estop_note: Mutex<Option<String>>,
    /// The last failed e-stop stop/resume, as the sentence the panel shows. A later stored
    /// change clears it, so a stale warning never outlives the failure it describes.
    pub action_note: Mutex<Option<String>>,
    /// The tray's stop/resume item, so its title follows the gate.
    action_item: OnceLock<MenuItem<Wry>>,
    ask_item: OnceLock<MenuItem<Wry>>,
    record_item: OnceLock<CheckMenuItem<Wry>>,
    /// The tray's proactive switch (#420). Enabled only while recording is on, and its check
    /// follows the gate.
    proactive_item: OnceLock<CheckMenuItem<Wry>>,
    /// The tray's draft item; enabled only while a draft is waiting.
    draft_item: OnceLock<MenuItem<Wry>>,
    /// The app handle, set once during setup so a policy change made off the main thread can
    /// tell an open panel to drop a card it already took from the lane.
    handle: OnceLock<AppHandle>,
    pub companion: Mutex<CompanionCoordinator>,
    /// The side the open cat-anchored chatbox is on; `None` while it is closed.
    pub chatbox_side: Mutex<Option<ChatboxSide>>,
    /// The chatbox's logical size, kept in sync by `resize_panel`.
    pub chatbox_size: Mutex<(f64, f64)>,
    /// The avatar position the window is actually showing (the motion controller's in-between
    /// frame), not the engine's destination. The open chatbox follows this while the cat walks.
    displayed_avatar: Mutex<ScreenRect>,
    /// The monitor `displayed_avatar` belongs to. Mixed-DPI logical rects can overlap, so the
    /// area a point falls in is ambiguous; the monitor the cat was actually placed on is not.
    displayed_monitor: Mutex<Option<MonitorInfo>>,
    /// The Probe's stable-page sampler (#384). It reads the foreground page into the text ring;
    /// dropping this handle stops it.
    _text_sampler: TextSamplerHandle,
    /// The proactive look's schedule and its retained diagnostics. Set once during setup, before
    /// the companion thread starts, so Settings can export the same timeline the loop records.
    pub look_host: OnceLock<Arc<Mutex<LookHost>>>,
    /// The tool-call metadata timeline: every dispatched tool call and authorization cards.
    pub tool_metrics: Arc<Mutex<ToolMetrics>>,
    /// The last evaluation export this process wrote. "Open containing folder" reveals this
    /// path, never one the page supplies (#534).
    pub last_export: Mutex<Option<PathBuf>>,
}

/// One walk leg, interpolated in physical pixels between its endpoints; `from`/`to` are the
/// global logical endpoints the physical positions were mapped from.
#[derive(Clone, Copy)]
struct WalkLeg {
    start: (f64, f64),
    end: (f64, f64),
    from: (f64, f64),
    to: (f64, f64),
}

impl WalkLeg {
    /// The physical position of a logical frame point projected onto this leg. Physical pixels
    /// are continuous across displays, so a mixed-DPI boundary cannot change the scale mid-walk.
    fn physical_at(&self, pos: (f64, f64)) -> (f64, f64) {
        let (vx, vy) = (self.to.0 - self.from.0, self.to.1 - self.from.1);
        let len2 = vx * vx + vy * vy;
        let t = if len2 > 0.25 {
            (((pos.0 - self.from.0) * vx + (pos.1 - self.from.1) * vy) / len2).clamp(0.0, 1.0)
        } else {
            1.0
        };
        (
            self.start.0 + (self.end.0 - self.start.0) * t,
            self.start.1 + (self.end.1 - self.start.1) * t,
        )
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Locks a mutex, ignoring poisoning: state stays usable after a panicked command.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The driver's key form (trimmed, case-folded; Windows path separators folded to `\`), so a
/// "never captured" entry matches the allowlist entry it mirrors the way the driver matches them.
/// The resident Probe the ask takes its look from, when the launcher configured one: its
/// loopback address plus the per-launch bearer it was started with (delivered out of band, never
/// argv). Opt-in by construction: without both, the look stays in this process as it always did.
fn probe_sensing_endpoint() -> Option<(SocketAddr, String)> {
    let address: SocketAddr = std::env::var("TWEAKIE_PROBE_SENSE_ADDR")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let token = std::env::var("TWEAKIE_PROBE_MEDIA_TOKEN").ok()?;
    (!token.is_empty()).then_some((address, token))
}

impl App {
    /// The tail recorded after the previous turn, if it has settled; taking it stops the watcher.
    pub fn take_post_tail(&self) -> Option<AttentionTail> {
        let post = lock(&self.post_tail).take()?;
        post.take()
    }

    /// Starts watching for the first departure after this turn. Recording off means no watcher.
    pub fn start_post_tail(&self) {
        if !self.recorder.is_recording() {
            return;
        }
        let mut slot = lock(&self.post_tail);
        if let Some(old) = slot.take() {
            old.cancel();
        }
        match self.tails.start_post() {
            Some(post) => *slot = Some(post),
            None => eprintln!("tweakie: could not start the post-tail watcher"),
        }
    }

    /// Stops a return tail that is still being recorded for the current submit.
    pub fn cancel_return_tail(&self) {
        if let Some((_, cancel)) = lock(&self.return_tail_cancel).take() {
            cancel.cancel();
        }
    }

    /// Stops the hunt in flight, if any. The hunt is read-only, so abandoning it loses nothing but
    /// the work.
    pub fn cancel_hunt(&self) {
        if let Some((_, cancel)) = lock(&self.hunt_cancel).take() {
            cancel.cancel();
        }
    }

    /// Ends the return-tail wait for `run`, optionally arming the post watcher for the next turn
    /// when the user stayed. Returns false when the run no longer owns the token: a cancel,
    /// close, reset or a newer submit took it first, or recording was turned off. The token slot
    /// is held while the post watcher is armed, so [`Self::cancel_tails`] cannot miss a watcher
    /// armed just after it ran.
    pub fn settle_return_tail(&self, run: u64, arm_post: bool) -> bool {
        let mut slot = lock(&self.return_tail_cancel);
        match slot.as_ref() {
            Some((owner, cancel)) if *owner == run && !cancel.is_cancelled() => {}
            _ => return false,
        }
        *slot = None;
        if arm_post {
            self.start_post_tail();
        }
        true
    }

    /// Drops every tail that is in flight or waiting for the next turn, and stops the hunt that
    /// no longer has a turn to fill.
    pub fn cancel_tails(&self) {
        self.cancel_return_tail();
        self.cancel_hunt();
        self.cancel_reader_job();
        drop(lock(&self.post_tail).take());
    }

    /// Stops the current run's tools from dispatching. Every path that ends the ask calls this;
    /// `cancel_tails` deliberately does not, because turning recording off stops the tails without
    /// ending a run in flight.
    pub fn cancel_tools(&self) {
        if let Some((_, cancel)) = lock(&self.tool_cancel).take() {
            cancel.cancel();
        }
    }

    /// The cancellation token a run's tool calls observe. A run with no token was cancelled or
    /// replaced, so it gets an already-cancelled one and its tools refuse to dispatch.
    pub fn tool_cancel_for(&self, run: u64) -> Cancel {
        match lock(&self.tool_cancel).as_ref() {
            Some((owner, cancel)) if *owner == run => cancel.clone(),
            _ => {
                let cancel = Cancel::default();
                cancel.cancel();
                cancel
            }
        }
    }

    /// Stops the look's reader read. A finished result goes with the slot: the conversation it
    /// described is ending, so the payload it would update is ending too.
    pub fn cancel_reader_job(&self) {
        if let Some(job) = lock(&self.reader_job).take() {
            job.cancel();
        }
    }

    pub fn save_settings(&self) -> Result<(), String> {
        lock(&self.settings).save(&self.settings_path).map_err(|e| {
            fill(
                &tr("error.save-settings", "Could not save settings: {error}"),
                &[("error", &e.to_string())],
            )
        })
    }

    /// A secret from the OS store, if the driver has it.
    pub fn stored_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.driver.secret_get(account).map_err(|e| e.to_string())
    }

    /// Rebuilds the provider after the agent, model endpoint or API key changed.
    pub fn reload_provider(&self) {
        self.build_provider(self.read_proxy(), false);
    }

    /// Rebuilds the provider when the OS proxy changed since it was built, so a proxy turned on
    /// or changed after launch (a VPN or proxy app started later) reaches the CLI at the next
    /// ask without a Settings change.
    pub fn refresh_proxy(&self) {
        let proxy = self.read_proxy();
        if *lock(&self.proxy) != proxy {
            self.build_provider(proxy, true);
        }
    }

    /// The OS proxy, or none when the driver cannot read it. GUI apps do not inherit shell proxy
    /// variables, and where api.anthropic.com is blocked a direct connection fails with 403
    /// "Request not allowed", so say why when it is missing.
    fn read_proxy(&self) -> ProxySettings {
        system_proxy(self.driver.as_ref()).unwrap_or_else(|e| {
            if !matches!(e, DriverError::Unsupported { .. }) {
                eprintln!("tweakie: no system proxy for the agent: {e}");
            }
            ProxySettings::default()
        })
    }

    /// Builds the provider with `proxy`. On a proxy-only rebuild (`keep_on_key_error`) a failed
    /// key read keeps the working provider, and the proxy it was built with, rather than
    /// replacing it with one that has no key; the next ask tries again.
    fn build_provider(&self, proxy: ProxySettings, keep_on_key_error: bool) {
        let (choice, config) = {
            let settings = lock(&self.settings);
            (
                settings.agent.unwrap_or_else(AgentChoice::detect),
                settings.model.clone(),
            )
        };
        // Only touch secret storage when the key is needed: reading it can raise an OS prompt.
        let key = match choice
            .secret_account()
            .map(|account| self.stored_secret(account))
        {
            None => None,
            Some(Ok(key)) => key,
            Some(Err(e)) if keep_on_key_error => {
                return eprintln!("tweakie: kept the provider, could not read its key: {e}");
            }
            Some(Err(_)) => None,
        };
        let (provider, judge) = match choice.make_provider(key, &config, proxy.clone()) {
            Ok(provider) => {
                // The judge asks the provider it was just given, so the ask and the look share
                // one endpoint, key, model and proxy. A provider with no one-shot endpoint
                // keeps its reason for Settings.
                let judge = proactive::JudgeStatus::from_provider(Some(&*provider));
                (Some(provider), judge)
            }
            // The provider itself could not be built (no key, no model, no CLI). Keep the
            // concrete reason rather than saying "choose an agent" about a chosen one.
            Err(issue) => (None, proactive::JudgeStatus::Unavailable(issue.message)),
        };
        *lock(&self.judge) = judge;
        *lock(&self.provider) = provider;
        *lock(&self.proxy) = proxy;
        // The provider decides whether step-by-step is available, so the session's default is
        // re-clamped after every rebuild: a policy reset starts its conversation through
        // `Session::new_conversation`, which reads this default (#442 review F1).
        self.apply_effective_default_mode();
    }

    /// The panel's notes and snapshot, taken together under one session lock: the run the notes
    /// are matched to is the run the snapshot shows, so a new conversation, a resume or a newer
    /// submit cannot slip between the match and the snapshot. The hunt's notes are shown only
    /// while its run is the panel's: a task preempted across one of those moves can still write
    /// them, and they belong to an ask that is no longer there.
    pub fn panel_snapshot(&self) -> PanelState {
        // Read the provider once, before taking the session lock, so both capability answers
        // describe the same provider and the two locks are never held together. A missing
        // provider can receive neither a screenshot nor Tweakie's tool loop; the tool loop is a
        // capability of the backend, not a permission.
        let (vision, (agent_loop_available, agent_loop_reason)) = {
            let provider = lock(&self.provider);
            let provider = provider.as_deref();
            (
                provider.is_some_and(|provider| provider.supports_images()),
                Self::agent_loop_status_of(provider),
            )
        };
        // Read the reader job before the session lock: the completion task takes the job slot
        // and then the session, so this order never deadlocks. `is_finished` is a non-destructive
        // check: the read itself stays with `join`, which submit's reader rung calls later.
        let reading = lock(&self.reader_job)
            .as_ref()
            .is_some_and(|job| !job.is_finished());
        // Read the gate before the session lock: the action card's controls and the e-stop
        // button describe the same state, and a tool dispatch takes the guard without the
        // session, so this order never deadlocks.
        let actions_stopped = self.guard.stopped();
        // The notes follow the live policy: a file fixed (or broken) while Tweakie runs is
        // reflected on the next snapshot, and the tray's title names what a click does next.
        *lock(&self.guard_note) = self.guard.policy_note();
        commands::refresh_action_item(self, actions_stopped);
        let session = lock(&self.session);
        let mut snapshot = session.snapshot(self.panel_notes_for(session.run_id()));
        snapshot.vision = vision;
        snapshot.reading = reading;
        snapshot.agent_loop_available = agent_loop_available;
        snapshot.agent_loop_reason = agent_loop_reason;
        snapshot.actions_stopped = actions_stopped;
        snapshot.action = self.action_view();
        snapshot
    }

    /// The panel's action card: a pending confirmation first, else the last outcome. The ticket
    /// is present only while the action waits.
    fn action_view(&self) -> Option<ActionView> {
        let action = lock(&self.action);
        if let Some(pending) = &action.pending {
            return Some(commands::pending_view(pending));
        }
        action.last.clone()
    }

    /// Writes the Settings default into the session, degraded to a direct answer when the
    /// connected agent cannot run Tweakie's tool loop. Every new conversation — including one a
    /// policy reset starts — therefore begins usable; a conversation's own stored mode is never
    /// rewritten (an agent that changes later still degrades at submit).
    pub fn apply_effective_default_mode(&self) {
        let (agent_loop_available, _) = self.agent_loop_status();
        let stored = lock(&self.settings).default_mode;
        let effective = if agent_loop_available {
            stored
        } else {
            ModelMode::SingleTurn
        };
        lock(&self.session).set_default_mode(effective);
    }

    /// Whether the connected provider can run Tweakie's tool loop, with the display reason when
    /// it cannot. A backend capability, not a permission: a provider that can run the loop still
    /// only gets the tools the tool list and policy allow.
    pub fn agent_loop_status(&self) -> (bool, Option<String>) {
        let provider = lock(&self.provider);
        Self::agent_loop_status_of(provider.as_deref())
    }

    /// [`Self::agent_loop_status`] for a provider the caller already holds, so a snapshot can
    /// read the vision and tool-loop capabilities under one lock.
    fn agent_loop_status_of(provider: Option<&dyn AgentProvider>) -> (bool, Option<String>) {
        match provider.map(|provider| provider.tool_support()) {
            Some(ToolSupport::TweakieTools) => (true, None),
            Some(ToolSupport::BackendOnly) => (
                false,
                Some(tr(
                    "panel.mode.reason-backend-only",
                    "This agent runs its own tools; it cannot run Tweakie's step-by-step tools.",
                )),
            ),
            Some(ToolSupport::Unsupported) => (
                false,
                Some(tr(
                    "panel.mode.reason-unsupported",
                    "This agent has no tool protocol; step-by-step is unavailable.",
                )),
            ),
            None => (
                false,
                Some(tr(
                    "panel.mode.reason-no-agent",
                    "Connect an agent to use step-by-step.",
                )),
            ),
        }
    }

    /// Notes shown at the top of the panel for run `run`. Reads the hunt slots without locking
    /// the session, so [`Self::panel_snapshot`] can call it while holding that lock.
    fn panel_notes_for(&self, run: u64) -> Vec<String> {
        let mut notes: Vec<String> = lock(&self.hotkey_note)
            .iter()
            .map(|note| {
                fill(
                    &tr(
                        "panel.hotkey-note",
                        "{note}. Open the panel from the tray menu instead.",
                    ),
                    &[("note", note)],
                )
            })
            .collect();
        if let Some(note) = lock(&self.guard_note).as_ref() {
            notes.push(fill(
                &tr("panel.guard-note", "Actions are unavailable: {note}"),
                &[("note", note)],
            ));
        }
        if let Some(note) = lock(&self.estop_note).as_ref() {
            notes.push(fill(
                &tr(
                    "panel.estop-note",
                    "The stop shortcut is unavailable: {note}. Use the tray menu or the panel button.",
                ),
                &[("note", note)],
            ));
        }
        if let Some(note) = lock(&self.action_note).as_ref() {
            notes.push(note.clone());
        }
        for slot in [&self.hunt_notes, &self.hunt_trace] {
            if let Some((_, lines)) = lock(slot).as_ref().filter(|(owner, _)| *owner == run) {
                notes.extend(lines.iter().cloned());
            }
        }
        notes
    }

    /// Turns the recent-activity buffer on or off, saves the choice and updates the tray: a
    /// checked menu item and, on macOS, a dot next to the icon while it records.
    pub fn set_recording(&self, app: &AppHandle, on: bool) -> Result<(), String> {
        if on && !self.can_record() {
            return Err(tr(
                "error.recent-activity-unavailable",
                "Recent activity is not available on this platform yet.",
            ));
        }
        let before = {
            let mut settings = lock(&self.settings);
            let before = (settings.record_activity, settings.record_notice_shown);
            settings.record_activity = on;
            settings.record_notice_shown |= on;
            before
        };
        if let Err(e) = self.save_settings() {
            // Not saved: keep what was on before, and put the tray item back if the click
            // already toggled it.
            {
                let mut settings = lock(&self.settings);
                (settings.record_activity, settings.record_notice_shown) = before;
            }
            self.apply_recording(app);
            return Err(e);
        }
        // #420: proactive looks read the recent-activity memory, so with recording going off
        // the switch cannot stay on. Turn it off here, before the recorder stops, rather than
        // leaving a switch that claims to run with nothing to read.
        if !on {
            crate::commands::turn_off_proactive(app, self);
        }
        self.apply_recording(app);
        Ok(())
    }

    /// Brings the recorder and the tray in line with the setting. The work runs off the calling
    /// (often main) thread, since stopping waits for a capture in flight. Each run holds
    /// `recorder_control` and reads the setting under it, and every toggle starts a run after
    /// changing the setting, so the last run sees the last value and quick toggles converge.
    fn apply_recording(&self, app: &AppHandle) {
        self.sync_tray(app, self.recording_wanted());
        let handle = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let state = handle.state::<App>();
            let _turn = lock(&state.recorder_control);
            let on = state.recording_wanted();
            if on {
                state.recorder.start();
            } else {
                state.cancel_tails();
                state.recorder.stop();
            }
            state.sync_tray(&handle, on);
        });
    }

    /// Applies the saved allowlist to the shared driver and Recorder. A real policy change also
    /// drops the open Session: its packet and replayed turns were captured under the old rules.
    pub fn apply_allowed_apps(&self) {
        let _change = lock(&self.policy_change);
        self.apply_allowed_apps_locked();
    }

    /// [`Self::apply_allowed_apps`] with `policy_change` already held by the caller.
    pub fn apply_allowed_apps_locked(&self) {
        // The Settings allowlist is the only app-level policy (#417).
        let allowed: Vec<String> = lock(&self.settings)
            .allowed_apps
            .iter()
            .map(|app| app.id.clone())
            .collect();
        let before = self.driver.capture_policy_revision();
        self.recorder.set_allowed_apps(allowed);
        if self.driver.capture_policy_revision() != before {
            self.cancel_tails();
            self.cancel_tools();
            self.evidence_cache.clear();
            lock(&self.session).clear_for_policy_change();
            // A card and a conversation grant offered under the revoked policy must not survive
            // the conversation reset.
            self.guard.reset_session();
            commands::clear_action(self);
            // The tray, an open card and an on-screen remark may hold text captured under the
            // revoked policy; none may outlive it, and a later focus change must not migrate the
            // remark.
            revoke_draft(self);
            lock(&self.companion).drop_proactive_bubble();
        }
    }

    /// Whether `id` may be captured: it is on the Settings allowlist. The cat's attention feed
    /// asks the same question as the Recorder, and the allowlist is its only answer.
    pub fn capture_allows(&self, id: &str) -> bool {
        let key = common::app_key(id);
        lock(&self.settings)
            .allowed_apps
            .iter()
            .any(|app| common::app_key(&app.id) == key)
    }

    /// Whether this platform's driver can tell when to pause. Without that the Recorder fails
    /// closed and records nothing, so recent activity is not offered at all.
    pub fn can_record(&self) -> bool {
        !matches!(
            self.driver.capture_pause(),
            Err(DriverError::Unsupported { .. })
        )
    }

    /// The setting, unless this platform cannot record (a setting saved on another build).
    pub(crate) fn recording_wanted(&self) -> bool {
        lock(&self.settings).record_activity && self.can_record()
    }

    /// The tray's checked item and, on macOS, the dot next to the icon while it records. An open
    /// Settings page is told too, so its switch follows a toggle made from the tray. The
    /// proactive item follows the same recording precondition (#420).
    pub(crate) fn sync_tray(&self, app: &AppHandle, on: bool) {
        let _ = app.emit("recording-changed", on);
        if let Some(item) = self.record_item.get() {
            let _ = item.set_checked(on);
        }
        if let Some(item) = self.proactive_item.get() {
            let _ = item.set_checked(lock(&self.gate).rules().enabled);
            let _ = item.set_enabled(on);
            let _ = item.set_text(if on {
                tr("tray.proactive", "Proactive looks")
            } else {
                tr(
                    "tray.proactive-needs-record",
                    "Proactive looks (needs Recent Activity)",
                )
            });
        }
        // A draft belongs to the proactive switch: turning it off drops whatever is waiting and
        // any card the panel already opened from it.
        if !lock(&self.gate).delivery_allowed() {
            revoke_draft(self);
        } else {
            sync_draft_item(self);
        }
        if let Some(tray) = app.tray_by_id(TRAY) {
            let tooltip = if on && cfg!(target_os = "macos") {
                tr(
                    "tray.tooltip-recording-mac",
                    "Tweakie: recording recent activity (memory only). Click Allow when macOS asks about screen access.",
                )
            } else if on {
                tr(
                    "tray.tooltip-recording",
                    "Tweakie: recording recent activity (memory only)",
                )
            } else {
                "Tweakie".to_owned()
            };
            let _ = tray.set_tooltip(Some(&tooltip));
            #[cfg(target_os = "macos")]
            let _ = tray.set_title(on.then_some("●"));
        }
    }

    /// Registers the fixed action e-stop shortcut (Ctrl+Alt+Esc; ⌃⌥Esc on macOS). A failure is
    /// a note: the tray item and the panel button reach the same switch. The shortcut always
    /// stops; resuming is explicit from the tray or the panel.
    pub fn register_estop_hotkey(&self, app: &AppHandle) -> Option<String> {
        if let Some(id) = lock(&self.estop_id).take() {
            let _ = self.driver.unregister_hotkey(id);
        }
        let shortcut = HotKey {
            key: Key::Escape,
            modifiers: Modifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
        };
        let handle = app.clone();
        let callback = Arc::new(move || {
            let handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(note) = commands::set_actions_stopped(&handle, true) {
                    eprintln!("tweakie: {note}");
                }
            });
        });
        match self.driver.register_hotkey(shortcut, callback) {
            Ok(id) => {
                *lock(&self.estop_id) = Some(id);
                None
            }
            Err(error) => Some(fill(
                &tr(
                    "hotkey.estop-failed",
                    "Action e-stop shortcut {shortcut}: {error}",
                ),
                &[
                    ("shortcut", &shortcut.to_string()),
                    ("error", &error.to_string()),
                ],
            )),
        }
    }

    /// (Re-)registers the chosen shortcut. Returns why it could not be registered.
    pub fn register_hotkey(&self, app: &AppHandle) -> Option<String> {
        if let Some(id) = lock(&self.hotkey_id).take() {
            let _ = self.driver.unregister_hotkey(id);
        }
        let preset = lock(&self.settings).hotkey;
        let handle = app.clone();
        let result = self
            .driver
            .register_hotkey(preset.hotkey(), Arc::new(move || ask(handle.clone())));
        let note = match result {
            Ok(id) => {
                *lock(&self.hotkey_id) = Some(id);
                None
            }
            Err(e) => Some(fill(
                &tr("hotkey.register-failed", "Shortcut {shortcut}: {error}"),
                &[("shortcut", &preset.title()), ("error", &e.to_string())],
            )),
        };
        *lock(&self.hotkey_note) = note.clone();
        if let Some(item) = self.ask_item.get() {
            let title = match note {
                None => fill(
                    &tr("tray.ask-title", "Ask Tweakie  {shortcut}"),
                    &[("shortcut", &preset.title())],
                ),
                Some(_) => fill(
                    &tr(
                        "tray.ask-title-unavailable",
                        "Ask Tweakie  ({shortcut} unavailable)",
                    ),
                    &[("shortcut", &preset.title())],
                ),
            };
            let _ = item.set_text(title);
        }
        note
    }
}

/// #420: proactive looks read the recent-activity memory, so a table that says `enabled = true`
/// while recording is off describes a look that could never run. Normalize it to off and report
/// whether it changed, so startup and a hand-edit reload write the switch back; without that, a
/// later recording toggle could resurrect a look the user never explicitly re-enabled.
pub(crate) fn normalize_proactive_rules(
    set: &mut rules::RuleSet,
    recording: bool,
    auto_off: bool,
) -> bool {
    // `auto_off` remembers a switch the app turned off while recording was off but could not
    // write back. It wins even when recording is on now, so re-enabling recording cannot
    // resurrect a look the user did not turn back on (#420 F5).
    if set.proactive.enabled && (!recording || auto_off) {
        set.proactive.enabled = false;
        true
    } else {
        false
    }
}

/// Hotkey and tray entry point. The hotkey toggles: pressing it again dismisses the panel. A
/// panel that is still answering, or that the user clicked away from, is brought back instead.
pub fn ask(app: AppHandle) {
    ask_with_prefill(app, None);
}

/// How an ask was opened.
enum AskOpen {
    /// The hotkey, the tray or the avatar. A prefill is the user's own question.
    Fresh(Option<String>),
    /// A proactive bubble's Expand: the remark is the assistant's opening turn, not a question
    /// the user typed.
    Bubble(String),
}

/// Opens the Ask panel with an optional pre-filled question, capturing the user's context and
/// attention freeze *before* raising the UI.
pub fn ask_with_prefill(app: AppHandle, prefill: Option<String>) {
    open_ask(app, AskOpen::Fresh(prefill));
}

/// Opens the chatbox as a continuation of a proactive bubble: the remark becomes the assistant's
/// opening turn, and the pre-UI capture is its ambient observation. The user's next question
/// continues the same conversation instead of starting a fresh one.
pub fn ask_from_bubble(app: AppHandle, remark: String) {
    open_ask(app, AskOpen::Bubble(remark));
}

fn open_ask(app: AppHandle, open: AskOpen) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<App>();
        let prefill = match &open {
            AskOpen::Fresh(prefill) => prefill.clone(),
            AskOpen::Bubble(_) => None,
        };
        if matches!(open, AskOpen::Fresh(None))
            && let Some(panel) = app.get_webview_window(PANEL)
            && panel.is_visible().unwrap_or(false)
        {
            let busy = lock(&state.session).is_busy();
            if panel.is_focused().unwrap_or(false) && !busy {
                hide_panel(&app);
            } else {
                let _ = panel.show();
                let _ = panel.set_focus();
            }
            return;
        }
        // Invariant 5 & 6: hide transient companion bubble/highlight before taking the context
        // snapshot, and capture before raising `panel`.
        hide_transient_companion_overlays(&app);
        // A new ask starts a new conversation: no tail from the previous one carries over.
        let policy_revision = state.driver.capture_policy_revision();
        state.cancel_tails();
        // The conversation is being replaced: stop its tools before the capture below, so a pump
        // that is still running cannot dispatch an act for the old ask meanwhile.
        state.cancel_tools();
        lock(&state.hunt_notes).take();
        lock(&state.hunt_trace).take();
        // Capture before any Tweakie UI appears, so we see what the user saw. The Probe's entry
        // takes the recent-activity snapshot (a copy of memory) before it reads the driver. The
        // clip is not cloned: on a capture panic, re-take it for the fallback instead, so the
        // normal path copies no frame.
        let recorder = Arc::clone(&state.recorder);
        let driver = state.driver.clone();
        // The policy the resident Probe must apply before it reads anything: the same effective
        // allowlist Settings computed, under the revision the driver has now. A refused freeze
        // (paused, stale revision) is returned, not bypassed locally; a Probe that is missing or
        // hangs degrades to the local sensors inside the port.
        //
        // The Probe's daemon runs its own Recorder, so using it while Recent Activity is off
        // would put events this user disabled back into the look; the local sensors snapshot
        // nothing then, so they honor the setting (#339 review F9).
        let probe = if state.recording_wanted() {
            probe_sensing_endpoint()
        } else {
            None
        }
        .map(|(address, token)| {
            let allowed: Vec<String> = lock(&state.settings)
                .allowed_apps
                .iter()
                .map(|app| app.id.clone())
                .collect();
            (
                address,
                token,
                contracts::CapturePolicySnapshot {
                    allow: allowed,
                    revision: policy_revision,
                    respect_pause: true,
                },
            )
        });
        let window = attention_window(&lock(&state.rules));
        let activity_limits = {
            let proactive = &lock(&state.rules).proactive;
            probe::api::ActivityLimits {
                tokens: proactive.recent_activity_tokens,
                spans: proactive.text_span_send,
                span_tokens: proactive.text_span_tokens,
            }
        };
        let (mut context, clip, reader_context, reader_context_issues, refused) =
            match tauri::async_runtime::spawn_blocking(move || {
                let mut snapshot = || recorder.is_recording().then(|| recorder.snapshot(window));
                let scene = match probe {
                    Some((address, token, policy)) => {
                        probe::api::ProbeSense::new(address, token, policy, &*driver)
                            .with_activity_limits(activity_limits)
                            .capture_scene(&mut snapshot, &mut |_| {})
                    }
                    None => probe::api::LocalSense::new(&*driver)
                        .with_activity_limits(activity_limits)
                        .capture_scene(&mut snapshot, &mut |_| {}),
                };
                // A refused look stops every sensor, the body reads included: reading the
                // focused app now would be the sensing the pause exists to stop (#297 §6).
                // The packet carries the refusal note for the panel.
                let refused = scene.refused;
                // The capture already read the focused app, its URL and its selection; the
                // readers get those from the packet plus the process/window binding it sampled
                // (#418). No second context sample runs before the panel appears.
                let live = scene.live.clone();
                let (context, clip) = scene.into_parts();
                let (reader_context, reader_context_issues) = if refused {
                    (protocols::api::ReaderContext::default(), Vec::new())
                } else if let Some(issue) = protocols::api::capture_pause_issue(&*driver) {
                    // The pause gate the second sample applied: one cheap check, no app read.
                    (protocols::api::ReaderContext::default(), vec![issue])
                } else {
                    (
                        protocols::api::context_from_capture(&context, live),
                        Vec::new(),
                    )
                };
                (
                    context,
                    clip,
                    reader_context,
                    reader_context_issues,
                    refused,
                )
            })
            .await
            {
                Ok(five) => five,
                Err(error) => {
                    eprintln!("tweakie: capture panicked: {error}");
                    // Re-take the snapshot off the async thread, and let a second panic land in
                    // this JoinError too: the fallback then leaves an empty packet instead of
                    // taking the app down.
                    let recorder = Arc::clone(&state.recorder);
                    match tauri::async_runtime::spawn_blocking(move || {
                        recorder.is_recording().then(|| recorder.snapshot(window))
                    })
                    .await
                    {
                        Ok(clip) => {
                            let mut context = contracts::ContextPacket::default();
                            if let Some(clip) = &clip {
                                probe::api::attach_attention(&mut context, clip, activity_limits);
                            }
                            (
                                context,
                                clip,
                                protocols::api::ReaderContext::default(),
                                Vec::new(),
                                false,
                            )
                        }
                        Err(error) => {
                            eprintln!("tweakie: the fallback snapshot panicked too: {error}");
                            (
                                contracts::ContextPacket::default(),
                                None,
                                protocols::api::ReaderContext::default(),
                                Vec::new(),
                                false,
                            )
                        }
                    }
                }
            };
        commands::abort_task(&state);
        // An ask carries at most one image: the screen the user is on now. The recorder's earlier
        // screens and the previous turn's tail frames stay out of the request (their text and
        // events remain), so `image-consent` governs every image the model can receive.
        context.earlier_frames.clear();
        if let Some(tail) = context.post_tail.as_mut() {
            tail.frames.clear();
        }
        if let Some(tail) = context.return_tail.as_mut() {
            tail.frames.clear();
        }
        // A new ask starts a new conversation: the previous one's handles expire with its cache
        // (#4, slice E), so a stale handle can never reach this ask's evidence.
        state.evidence_cache.clear();
        // Do not repopulate a Session cleared by Settings with a clip from the old policy.
        // Rule saves take `rules_save` and then `policy_change` (when applying the allowlist);
        // take them in that order and hold `rules_save` through the reader job install so an
        // ask-policy save cannot slip between the body-budget read and the slot assignment.
        let save = lock(&state.rules_save);
        let change = lock(&state.policy_change);
        if state.driver.capture_policy_revision() != policy_revision {
            lock(&state.session).clear_for_policy_change();
            // A card and a conversation grant offered under the revoked policy must not survive
            // it.
            state.guard.reset_session();
            commands::clear_action(&state);
            drop(change);
            drop(save);
            show_panel_with_prefill(&app, prefill);
            return;
        }
        // The payload is assembled from the same capture (spec §2). The request still reads the
        // packet in S3-5a; the panel's status line reads the payload, and the readers fill its
        // one text part as the read finishes.
        let clip = clip.unwrap_or_default();
        let payload = {
            let media = ambient_rt::api::media_port(Arc::clone(&state.media));
            // The loaded rule table supplies the text floor and the image consent. The app gate
            // is the same allowlist the Recorder enforces (#417): an app it cannot vouch for
            // has its screenshot refused before the store.
            let rules = lock(&state.rules).clone();
            let app_allowed = context
                .app_id
                .as_deref()
                .is_some_and(|id| state.capture_allows(id));
            let capture = probe::api::CapturePolicy {
                paused: false,
                app_excluded: !app_allowed,
                frontmost_app: context.app_id.as_deref(),
            };
            // `never` does not store the capture's bytes at all. The in-memory snapshot is still
            // taken for the shared capture path; gating that itself is a separate Probe change.
            let (image, image_issues) =
                if rules.proactive.image_consent == contracts::ImageConsent::Never {
                    (None, Vec::new())
                } else {
                    probe::api::image_part(
                        &context,
                        &*media,
                        &capture,
                        probe::api::dialogue_image_reason(
                            None,
                            rules.proactive.text_floor_tokens,
                            false,
                        ),
                        rules.proactive.image_consent,
                        probe::api::SCREENSHOT_TTL,
                    )
                };
            let mut payload = probe::api::assemble_payload(&context, &clip, None, image);
            // A store that refuses the put would otherwise be silent: the request still attaches
            // the packet's screenshot in S3-5a, so the panel must be able to say why the payload
            // has no image of its own.
            for issue in &image_issues {
                if !payload.sensors.capture_issues.contains(&issue.message) {
                    payload.sensors.capture_issues.push(issue.message.clone());
                }
            }
            payload
        };
        // A bubble's continuation keeps the observation it was opened from as that turn's
        // history-safe description (no screenshot bytes), never as a user question. The next
        // question still sends the full capture with the conversation.
        let observation = match &open {
            AskOpen::Bubble(_) => context.describe_for_history(),
            AskOpen::Fresh(_) => String::new(),
        };
        // The clip goes with the session: the hunt's Attention step reads it on submit, after the
        // panel is up (#4).
        lock(&state.session).reset_with_payload(context, clip, payload);
        // This is a new conversation: the previous one's session authorizations and budget share
        // go with it, and so do its action card and the confirmation it still offered. `submit`
        // cannot clear an offer the panel was opened over.
        state.guard.reset_session();
        commands::clear_action(&state);
        if let AskOpen::Bubble(remark) = &open {
            lock(&state.session).resume_from_bubble(remark, &observation);
        }
        // The desktop tools may read only the app and window this ask captured, and only while
        // the binding still validates. A refused capture has no live handle, so it sets none.
        let desktop = reader_context.live.as_ref().map(|live| DesktopBinding {
            app_id: live.app_id.clone(),
            pid: live.pid,
            window: live.window,
            started_at: live.process_started_at,
        });
        lock(&state.session).set_desktop_binding(desktop);
        // Either path starts a new conversation, which takes the session's effective default
        // mode; the proactive look that raised a bubble stayed single-turn.
        // The readers are started now, before the panel appears: at submit the panel is
        // frontmost and a second look would be refused (spec §3.0).
        if !refused && !state.readers.is_empty() {
            let dialogue_body = lock(&state.rules).proactive.dialogue_body_tokens;
            let job = ReaderJob::start(
                Arc::clone(&state.readers),
                reader_context,
                reader_context_issues,
                dialogue_body,
            );
            *lock(&state.reader_job) = Some(Arc::clone(&job));
            // A read that outlives the completion task's wait still has to end `reading…`, and
            // only an emitted state does that. The worker runs this right after it stores, but
            // the emit must come after the read reaches the payload: before that the panel
            // would show `Body 0` for a read it already has. A reader part submit's ladder
            // already wrote is kept; the notice fills an empty one only.
            let finished = Arc::downgrade(&job);
            let finished_handle = app.clone();
            job.on_finished(move || {
                let Some(current) = finished.upgrade() else {
                    return;
                };
                let state = finished_handle.state::<App>();
                let slot = lock(&state.reader_job);
                if !slot.as_ref().is_some_and(|job| Arc::ptr_eq(job, &current)) {
                    return;
                }
                let rules = lock(&state.rules).clone();
                let supports_images = lock(&state.provider)
                    .as_ref()
                    .is_some_and(|provider| provider.supports_images());
                let mut session = lock(&state.session);
                let applied = if let Some(payload) = session.payload_mut()
                    && payload.reader.is_none()
                    && let Some(read) = current.try_take()
                {
                    reader_job::apply_read(payload, &read, &rules, supports_images);
                    Some(read.issues)
                } else {
                    None
                };
                if let Some(issues) = applied {
                    session.note_reader_issues(&issues);
                }
                drop(session);
                drop(slot);
                commands::emit_panel(&finished_handle);
            });
            let handle = app.clone();
            let wait = Arc::clone(&job);
            let current = Arc::clone(&job);
            tauri::async_runtime::spawn(async move {
                let read = tauri::async_runtime::spawn_blocking(move || {
                    wait.join_with_grace(LATE_READ_GRACE)
                })
                .await
                .ok()
                .flatten();
                let Some(read) = read else {
                    // A read that lands just past the grace still changes `reading`; emit once
                    // more so the status line can leave `Body reading…` before the next look.
                    commands::emit_panel(&handle);
                    return;
                };
                let state = handle.state::<App>();
                // Only the conversation this look opened still wants its read: a new look, a
                // resume or a cancel has taken the slot by now. The slot is held across the
                // payload write, so a look started between the check and the write cannot
                // receive this one's reader part (#354 review F4).
                let slot = lock(&state.reader_job);
                if !slot.as_ref().is_some_and(|job| Arc::ptr_eq(job, &current)) {
                    return;
                }
                let rules = lock(&state.rules).clone();
                let supports_images = lock(&state.provider)
                    .as_ref()
                    .is_some_and(|provider| provider.supports_images());
                let mut session = lock(&state.session);
                // A reader part the ladder wrote is the one the hunt used for this ask; a
                // grace-caught pre-read must not replace it behind the model's back.
                let applied = if let Some(payload) = session.payload_mut()
                    && payload.reader.is_none()
                {
                    reader_job::apply_read(payload, &read, &rules, supports_images);
                    true
                } else {
                    false
                };
                if applied {
                    session.note_reader_issues(&read.issues);
                }
                drop(session);
                drop(slot);
                commands::emit_panel(&handle);
            });
        }
        drop(change);
        drop(save);
        show_panel_with_prefill(&app, prefill);
    });
}

fn panel_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(w) = app.get_webview_window(PANEL) {
        return Ok(w);
    }
    let builder = WebviewWindowBuilder::new(app, PANEL, WebviewUrl::App("panel.html".into()))
        .title(tr("window.panel", "Tweakie"))
        .initialization_script(crate::i18n::init_script())
        .inner_size(PANEL_WIDTH, PANEL_COMPACT_HEIGHT)
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .visible(false)
        // The chatbox is a rounded card with a speech tail; the margins are transparent on every
        // platform. macOS also gets the NSPanel-style vibrancy below.
        .transparent(true)
        .shadow(cfg!(not(windows)));
    #[cfg(target_os = "macos")]
    let builder =
        builder.initialization_script("document.documentElement.classList.add('vibrant')");
    let window = builder.build()?;
    #[cfg(target_os = "macos")]
    if let Err(e) = window_vibrancy::apply_vibrancy(
        &window,
        window_vibrancy::NSVisualEffectMaterial::Popover,
        Some(window_vibrancy::NSVisualEffectState::Active),
        Some(PANEL_RADIUS),
    ) {
        eprintln!("tweakie: no vibrancy: {e}");
    }
    Ok(window)
}

/// Payload for `panel-opened`: the prefilled question, an optional structured draft card, and
/// the side of the cat the panel is on.
#[derive(Clone, Serialize)]
struct PanelOpened {
    prefill: Option<String>,
    draft: Option<DraftCard>,
    side: &'static str,
}

/// What the panel draws for a draft. The body is the copy target; the other fields are shown
/// around it and never travel to the clipboard.
#[derive(Clone, Serialize)]
struct DraftCard {
    body: String,
    subject: String,
    recipient: String,
    context: String,
    source: String,
    commentary: String,
}

impl From<contracts::DraftPayload> for DraftCard {
    fn from(draft: contracts::DraftPayload) -> Self {
        Self {
            body: draft.body,
            subject: draft.subject,
            recipient: draft.recipient,
            context: draft.context,
            source: draft.source,
            commentary: draft.commentary,
        }
    }
}

fn show_panel_with_prefill(app: &AppHandle, prefill: Option<String>) {
    show_panel_opened(app, prefill, None);
}

fn show_panel_opened(app: &AppHandle, prefill: Option<String>, draft: Option<DraftCard>) {
    let panel = match panel_window(app) {
        Ok(p) => p,
        Err(e) => return eprintln!("tweakie: could not create the panel: {e}"),
    };
    let state = app.state::<App>();
    // A new conversation starts compact. Choosing the side from the previous answer's height
    // could keep the card above or below the cat when beside it would fit the card that is
    // actually shown.
    *lock(&state.chatbox_size) = (PANEL_WIDTH, PANEL_COMPACT_HEIGHT);
    let size = *lock(&state.chatbox_size);
    let monitors = get_available_monitors(app);
    // The chatbox belongs to the cat, not the pointer: choose the monitor holding the position
    // the avatar window is actually showing. The cursor's monitor is only a fallback when the
    // cat's spot is on no connected display (e.g. it was unplugged), so a hotkey pressed on one
    // screen cannot teleport a cat living on another.
    let displayed = *lock(&state.displayed_avatar);
    let avatar_monitor = monitor_holding(&monitors, *lock(&state.displayed_monitor), displayed);
    let cursor_monitor = global_cursor_and_monitor(app, state.driver.as_ref(), &monitors)
        .and_then(|(_, idx, _)| idx)
        .and_then(|i| monitors.get(i).copied());
    let anchor_monitor = avatar_monitor
        .or(cursor_monitor)
        .or_else(|| monitors.first().copied());
    let now = now_ms();
    // The chatbox lives beside the cat. A snoozed cat wakes up for it.
    let side = {
        let mut companion = lock(&state.companion);
        let display = anchor_monitor
            .map(|m| m.work_rect)
            .unwrap_or_else(|| companion.display());
        companion.wake(display, now);
        // Keep the visible spot when it is still fully on its display. Otherwise `wake` moved the
        // engine back inside `display`, so anchor to where it will be drawn.
        let avatar = if avatar_monitor.is_some_and(|m| m.contains_rect(displayed)) {
            displayed
        } else {
            companion.avatar_rect()
        };
        // Publish the drawn position before opening the chatbox: the companion loop settles the
        // cat at `displayed_avatar` as soon as it sees the transition, and must not read the old
        // spot. The open card follows this position while the unattended cat moves.
        *lock(&state.displayed_avatar) = avatar;
        let monitor = monitor_holding(&monitors, avatar_monitor.or(anchor_monitor), avatar)
            .or(anchor_monitor);
        *lock(&state.displayed_monitor) = monitor;
        let (_, side) = place_chatbox_near_avatar(avatar, size, display);
        companion.set_chatbox(Some(side));
        companion.react_to_open(now);
        side
    };
    *lock(&state.chatbox_side) = Some(side);
    commands::emit_panel(app);
    let _ = app.emit_to(
        PANEL,
        "panel-opened",
        PanelOpened {
            prefill,
            draft,
            side: side.as_str(),
        },
    );
    // Position before showing, so a reused panel never flashes at its previous spot.
    place_chatbox(app);
    let _ = panel.set_size(LogicalSize::new(PANEL_WIDTH, size.1));
    let _ = panel.show();
    let _ = panel.set_focus();
}

/// Places the open chatbox beside the cat's currently drawn position. Called on open, when
/// `resize_panel` changes the height, and on every avatar motion frame. The side chosen at open
/// is kept while it fits and flips to a side with room near a display edge.
pub(crate) fn place_chatbox(app: &AppHandle) {
    let monitors = get_available_monitors(app);
    place_chatbox_with(app, &monitors);
}

fn place_chatbox_with(app: &AppHandle, monitors: &[MonitorInfo]) {
    let state = app.state::<App>();
    let Some(side) = *lock(&state.chatbox_side) else {
        return;
    };
    let Some(panel) = app.get_webview_window(PANEL) else {
        return;
    };
    let size = *lock(&state.chatbox_size);
    let avatar = *lock(&state.displayed_avatar);
    // A cached monitor from a display that was unplugged or rescaled is ignored; fall back to the
    // first connected display like the rest of the companion placement.
    let Some(monitor) = monitor_holding(monitors, *lock(&state.displayed_monitor), avatar)
        .or_else(|| monitors.first().copied())
    else {
        return;
    };
    let side = follow_chatbox_side(avatar, size, monitor.work_rect, side);
    // Hold the side lock while checking the coordinator and writing the new side. `hide_panel`
    // uses the same side-then-companion order, so a close either wins before this block or
    // clears the side after it; a split check-and-set cannot restore a closed panel's side.
    let side_changed = {
        let mut stored = lock(&state.chatbox_side);
        let mut companion = lock(&state.companion);
        if !companion.is_chatbox_open() {
            *stored = None;
            return;
        }
        if *stored == Some(side) {
            false
        } else {
            *stored = Some(side);
            // The attended cat faces the card's current side; keep the coordinator's copy in
            // step without re-attending a panel the user has already left.
            companion.set_chatbox_side(side);
            true
        }
    };
    if side_changed {
        let _ = app.emit_to(PANEL, "panel-side", side.as_str());
    }
    let rect = place_chatbox_on_side(avatar, size, monitor.work_rect, side);
    set_companion_window_pos(&panel, rect.x, rect.y, Some(&monitor), false);
}

/// Distance the pointer moved between two loop samples. A missing sample has no known distance.
fn pointer_distance(previous: Option<(f64, f64)>, current: Option<(f64, f64)>) -> f64 {
    match (previous, current) {
        (Some((px, py)), Some((cx, cy))) => (px - cx).hypot(py - cy),
        _ => 0.0,
    }
}

/// Accumulates pointer travel since it was last outside the card. A slow entry can move less
/// than a pixel per sample, so the loop must not discard each sub-threshold step; a card that
/// follows the cat under a parked pointer adds zero and never latches.
fn hover_entry_moved(travel: &mut f64, inside: bool, step: f64) -> bool {
    if !inside {
        *travel = 0.0;
        return false;
    }
    *travel += step;
    *travel >= 1.0
}

/// A failed cursor read is unknown, not "outside": keep the hover latch briefly so a resting
/// pointer does not make the cat bolt, but do not let a broken cursor hold it forever.
fn hover_survives_cursor_gap(latched: bool, last_seen_ms: u64, now_ms: u64) -> bool {
    latched && now_ms.saturating_sub(last_seen_ms) < CHATBOX_HOVER_HOLD_MS
}

/// Whether the one-at-a-time flag still reflects a live look. A worker older than the host's
/// in-flight window is presumed hung; the loop clears the flag so a later poll can time the
/// host's mark out instead of the feature staying silent for the rest of the session.
fn look_within_in_flight(started: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    started.is_some_and(|at| now.saturating_duration_since(at) < MAX_IN_FLIGHT)
}

/// The attention epoch's focus start as a monotonic instant, given the wall clock `now_ms`. A
/// backward clock (`now_ms < since_ms`) is no signal rather than "just focused": rebuilding it
/// as `now_at` would arm the settle gate on every check until the clock caught up.
fn focus_since_at(now_ms: u64, since_ms: Option<u64>, now_at: SystemTime) -> Option<SystemTime> {
    let elapsed = now_ms.checked_sub(since_ms?)?;
    now_at.checked_sub(Duration::from_millis(elapsed))
}

/// Pointer-over attendance latches after the pointer enters the card: motion is the entry
/// condition, but a pointer resting on the card keeps the cat settled. A card that slides under a
/// parked pointer never sees that entry motion, so it does not attend itself. A moving pointer
/// that crosses the card still counts, even if the card is moving too: the two motions are not
/// separated here, and motion is the only entry signal the loop can rely on.
fn pointer_over_attends(inside: bool, moved: bool, was_attending: bool) -> bool {
    inside && (moved || was_attending)
}

/// Whether the pointer is over the open chatbox at its current position. The card is not a focus
/// target for this signal: hovering it still counts as attention, and the caller treats it as
/// mechanical only.
/// The open chatbox's logical rect, or `None` when it is closed or cannot be placed. The same
/// placement the window uses, so hit-testing and proximity agree with what is drawn.
fn chatbox_rect(
    state: &App,
    monitors: &[MonitorInfo],
    cursor_monitor: Option<MonitorInfo>,
) -> Option<ScreenRect> {
    let side = (*lock(&state.chatbox_side))?;
    let avatar = *lock(&state.displayed_avatar);
    // Mirror `place_chatbox`: a cached monitor from a display that was unplugged or rescaled is
    // ignored and the card moves to the first connected display, so the hit test must use the
    // same fallback or hovering the visible card would stop counting as attendance.
    let monitor = monitor_holding(monitors, *lock(&state.displayed_monitor), avatar)
        .or_else(|| monitors.first().copied())?;
    // Mixed-DPI logical rects can overlap, so a bare point test could hit the card's logical rect
    // while the pointer is physically on another display. The cursor's own monitor must match.
    if let Some(cursor_monitor) = cursor_monitor
        && !same_physical_monitor(&cursor_monitor, &monitor)
    {
        return None;
    }
    let size = *lock(&state.chatbox_size);
    Some(place_chatbox_on_side(avatar, size, monitor.work_rect, side))
}

fn chatbox_contains(
    state: &App,
    monitors: &[MonitorInfo],
    cursor_monitor: Option<MonitorInfo>,
    point: (f64, f64),
) -> bool {
    let Some(rect) = chatbox_rect(state, monitors, cursor_monitor) else {
        return false;
    };
    point.0 >= rect.x
        && point.0 < rect.x + rect.width
        && point.1 >= rect.y
        && point.1 < rect.y + rect.height
}

/// Registers a zero-ivar Objective-C subclass of `base_cls` named `name` that refuses key/main
/// window status and prevents AppKit activation on mouse clicks.
#[cfg(target_os = "macos")]
fn register_non_activating_subclass(
    name: &std::ffi::CStr,
    base_cls: &objc2::runtime::AnyClass,
) -> &'static objc2::runtime::AnyClass {
    use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
    use objc2::sel;

    extern "C-unwind" fn return_no(_this: &AnyObject, _sel: Sel) -> Bool {
        Bool::NO
    }
    extern "C-unwind" fn return_yes(_this: &AnyObject, _sel: Sel) -> Bool {
        Bool::YES
    }

    if let Some(existing) = AnyClass::get(name) {
        return existing;
    }
    let mut builder =
        ClassBuilder::new(name, base_cls).expect("register non-activating NSWindow subclass");
    // SAFETY: `canBecomeKeyWindow`, `canBecomeMainWindow`, and `_preventsActivation`
    // accept `(id, SEL)` and return Objective-C `BOOL`.
    unsafe {
        builder.add_method(
            sel!(canBecomeKeyWindow),
            return_no as extern "C-unwind" fn(_, _) -> _,
        );
        builder.add_method(
            sel!(canBecomeMainWindow),
            return_no as extern "C-unwind" fn(_, _) -> _,
        );
        builder.add_method(
            sel!(_preventsActivation),
            return_yes as extern "C-unwind" fn(_, _) -> _,
        );
    }
    builder.register()
}

/// Dynamically subclasses Tauri's `NSWindow` once on macOS so `canBecomeKeyWindow` and
/// `canBecomeMainWindow` return `NO` (and `_preventsActivation` returns `YES`), guaranteeing
/// clicks on `avatar`/`bubble` never activate Tweakie ahead of pre-UI freeze capture.
#[cfg(target_os = "macos")]
fn install_non_activating_panel_class(ns_win: &objc2_app_kit::NSWindow) {
    use objc2::runtime::{AnyClass, AnyObject, Bool, NSObjectProtocol};
    use objc2::{msg_send, sel};

    static NON_ACTIVATING_CLASS: OnceLock<&'static AnyClass> = OnceLock::new();
    // SAFETY: `NSWindow` is an Objective-C object whose layout matches `AnyObject`.
    let obj: &AnyObject = unsafe { &*(std::ptr::from_ref(ns_win).cast::<AnyObject>()) };
    let base_cls = obj.class();
    let sub_cls = *NON_ACTIVATING_CLASS
        .get_or_init(|| register_non_activating_subclass(c"TweakieNonActivatingWindow", base_cls));
    if obj.class() != sub_cls && sub_cls.superclass() == Some(base_cls) {
        // SAFETY: `sub_cls` is a zero-ivar subclass of `base_cls` (identical instance size)
        // and runs on the main thread during initial window setup before `show()`.
        unsafe {
            let _ = AnyObject::set_class(obj, sub_cls);
        }
    }
    if ns_win.respondsToSelector(sel!(_setPreventsActivation:)) {
        // SAFETY: guarded by `respondsToSelector:`; takes one `BOOL` argument and returns `void`.
        let _: () = unsafe { msg_send![ns_win, _setPreventsActivation: Bool::YES] };
    }
}

/// Configures a companion overlay window on the main thread during initial build so mouse clicks
/// and `show()` never steal keyboard focus, interrupt IME composition, or activate Tweakie ahead
/// of pre-UI context capture.
fn make_non_activating(window: &WebviewWindow) {
    #[cfg(target_os = "macos")]
    if let Ok(ptr) = window.ns_window() {
        use objc2_app_kit::{
            NSFloatingWindowLevel, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
        };
        // SAFETY: `ns_window()` returns a valid `NSWindow` pointer owned by Tauri on the main thread.
        let ns_win: &NSWindow = unsafe { &*(ptr.cast::<NSWindow>()) };
        install_non_activating_panel_class(ns_win);
        let mask = ns_win.styleMask() | NSWindowStyleMask::NonactivatingPanel;
        ns_win.setStyleMask(mask);
        ns_win.setHidesOnDeactivate(false);
        ns_win.setLevel(NSFloatingWindowLevel);
        ns_win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
    }
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        };
        let hwnd = HWND(hwnd.0);
        // SAFETY: `hwnd` is a live window handle owned by Tauri; setting non-activating extended
        // styles and flushing them via `SetWindowPos(SWP_FRAMECHANGED)` is standard Win32 usage.
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let desired = (WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0) as isize;
            if (ex & desired) != desired {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | desired);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = window;
}

fn avatar_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(w) = app.get_webview_window(AVATAR) {
        return Ok(w);
    }
    let window = WebviewWindowBuilder::new(app, AVATAR, WebviewUrl::App("avatar.html".into()))
        .title(tr("window.avatar", "Tweakie Companion"))
        .initialization_script(crate::i18n::init_script())
        .inner_size(AVATAR_SIZE.0, AVATAR_SIZE.1)
        .decorations(false)
        .resizable(false)
        .focused(false)
        // A click on the cat must not activate Tweakie: the pre-UI capture has to see the app
        // the user was using. `focusable(false)` keeps `WS_EX_NOACTIVATE` in tao's own flag set;
        // patching the extended style alone loses it on the next window-flag update.
        .focusable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .visible(false)
        .transparent(true)
        .shadow(false)
        .build()?;
    make_non_activating(&window);
    Ok(window)
}

fn bubble_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(w) = app.get_webview_window(BUBBLE) {
        return Ok(w);
    }
    let builder = WebviewWindowBuilder::new(app, BUBBLE, WebviewUrl::App("bubble.html".into()))
        .title(tr("window.bubble", "Tweakie Note"))
        .initialization_script(crate::i18n::init_script())
        .inner_size(BUBBLE_SIZE.0, BUBBLE_SIZE.1)
        .decorations(false)
        .resizable(false)
        .focused(false)
        // Same reason as the avatar: a bubble click must not activate Tweakie ahead of the
        // pre-UI capture.
        .focusable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .visible(false)
        .transparent(cfg!(target_os = "macos"))
        .shadow(true);
    #[cfg(target_os = "macos")]
    let builder =
        builder.initialization_script("document.documentElement.classList.add('vibrant')");
    let window = builder.build()?;
    #[cfg(target_os = "macos")]
    if let Err(e) = window_vibrancy::apply_vibrancy(
        &window,
        window_vibrancy::NSVisualEffectMaterial::Popover,
        Some(window_vibrancy::NSVisualEffectState::Active),
        Some(10.0),
    ) {
        eprintln!("tweakie: no bubble vibrancy: {e}");
    }
    make_non_activating(&window);
    let _ = window.set_ignore_cursor_events(true);
    Ok(window)
}

fn highlight_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(w) = app.get_webview_window(HIGHLIGHT) {
        return Ok(w);
    }
    let window =
        WebviewWindowBuilder::new(app, HIGHLIGHT, WebviewUrl::App("highlight.html".into()))
            .title(tr("window.highlight", "Tweakie Highlight"))
            .initialization_script(crate::i18n::init_script())
            .inner_size(120.0, 48.0)
            .decorations(false)
            .resizable(false)
            .focused(false)
            .focusable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible_on_all_workspaces(true)
            .visible(false)
            .transparent(true)
            .shadow(false)
            .build()?;
    make_non_activating(&window);
    // 100% OS click-through at all times (Invariant 2).
    let _ = window.set_ignore_cursor_events(true);
    Ok(window)
}

fn hide_transient_companion_overlays(app: &AppHandle) {
    lock(&app.state::<App>().companion).dismiss_transient();
    if let Some(b) = app.get_webview_window(BUBBLE) {
        let _ = b.set_ignore_cursor_events(true);
        let _ = b.hide();
    }
    if let Some(h) = app.get_webview_window(HIGHLIGHT) {
        let _ = h.set_ignore_cursor_events(true);
        let _ = h.hide();
    }
}

pub fn sync_companion_overlays(app: &AppHandle) {
    let state = app.state::<App>();
    let now = now_ms();
    let (avatar_view, bubble_view, highlight_view) = {
        let c = lock(&state.companion);
        (c.avatar_view(), c.bubble_view(now), c.highlight_view())
    };
    let _ = app.emit_to(AVATAR, "avatar-state", &avatar_view);
    if !bubble_view.visible
        && let Some(b) = app.get_webview_window(BUBBLE)
    {
        let _ = b.set_ignore_cursor_events(true);
        let _ = b.hide();
    }
    if !highlight_view.visible
        && let Some(h) = app.get_webview_window(HIGHLIGHT)
    {
        let _ = h.set_ignore_cursor_events(true);
        let _ = h.hide();
    }
}

/// Physical pixel position of a global logical point on `monitor`.
fn physical_point(monitor: &MonitorInfo, x: f64, y: f64) -> (f64, f64) {
    (
        monitor.phys_rect.x + (x - monitor.full_rect.x) * monitor.scale,
        monitor.phys_rect.y + (y - monitor.full_rect.y) * monitor.scale,
    )
}

/// Global logical position of a physical pixel point on `monitor`.
fn logical_point(monitor: &MonitorInfo, px: f64, py: f64) -> (f64, f64) {
    (
        monitor.full_rect.x + (px - monitor.phys_rect.x) / monitor.scale,
        monitor.full_rect.y + (py - monitor.phys_rect.y) / monitor.scale,
    )
}

/// Physical left/right side of a cross-display destination, used for the pre-teleport look.
/// Monitor logical rects use per-display scales and can overlap, so comparing logical x can point
/// the wrong way; zero means vertically stacked (the cat only turns left/right).
fn teleport_facing_hint(
    source: Option<&MonitorInfo>,
    source_pos: (f64, f64),
    target: &MonitorInfo,
    target_pos: (f64, f64),
) -> i8 {
    let source_x = source
        .map(|m| physical_point(m, source_pos.0, source_pos.1).0)
        .unwrap_or(source_pos.0);
    let target_x = physical_point(target, target_pos.0, target_pos.1).0;
    if (target_x - source_x).abs() < 1.0 {
        0
    } else if target_x < source_x {
        -1
    } else {
        1
    }
}

/// Whether two snapshots describe the same physical display.
fn same_physical_monitor(a: &MonitorInfo, b: &MonitorInfo) -> bool {
    (a.phys_rect.x - b.phys_rect.x).abs() < 1.0
        && (a.phys_rect.y - b.phys_rect.y).abs() < 1.0
        && (a.phys_rect.width - b.phys_rect.width).abs() < 1.0
        && (a.phys_rect.height - b.phys_rect.height).abs() < 1.0
}

fn set_companion_window_pos(
    window: &WebviewWindow,
    x: f64,
    y: f64,
    monitor: Option<&MonitorInfo>,
    used_physical: bool,
) {
    // Every Windows driver path now yields global logical coordinates divided by each monitor's
    // own scale, while Tauri's `LogicalPosition` converts through the window's current monitor.
    // When the target is on a different-DPI display that ratio is wrong, so use the explicit
    // per-monitor physical mapping whenever the target monitor is known. macOS keeps its
    // logical path (and the cursor fallback still wins where that mapping is authoritative).
    let use_physical = monitor.is_some() && (used_physical || cfg!(windows));
    if use_physical && let Some(m) = monitor {
        let (px, py) = physical_point(m, x, y);
        let _ = window.set_position(PhysicalPosition::new(px.round() as i32, py.round() as i32));
    } else {
        let _ = window.set_position(LogicalPosition::new(x, y));
    }
}

/// Applies `step` to the companion windows and returns whether the bubble surface is actually on
/// screen. `step.bubble_view.visible` is only the coordinator's intent; a window that failed to
/// build or show is not a bubble the user saw, and a caller that reports it as shown would spend
/// the daily cap and mute the topic for a remark nobody read. `is_visible` waits for the window
/// message it follows, so the answer includes a hide that was already queued.
fn apply_companion_step(
    app: &AppHandle,
    step: &CompanionStep,
    set_avatar_pos: bool,
    cursor_logical: Option<(f64, f64)>,
    monitor: Option<&MonitorInfo>,
    used_physical: bool,
) -> bool {
    if let Ok(avatar) = avatar_window(app) {
        if set_avatar_pos {
            set_companion_window_pos(
                &avatar,
                step.avatar_rect.x,
                step.avatar_rect.y,
                monitor,
                used_physical,
            );
        }
        // The cat shrinks/fades during the teleport; a transparent window must not keep
        // capturing clicks over an invisible body.
        let teleporting = step.avatar_view.animation.starts_with("teleport-");
        let interactive = !teleporting
            && cursor_logical.is_some_and(|c| is_cursor_over_avatar_body(c, step.avatar_rect));
        let _ = avatar.set_ignore_cursor_events(!interactive);
        if !avatar.is_visible().unwrap_or(false) {
            let _ = avatar.show();
        }
        let _ = app.emit_to(AVATAR, "avatar-state", &step.avatar_view);
    }
    let mut bubble_shown = false;
    match step.bubble_rect {
        Some(rect) if step.bubble_view.visible => {
            if let Ok(bubble) = bubble_window(app) {
                set_companion_window_pos(&bubble, rect.x, rect.y, monitor, used_physical);
                let _ = bubble.set_size(LogicalSize::new(rect.width, rect.height));
                let _ = bubble.set_ignore_cursor_events(false);
                let _ = app.emit_to(BUBBLE, "bubble-state", &step.bubble_view);
                if !bubble.is_visible().unwrap_or(false) {
                    let _ = bubble.show();
                }
                bubble_shown = bubble.is_visible().unwrap_or(false);
            }
        }
        _ => {
            if let Some(bubble) = app.get_webview_window(BUBBLE)
                && bubble.is_visible().unwrap_or(false)
            {
                let _ = bubble.set_ignore_cursor_events(true);
                let _ = bubble.hide();
            }
        }
    }
    match step.highlight_rect {
        Some(rect) if step.highlight_view.visible => {
            if let Ok(hl) = highlight_window(app) {
                set_companion_window_pos(&hl, rect.x, rect.y, monitor, used_physical);
                let _ = hl.set_size(LogicalSize::new(rect.width, rect.height));
                let _ = hl.set_ignore_cursor_events(true);
                let _ = app.emit_to(HIGHLIGHT, "highlight-state", &step.highlight_view);
                if !hl.is_visible().unwrap_or(false) {
                    let _ = hl.show();
                }
            }
        }
        _ => {
            if let Some(hl) = app.get_webview_window(HIGHLIGHT)
                && hl.is_visible().unwrap_or(false)
            {
                let _ = hl.set_ignore_cursor_events(true);
                let _ = hl.hide();
            }
        }
    }
    if let Some(prefill) = &step.raise_chatbox {
        ask_with_prefill(app.clone(), prefill.clone());
    }
    if step.dismiss_chatbox {
        hide_panel(app);
    }
    bubble_shown
}

/// The cat shows that an answer is being prepared while the chatbox is open.
pub fn notify_companion_thinking(app: &AppHandle) {
    let state = app.state::<App>();
    let view = {
        let mut companion = lock(&state.companion);
        companion.set_chat_activity(Some("typing"));
        companion.avatar_view()
    };
    let _ = app.emit_to(AVATAR, "avatar-state", &view);
}

/// Submits one analysis to the companion and reports whether this submission's text is the
/// bubble on screen afterwards. The proactive worker needs the answer: the arbiter can still
/// swallow a bubble (a snoozed cat, a deferral), and a remark the user never saw must not count
/// as spoken.
pub fn submit_companion_analysis(
    app: &AppHandle,
    result: AnalysisResult,
    escalation: Option<OutputGrade>,
    origin: BubbleOrigin,
) -> bool {
    let submitted = result.text.clone();
    let state = app.state::<App>();
    let monitors = get_available_monitors(app);
    let cursor_info = global_cursor_and_monitor(app, state.driver.as_ref(), &monitors);
    let cursor_logical = cursor_info.map(|(pt, _, _)| pt);
    let active_monitor = cursor_info
        .and_then(|(_, idx, _)| idx.and_then(|i| monitors.get(i).copied()))
        .or_else(|| monitors.first().copied());
    let used_physical = cursor_info.is_some_and(|(_, _, phys)| phys);
    let step = {
        let mut companion = lock(&state.companion);
        if let Some(m) = active_monitor {
            companion.set_display(m.work_rect);
        }
        companion.submit_analysis_as(now_ms(), result, escalation, origin)
    };
    let visible =
        step.bubble_view.visible && submitted.as_deref() == Some(step.bubble_view.text.as_str());
    let surface = apply_companion_step(
        app,
        &step,
        false,
        cursor_logical,
        active_monitor.as_ref(),
        used_physical,
    );
    // Both must hold: this remark is the bubble's text, and its window is actually on screen.
    visible && surface
}

pub fn notify_companion_turn_finished(app: &AppHandle, conversation: &Conversation) {
    let state = app.state::<App>();
    let scene = lock(&state.companion).active_scene();
    lock(&state.companion).set_chat_activity(None);
    let panel_visible = app
        .get_webview_window(PANEL)
        .and_then(|p| p.is_visible().ok())
        .unwrap_or(false);
    if panel_visible {
        let mut result = AnalysisResult::of(&scene, OutputGrade::Animation);
        result.animation = Some("nod".into());
        result.duration_ms = 900;
        submit_companion_analysis(app, result, None, BubbleOrigin::Answer);
        return;
    }
    let Some(summary) = conversation
        .turns
        .last()
        .and_then(|t| t.answer.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(|line| {
            let mut s: String = line.chars().take(140).collect();
            if line.chars().count() > 140 {
                s.push('…');
            }
            s
        })
    else {
        return;
    };
    let mut result = AnalysisResult::of(&scene, OutputGrade::Bubble);
    result.text = Some(summary);
    result.animation = Some("curious".into());
    result.duration_ms = 1_200;
    result.ttl_ms = 8_000;
    // This bubble summarizes the answer the open conversation just received: Expand must reopen
    // that conversation, not start one seeded with the summary (F3).
    submit_companion_analysis(app, result, None, BubbleOrigin::Answer);
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorInfo {
    full_rect: ScreenRect,
    work_rect: ScreenRect,
    phys_rect: ScreenRect,
    scale: f64,
}

impl MonitorInfo {
    fn contains_point(&self, x: f64, y: f64) -> bool {
        x >= self.full_rect.x
            && x < self.full_rect.x + self.full_rect.width
            && y >= self.full_rect.y
            && y < self.full_rect.y + self.full_rect.height
    }

    fn contains_rect(&self, rect: ScreenRect) -> bool {
        rect.x >= self.full_rect.x
            && rect.y >= self.full_rect.y
            && rect.x + rect.width <= self.full_rect.x + self.full_rect.width
            && rect.y + rect.height <= self.full_rect.y + self.full_rect.height
    }

    fn contains_physical_point(&self, px: f64, py: f64) -> bool {
        px >= self.phys_rect.x
            && px < self.phys_rect.x + self.phys_rect.width
            && py >= self.phys_rect.y
            && py < self.phys_rect.y + self.phys_rect.height
    }
}

fn get_available_monitors(app: &AppHandle) -> Vec<MonitorInfo> {
    app.available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            let s = m.scale_factor().max(1.0);
            let pos = m.position();
            let size = m.size();
            let work = m.work_area();
            MonitorInfo {
                full_rect: ScreenRect {
                    x: f64::from(pos.x) / s,
                    y: f64::from(pos.y) / s,
                    width: f64::from(size.width) / s,
                    height: f64::from(size.height) / s,
                },
                work_rect: ScreenRect {
                    x: f64::from(work.position.x) / s,
                    y: f64::from(work.position.y) / s,
                    width: f64::from(work.size.width) / s,
                    height: f64::from(work.size.height) / s,
                },
                phys_rect: ScreenRect {
                    x: f64::from(pos.x),
                    y: f64::from(pos.y),
                    width: f64::from(size.width),
                    height: f64::from(size.height),
                },
                scale: s,
            }
        })
        .collect()
}

/// The Tauri monitor for a driver display, matched by the driver's per-display logical bounds.
/// A global logical point cannot do this on a mixed-DPI desktop: each monitor's origin is divided
/// by its own scale, so a high-DPI display beside a low-DPI one overlaps the latter's rect.
fn monitor_for_display(
    driver: &dyn OsDriver,
    monitors: &[MonitorInfo],
    display: DisplayId,
) -> Option<usize> {
    let bounds = driver.display_bounds(display).ok()?;
    monitor_for_bounds(
        monitors,
        ScreenRect {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        },
    )
}

/// The monitor whose logical rect matches a driver display's bounds.
fn monitor_for_bounds(monitors: &[MonitorInfo], bounds: ScreenRect) -> Option<usize> {
    monitors.iter().position(|m| {
        (m.full_rect.x - bounds.x).abs() < 1.0
            && (m.full_rect.y - bounds.y).abs() < 1.0
            && (m.full_rect.width - bounds.width).abs() < 1.0
            && (m.full_rect.height - bounds.height).abs() < 1.0
    })
}

/// The monitor showing `rect`: the current monitor matching where it was placed when that still
/// holds it, otherwise the first monitor whose (possibly overlapping) logical rect contains its
/// center. Returns `None` when no connected monitor holds the rect, so callers can fall back to
/// the cursor's display. The snapshots in `monitors` win, so a cached placement from a display
/// that was unplugged or rescaled cannot be used.
fn monitor_holding(
    monitors: &[MonitorInfo],
    placed_on: Option<MonitorInfo>,
    rect: ScreenRect,
) -> Option<MonitorInfo> {
    if let Some(m) = placed_on
        .and_then(|p| {
            monitors
                .iter()
                .find(|m| same_physical_monitor(m, &p))
                .copied()
        })
        .filter(|m| m.contains_rect(rect))
    {
        return Some(m);
    }
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    monitors.iter().find(|m| m.contains_point(cx, cy)).copied()
}

/// Resolves the cursor position in global logical coordinates and the matched monitor index.
/// Uses `driver.display_bounds` when available and falls back to Tauri's physical
/// `app.cursor_position()` matched against each monitor's non-overlapping physical bounds
/// so mixed-DPI multi-monitor setups never mis-map onto the wrong display.
fn global_cursor_and_monitor(
    app: &AppHandle,
    driver: &dyn OsDriver,
    monitors: &[MonitorInfo],
) -> Option<((f64, f64), Option<usize>, bool)> {
    if let Ok(c) = driver.cursor()
        && let Ok(b) = driver.display_bounds(c.display)
    {
        let pt = (b.x + c.x * b.width, b.y + c.y * b.height);
        let idx = monitor_for_display(driver, monitors, c.display);
        return Some((pt, idx, false));
    }
    let pos = app.cursor_position().ok()?;
    if let Some(idx) = monitors
        .iter()
        .position(|m| m.contains_physical_point(pos.x, pos.y))
    {
        let m = &monitors[idx];
        let u = (pos.x - m.phys_rect.x) / m.phys_rect.width.max(1.0);
        let v = (pos.y - m.phys_rect.y) / m.phys_rect.height.max(1.0);
        let pt = (
            m.full_rect.x + u * m.full_rect.width,
            m.full_rect.y + v * m.full_rect.height,
        );
        return Some((pt, Some(idx), true));
    }
    None
}

fn should_emit_avatar_view(prev: Option<&AvatarView>, next: &AvatarView) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    prev.animation != next.animation
        || prev.dock != next.dock
        || prev.snoozed != next.snoozed
        || prev.facing != next.facing
        || (prev.speed == 0) != (next.speed == 0)
        || prev.speed.abs_diff(next.speed) >= 35
}

/// The companion loop's stationary cadence while the pointer is near the cat: hit-testing for
/// click-through must respond as the cursor approaches the transparent window.
const COMPANION_NEAR_MS: u64 = 60;
/// The stationary cadence while the pointer is far from the cat. The old loop ran every 60 ms
/// everywhere (16.7 wakes/s); a far pointer only needs the slow tier, which keeps its neighbours
/// (teleport windows, panel placement) checked twice a second. Only used when a pointer-motion
/// watch can wake the loop early.
const COMPANION_FAR_MS: u64 = 500;
/// How close, in logical pixels, the pointer must be to the cat window to keep the fast tier.
const COMPANION_NEAR_DISTANCE: f64 = 200.0;
/// How often the companion loop asks the proactive schedule whether a look is due. The check is
/// local (the recorder's lightweight ring view and the schedule); only a due look starts a
/// worker, so this cadence costs no model call, copies no frames and probes no window or input
/// state. It is counted as one host wake-up.
const LOOK_CHECK_MS: u64 = 5_000;

/// The fallback period of the window-geometry read. Window events (a move, resize, show or hide
/// on Windows; a Space or app switch on macOS) wake the loop instead; this bounds how stale the
/// panel can become when an event is lost — remote desktop, display hotplug, or a driver that
/// cannot watch at all.
const GEOMETRY_FALLBACK_MS: u64 = 2_000;
/// The shortest gap between event-driven geometry reads while the cat is stationary. A drag
/// delivers many wakes; rebuilding the window list on each is wasted work.
const GEOMETRY_MIN_MS: u64 = 100;
/// The same gap while a walk is on screen: the window-list query feeds O(n²) occlusion scoring,
/// and it must not stutter a mid-stride walk.
const GEOMETRY_GLIDE_MS: u64 = 420;

/// Wakes the companion loop when the window geometry may have changed. One flag, not a counter:
/// a wake during a read only means one more read, and several changes between two reads are all
/// covered by the later one. Unlike the pointer watch, a geometry watch that stops delivering
/// needs no detection of its own — the fallback read bounds its staleness.
///
/// The unpark itself is throttled to [`GEOMETRY_MIN_MS`]: a drag delivers events at 60 Hz or
/// more, and every unpark runs the whole loop body (monitor and cursor queries, the companion
/// tick), not only the read. A suppressed unpark leaves the change marked, and the iteration the
/// loop parks for anyway reads it; only the read needs to keep up, not the loop.
struct GeometryWake {
    thread: std::sync::Mutex<Option<std::thread::Thread>>,
    dirty: std::sync::atomic::AtomicBool,
    /// When `wake` last unparked the loop, in the same clock as `now_ms`. Wall-clock corrections
    /// only stretch or shrink one throttle window.
    last_unpark_ms: std::sync::atomic::AtomicU64,
}

impl GeometryWake {
    fn new() -> Self {
        Self {
            thread: std::sync::Mutex::new(None),
            dirty: std::sync::atomic::AtomicBool::new(false),
            last_unpark_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Called once by the loop thread, before a watch starts delivering.
    fn attach(&self) {
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current());
    }

    fn wake(&self) {
        use std::sync::atomic::Ordering;
        self.dirty.store(true, Ordering::Release);
        let now = now_ms();
        let last = self.last_unpark_ms.load(Ordering::Relaxed);
        if !unpark_allowed(last, now)
            || self
                .last_unpark_ms
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            thread.unpark();
        }
    }

    fn dirty(&self) -> bool {
        self.dirty.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Called by the loop thread once it has read the geometry. A wake that lands after this
    /// marks the change again and is read on the next iteration.
    fn clear(&self) {
        self.dirty
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// What one window-geometry read found. The companion ticks on its own cadence and uses the
/// latest read; only the read itself is event-driven, so a tick performs no OS query and its
/// decisions (chatbox, teleport, working set) do not wait for a window event.
#[derive(Default)]
struct GeometrySnapshot {
    z_windows: Vec<WindowFrame>,
    focused_app: Option<String>,
    focused_win_info: Option<(String, ScreenRect)>,
    /// The focused window's display, as the driver reported it. Kept as the display's own rect,
    /// not as an index or a `MonitorInfo`: the display list is re-read on every tick, and an index
    /// from read time could name another display after a hotplug or rearrangement.
    focused_display: Option<ScreenRect>,
}

/// Whether a geometry wake may unpark the loop now: at most once per [`GEOMETRY_MIN_MS`]. The
/// dirty flag carries a suppressed wake, and the loop's own park timeout (at most
/// [`COMPANION_FAR_MS`]) reads it, so a burst never starves the change. `wrapping_sub` keeps the
/// wake live if the wall clock is corrected backwards.
fn unpark_allowed(last_ms: u64, now_ms: u64) -> bool {
    now_ms.wrapping_sub(last_ms) >= GEOMETRY_MIN_MS
}

/// Whether this iteration re-reads the window geometry: when no view has been emitted yet, every
/// fallback period even without an event, or after a change once the throttle allows. A change
/// seen too soon after the last read stays marked, so a later iteration reads it. `wrapping_sub`
/// matches [`unpark_allowed`]: a wall clock corrected backwards must not disable the read — and
/// with it the fallback that exists to self-heal — until the clock catches up.
/// Whether a geometry read may replace the cached snapshot. A failed enumeration says nothing
/// about the desktop, and on macOS a denied enumeration is indistinguishable from an empty one
/// (the driver returns an empty list), so the first unexplained empty read keeps the last good
/// snapshot; a second consecutive one is the desktop really being empty. A non-empty read always
/// replaces and resets the streak.
fn keep_geometry_read(
    raw_is_empty: bool,
    previous_has_windows: bool,
    empty_reads: &mut u32,
) -> bool {
    if !raw_is_empty {
        *empty_reads = 0;
        return true;
    }
    *empty_reads = empty_reads.saturating_add(1);
    !(previous_has_windows && *empty_reads == 1)
}

fn geometry_due(
    last_poll_ms: u64,
    now_ms: u64,
    dirty: bool,
    gliding: bool,
    have_view: bool,
) -> bool {
    if !have_view || now_ms.wrapping_sub(last_poll_ms) >= GEOMETRY_FALLBACK_MS {
        return true;
    }
    let floor = if gliding {
        GEOMETRY_GLIDE_MS
    } else {
        GEOMETRY_MIN_MS
    };
    dirty && now_ms.wrapping_sub(last_poll_ms) >= floor
}

/// Wakes the companion loop when the pointer moves. The far tier's long sleep decides where to
/// sleep from the previous sample, so without a wake a fast approach could cross the ring inside
/// one sleep and click on a window still set to click through. The driver coalesces wakes to one
/// per 50 ms; a driver that cannot watch motion leaves the tier timer as the only wake.
struct PointerWake {
    thread: std::sync::Mutex<Option<std::thread::Thread>>,
    /// How many wakes the watch has delivered. A far sample that sees the pointer move without
    /// this growing is how the loop learns the watch stopped delivering.
    wakes: std::sync::atomic::AtomicU64,
}

impl PointerWake {
    fn new() -> Self {
        Self {
            thread: std::sync::Mutex::new(None),
            wakes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Called once by the loop thread, before the watch starts delivering.
    fn attach(&self) {
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current());
    }

    fn wake(&self) {
        self.wakes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            thread.unpark();
        }
    }

    fn delivered(&self) -> u64 {
        self.wakes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// How many consecutive far samples may disagree before the watch is judged dead. One is not
/// enough: a sample taken exactly as the park expires can race the wake it was waiting for, and a
/// display rescale can move the logical cursor without the pointer moving. Two sleeps in a row
/// with movement and no wake is no race.
const MOTION_DEAD_MISSES: u8 = 2;

/// How much shorter than the far sleep a park may return and still count as a far sample. A park
/// cut short by a wake returns far sooner; a real one can only overshoot.
const FAR_SLEEP_TOLERANCE_MS: u64 = 25;

/// Whether this iteration actually slept the far tier. The tier is chosen before the park, but a
/// wake that arrived during the previous iteration's body leaves a token set, so the next park
/// returns at once even though the tier was far. Such a sample is as close to its predecessor as
/// a gliding one, and comparing it against the previous far sample would count a move inside the
/// drivers' 50 ms coalescing window as a missed wake.
fn far_sample_after(sleep_ms: u64, parked_ms: u64) -> bool {
    sleep_ms == COMPANION_FAR_MS && parked_ms + FAR_SLEEP_TOLERANCE_MS >= COMPANION_FAR_MS
}

/// Whether the motion watch is still delivering. The far tier is only safe while a wake can cut
/// its sleep short; if the watch stops (permission revoked, hook removed, driver torn down) the
/// loop must return to the fast tier for good, because the far sleep would again be the only
/// sampler between the pointer and the cat.
struct MotionLiveness {
    /// The previous far sample and the wake count it saw.
    last_far: Option<((f64, f64), u64)>,
    /// Consecutive far samples that showed movement with no wake.
    misses: u8,
    alive: bool,
}

impl MotionLiveness {
    fn new(alive: bool) -> Self {
        Self {
            last_far: None,
            misses: 0,
            alive,
        }
    }

    /// Forget the previous sample: the next far sample starts a new baseline. Called for an
    /// iteration that did not sleep the far tier (gliding, teleporting, a near pointer, an
    /// unknown cursor), because those samples are closer together than the wake coalescing.
    fn reset(&mut self) {
        self.last_far = None;
        self.misses = 0;
    }

    /// Feed one cursor sample taken after a far sleep. A far pointer that moved since the
    /// previous such sample without a wake in between means no wake arrived during a whole far
    /// sleep; after two of those in a row the watch is dead.
    fn observe(&mut self, cursor: (f64, f64), near: bool, wakes: u64) {
        if near || !self.alive {
            self.reset();
            return;
        }
        if let Some((previous, previous_wakes)) = self.last_far
            && wakes == previous_wakes
            && cursor != previous
        {
            self.misses = self.misses.saturating_add(1);
            if self.misses >= MOTION_DEAD_MISSES {
                self.alive = false;
            }
        } else {
            self.misses = 0;
        }
        self.last_far = Some((cursor, wakes));
    }

    fn alive(&self) -> bool {
        self.alive
    }
}

fn start_companion_loop(app: AppHandle) {
    // Wire OS click and scroll events into AttentionWorkingSet for click-heat & hover-scroll
    // attention scoring, plus subtle cat reactions.
    let input_handle = app.clone();
    let _input_watch = app
        .state::<App>()
        .driver
        .watch_input(Arc::new(move |event| {
            let (app_ref, kind) = match event {
                InputEvent::Click { app, .. } => (app, InteractionKind::Click),
                InputEvent::Scroll { app, .. } => (app, InteractionKind::HoverScroll),
            };
            let Some(app_id) = app_ref
                .as_ref()
                .and_then(|a| a.id.as_deref().or(a.name.as_deref()))
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            let state = input_handle.state::<App>();
            // Respect the user's allowlist and the "never captured" list before recording
            // click/scroll heat into the working set.
            let allowed = app_ref
                .as_ref()
                .and_then(|a| a.id.as_deref())
                .is_some_and(|id| state.capture_allows(id));
            if !allowed {
                return;
            }
            let mut companion = lock(&state.companion);
            let prev_anim = companion.avatar_view().animation;
            companion.record_interaction(now_ms(), app_id, kind);
            let next_view = companion.avatar_view();
            drop(companion);
            if next_view.animation != prev_anim {
                let _ = input_handle.emit_to(AVATAR, "avatar-state", &next_view);
            }
        }));

    std::thread::spawn(move || {
        let _keep_watch = _input_watch;
        let mut motion = AvatarMotionController::new();
        // The window-geometry read is event-driven; the companion tick is not (it performs no OS
        // query) and keeps its own cadence over the latest read.
        let mut last_poll_ms: u64 = 0;
        let mut last_tick_ms: u64 = 0;
        let mut geometry_snapshot = GeometrySnapshot::default();
        let mut empty_geometry_reads: u32 = 0;
        let mut last_frame_ms: u64 = now_ms();
        let mut last_emitted_view: Option<AvatarView> = None;
        let mut current_avatar_rect = ScreenRect {
            x: 0.0,
            y: 0.0,
            width: AVATAR_SIZE.0,
            height: AVATAR_SIZE.1,
        };
        let mut last_interactive: Option<bool> = None;
        let mut last_active_monitor: Option<MonitorInfo> = None;
        let mut last_used_physical = false;
        let mut frame_monitor: Option<MonitorInfo> = None;
        // The current walk leg in physical pixels plus the global logical endpoints it maps:
        // interpolating there keeps a cross-display walk continuous on mixed-DPI desktops.
        let mut walk_leg: Option<WalkLeg> = None;
        // The motion controller's own last frame position. A rebuilt leg projects from this
        // point, so the first frame after a retarget maps to `WalkLeg::start` (the drawn spot)
        // instead of snapping to one end of the new leg.
        let mut frame_pos: Option<(f64, f64)> = None;
        let mut last_target: Option<(f64, f64)> = None;
        let mut chatbox_was_attended = false;
        // The drawn cat position and display the open card was last placed for. A 1 px deadband
        // keeps a stationary cat from re-positioning the panel every loop; a display/work-area
        // change still forces a placement even when the cat has not moved.
        let mut last_chatbox_avatar: Option<((f64, f64), Option<MonitorInfo>)> = None;
        // Pointer-over attendance latches only after real pointer motion: the following card
        // must not attend itself by sliding under a pointer the user has not moved, while a
        // pointer resting on the card must keep the cat settled.
        let mut last_panel_pointer: Option<(f64, f64)> = None;
        let mut last_panel_hover_attended = false;
        // Pointer travel while it is inside the card, reset whenever it is outside. Accumulating
        // catches a slow entry that moves less than a pixel per loop sample.
        let mut panel_entry_travel = 0.0;
        let mut last_hover_seen_ms = 0;
        // Cross-display teleport: the gate debounces focus changes and rate-limits consecutive
        // teleports. `teleport_target_monitor` is the destination monitor captured at departure,
        // used if the monitor list changes while the cat is mid-poof.
        let mut teleport_gate = TeleportGate::default();
        let mut teleport_target_monitor: Option<MonitorInfo> = None;
        // Whether the last sample saw the pointer within the ring around the cat. The tier
        // decision for this iteration uses the previous sample, which is the point of the two
        // tiers: a far pointer is sampled rarely, and only once it is near does the loop speed up.
        // Start fast so the first placement is not delayed by the slow tier.
        let mut pointer_near = true;
        // The far tier's sleep is cut short by pointer movement, so a fast approach cannot cross
        // the ring unseen. Without a motion watch the tier timer is the only wake, as before.
        let wake = Arc::new(PointerWake::new());
        wake.attach();
        let motion_watch = app.state::<App>().driver.watch_motion({
            let wake = wake.clone();
            Arc::new(move || wake.wake())
        });
        // The slow tier is only safe when something can cut its sleep short. A driver without a
        // motion watch keeps the old 60 ms cadence rather than risk a fast approach crossing the
        // ring unseen, and a watch that stops delivering is detected and falls back the same way.
        // The watch is unregistered when the process ends.
        let mut liveness = MotionLiveness::new(motion_watch.is_ok());
        let _motion_watch = motion_watch;
        // Window geometry wakes the loop: the visible-window list and its occlusion scoring are
        // re-read on a move/resize/show/hide (Windows) or a Space/app switch (macOS), with the
        // 2 s fallback below bounding staleness when an event is lost. A click raises a window
        // without moving it, so the frontmost-app change wakes the same read through the focus
        // watch (independent of the recorder's; watches do not disturb each other); a change to
        // Tweakie's own window is filtered out, as the geometry watch filters it. A driver
        // without either watch leaves the fallback as the only reader.
        let geometry_wake = Arc::new(GeometryWake::new());
        geometry_wake.attach();
        let geometry_watch = app.state::<App>().driver.watch_geometry({
            let wake = geometry_wake.clone();
            Arc::new(move || wake.wake())
        });
        let focus_watch = app.state::<App>().driver.watch_focus({
            let wake = geometry_wake.clone();
            Arc::new(move |pid| {
                // A foreground change to Tweakie's own window moves nothing that
                // `visible_windows` lists; the geometry watch already skips own-process
                // events, and this keeps the focus-driven wake as restricted.
                if pid != Some(std::process::id()) {
                    wake.wake();
                }
            })
        });
        // Unregistered when the process ends.
        let _geometry_watches = (geometry_watch, focus_watch);

        // The proactive look's schedule, and the flag that keeps one judge call in flight. The
        // rules are re-read at every check; a save restarts the interval clock, while the lines
        // the judge already said stay.
        let Some(look_host) = app.state::<App>().look_host.get().cloned() else {
            return;
        };
        // The flag holds the running look's generation (0 = none), so a worker that outlived the
        // in-flight window cannot release the slot of the look that replaced it.
        let look_running = Arc::new(AtomicU64::new(0));
        let mut look_generation: u64 = 0;
        let mut look_started_at: Option<std::time::Instant> = None;
        let mut last_look_check_ms: u64 = 0;
        let mut last_draft_check_ms: u64 = 0;
        let mut last_attention_epoch = lock(&app.state::<App>().companion).attention_epoch();
        let mut last_look_rules = lock(&app.state::<App>().rules).proactive.clone();
        // The resource recipe (#405, spec §7): one log line a minute with the delta, counts only.
        let mut counters_at = common::counters::snapshot();
        let mut counters_logged_ms = now_ms();

        loop {
            let gliding = motion.is_gliding();
            let teleporting = {
                let state = app.state::<App>();
                lock(&state.companion).is_teleporting()
            };
            // 60fps while gliding or teleporting; 16Hz while the stationary pointer is near the
            // cat so transparent-pixel click-through hit-testing responds as it approaches; 2Hz
            // while it is far away. A moving pointer wakes the park early in every tier.
            let sleep_ms = if gliding || teleporting {
                16
            } else if pointer_near || !liveness.alive() {
                COMPANION_NEAR_MS
            } else {
                COMPANION_FAR_MS
            };
            // A monotonic clock: a wall-clock step during the park must not turn a full far
            // sleep into a short one or the reverse.
            let park_started = std::time::Instant::now();
            std::thread::park_timeout(Duration::from_millis(sleep_ms));
            let parked_ms = u64::try_from(park_started.elapsed().as_millis()).unwrap_or(u64::MAX);

            let now = now_ms();
            // What the park actually did, not what it was asked for: a stale wake token from
            // the previous iteration makes a far-tier park return at once.
            let far_sleep = far_sample_after(sleep_ms, parked_ms);
            let dt_ms = now.saturating_sub(last_frame_ms).clamp(8, 60);
            last_frame_ms = now;

            let state = app.state::<App>();
            let chatbox_open = lock(&state.companion).is_chatbox_open();
            // The panel stays open after the user clicks elsewhere. Only input focus on the panel
            // means the user is still attending to the conversation; then the cat settles and
            // faces it, otherwise the cat resumes its own working-set-driven movement.
            let panel_focused = chatbox_open
                && app
                    .get_webview_window(PANEL)
                    .and_then(|p| p.is_focused().ok())
                    .unwrap_or(false);
            let monitors = get_available_monitors(&app);
            let cursor_info = global_cursor_and_monitor(&app, state.driver.as_ref(), &monitors);
            let cursor_logical = cursor_info.map(|(pt, _, _)| pt);
            let cursor_monitor = cursor_info
                .and_then(|(_, idx, _)| idx)
                .and_then(|i| monitors.get(i).copied());
            // A failed cursor read is unknown, not far: one missing sample must not slow the loop
            // down for another interval after readings recover.
            pointer_near = match cursor_logical {
                None => true,
                Some(cursor) => {
                    // Mixed-DPI logical spaces overlap, so only a pointer on the cat's own
                    // display can be near it; an unknown monitor on either side is not a reason
                    // to declare the pointer far.
                    let same_display = match (*lock(&state.displayed_monitor), cursor_monitor) {
                        (Some(avatar), Some(cursor)) => same_physical_monitor(&avatar, &cursor),
                        _ => true,
                    };
                    same_display
                        && (is_cursor_near_avatar(
                            cursor,
                            current_avatar_rect,
                            COMPANION_NEAR_DISTANCE,
                        ) || (chatbox_open
                            && chatbox_rect(&state, &monitors, cursor_monitor).is_some_and(
                                |rect| is_cursor_near_avatar(cursor, rect, COMPANION_NEAR_DISTANCE),
                            )))
                }
            };
            // A far pointer is sampled twice a second; if it moved between two far samples
            // without the watch delivering a wake, the watch is gone and the far tier is no
            // longer safe, so the loop keeps the fast cadence from then on. Only a sample taken
            // after a far sleep counts: gliding and teleporting iterate every 16 ms, faster
            // than the drivers coalesce wakes to 50 ms, so their samples start no comparison.
            if far_sleep && let Some(cursor) = cursor_logical {
                liveness.observe(cursor, pointer_near, wake.delivered());
            } else {
                liveness.reset();
            }
            // The teleport state machine runs on the frame loop, not the slower geometry poll:
            // the departure/arrival windows are short, and the window moves exactly once at Swap.
            // Bind the action before matching: a temporary guard in a `match` scrutinee would
            // stay held through every arm, and the arms below lock the companion again.
            let teleport_action = lock(&state.companion).poll_teleport(now);
            match teleport_action {
                TeleportAction::None => {}
                TeleportAction::Swap { destination, step } => {
                    let monitor = monitor_holding(&monitors, teleport_target_monitor, destination)
                        .or(teleport_target_monitor)
                        .or(last_active_monitor);
                    apply_companion_step(
                        &app,
                        &step,
                        true,
                        cursor_logical,
                        monitor.as_ref(),
                        last_used_physical,
                    );
                    *lock(&state.displayed_avatar) = destination;
                    *lock(&state.displayed_monitor) = monitor;
                    frame_monitor = monitor;
                    frame_pos = Some((destination.x, destination.y));
                    walk_leg = None;
                    motion.settle_at((destination.x, destination.y));
                    current_avatar_rect = destination;
                    last_target = Some((destination.x, destination.y));
                    last_active_monitor = monitor;
                    teleport_target_monitor = None;
                    last_interactive = Some(false);
                    last_emitted_view = Some(step.avatar_view);
                    // Read the flag before entering the block: a temporary guard in an `if`
                    // condition lives until the end of the statement, and `place_chatbox_with`
                    // locks the companion again, so `if lock(..).is_..` would self-deadlock.
                    let chatbox_open_now = lock(&state.companion).is_chatbox_open();
                    if chatbox_open_now {
                        place_chatbox_with(&app, &monitors);
                        last_chatbox_avatar = Some(((destination.x, destination.y), monitor));
                    }
                }
                TeleportAction::Complete { step } => {
                    let monitor = *lock(&state.displayed_monitor);
                    apply_companion_step(
                        &app,
                        &step,
                        false,
                        cursor_logical,
                        monitor.as_ref(),
                        last_used_physical,
                    );
                    current_avatar_rect = step.avatar_rect;
                    last_interactive = Some(
                        cursor_logical
                            .is_some_and(|c| is_cursor_over_avatar_body(c, step.avatar_rect)),
                    );
                    last_emitted_view = Some(step.avatar_view);
                }
            }
            let pointer_step = pointer_distance(last_panel_pointer, cursor_logical);
            if let Some(point) = cursor_logical {
                last_panel_pointer = Some(point);
            }
            let pointer_over_panel = match (chatbox_open, cursor_logical) {
                (true, None) => {
                    let over = hover_survives_cursor_gap(
                        last_panel_hover_attended,
                        last_hover_seen_ms,
                        now,
                    );
                    last_panel_hover_attended = over;
                    over
                }
                (true, Some(point)) => {
                    let inside = chatbox_contains(&state, &monitors, cursor_monitor, point);
                    if inside {
                        last_hover_seen_ms = now;
                    } else {
                        last_hover_seen_ms = 0;
                    }
                    let moved = hover_entry_moved(&mut panel_entry_travel, inside, pointer_step);
                    let over = pointer_over_attends(inside, moved, last_panel_hover_attended);
                    last_panel_hover_attended = over;
                    over
                }
                (false, _) => {
                    // Reset the whole hover state while closed: motion from before the card
                    // appeared must not arm the latch on the first open sample.
                    last_panel_pointer = None;
                    panel_entry_travel = 0.0;
                    last_panel_hover_attended = false;
                    last_hover_seen_ms = 0;
                    false
                }
            };
            let chatbox_attended = {
                let mut companion = lock(&state.companion);
                companion.set_chatbox_attended(panel_focused || pointer_over_panel);
                companion.is_chatbox_attended(now)
            };

            // When the user turns to the chatbox, the cat settles where it is *drawn*, not at the
            // walk target the engine had already chosen: an in-flight leg stops here instead of
            // carrying the cat to the stale destination.
            if chatbox_attended && !chatbox_was_attended {
                // Settle at the position the window is actually drawn at: every motion frame
                // records it (mapped back from physical pixels on Windows).
                let displayed = *lock(&state.displayed_avatar);
                lock(&state.companion).place_avatar_at(displayed);
                motion.settle_at((displayed.x, displayed.y));
                *lock(&state.displayed_avatar) = displayed;
                let monitor =
                    monitor_holding(&monitors, *lock(&state.displayed_monitor), displayed);
                *lock(&state.displayed_monitor) = monitor;
                // Nothing will glide a frozen cat here: the settle above makes the next target
                // change a no-op, so show and place it now at the settled spot.
                if let Ok(avatar) = avatar_window(&app) {
                    set_companion_window_pos(
                        &avatar,
                        displayed.x,
                        displayed.y,
                        monitor.as_ref(),
                        cursor_info.is_some_and(|(_, _, phys)| phys),
                    );
                    let _ = avatar.show();
                }
                current_avatar_rect = displayed;
                frame_monitor = monitor;
            }
            chatbox_was_attended = chatbox_attended;

            // Read OS window geometry on an OS event instead of on a timer: a settled desktop
            // costs the fallback read every 2 s and nothing else. The throttle keeps a drag from
            // rebuilding the list on every wake, and the wider glide floor keeps the O(n²)
            // occlusion scoring from stuttering a mid-stride walk.
            if geometry_due(
                last_poll_ms,
                now,
                geometry_wake.dirty(),
                gliding,
                last_emitted_view.is_some(),
            ) {
                geometry_wake.clear();
                last_poll_ms = now;
                // A geometry read is a context-host wake-up: event-driven or the fallback tick.
                common::counters::wakeup();
                if monitors.is_empty() {
                    continue;
                }
                // Build the window frames with exact global logical coordinates across all
                // displays. This is the only part of the loop that queries the window list.
                // A failed read keeps the last good snapshot: it says nothing about the desktop,
                // and replacing it with an empty list would treat the screen as blank until the
                // next event or the fallback.
                common::counters::os_query();
                let accepted_windows = match state.driver.visible_windows() {
                    Ok(raw_windows) => keep_geometry_read(
                        raw_windows.is_empty(),
                        !geometry_snapshot.z_windows.is_empty(),
                        &mut empty_geometry_reads,
                    )
                    .then_some(raw_windows),
                    Err(_) => {
                        // A failure is silence, not confirmation of an empty desktop: restart
                        // the streak so an empty read on either side cannot pair with another.
                        empty_geometry_reads = 0;
                        None
                    }
                };
                if let Some(raw_windows) = accepted_windows {
                    let mut snapshot = GeometrySnapshot::default();
                    for w in &raw_windows {
                        let Ok(bounds) = state.driver.display_bounds(w.display) else {
                            continue;
                        };
                        let disp_rect = ScreenRect {
                            x: bounds.x,
                            y: bounds.y,
                            width: bounds.width,
                            height: bounds.height,
                        };
                        let global_win_rect = normalize_to_screen_rect(w.rect, disp_rect);
                        let app_id = w
                            .app
                            .clone()
                            .unwrap_or_else(|| format!("win-{}", w.window_id));
                        if w.focused && snapshot.focused_app.is_none() {
                            snapshot.focused_app = Some(app_id.clone());
                            snapshot.focused_win_info = Some((app_id.clone(), global_win_rect));
                            snapshot.focused_display = Some(disp_rect);
                        }
                        snapshot.z_windows.push(WindowFrame {
                            rect: global_win_rect,
                            app: app_id,
                        });
                    }

                    if snapshot.focused_app.is_none()
                        && let Some(first) = snapshot.z_windows.first()
                    {
                        snapshot.focused_app = Some(first.app.clone());
                        snapshot.focused_win_info = Some((first.app.clone(), first.rect));
                    }
                    if snapshot.focused_app.is_none() {
                        common::counters::os_query();
                    }
                    if snapshot.focused_app.is_none()
                        && let Ok(fg) = state.driver.focused_app()
                    {
                        snapshot.focused_app = fg.id.or(fg.name);
                    }
                    geometry_snapshot = snapshot;
                }
            }

            // The proactive look (#403): a local check at a slow cadence, and a worker for the
            // one blocking part. A due look starts one worker; until it settles, no second look
            // is polled, so at most one judge call is in flight. The check reads the recorder's
            // lightweight ring view (events and bodies, no frames and no OS probe) and the host
            // re-checks the switch, consent, pause, allowlist and hourly caps, so the switch
            // being off, or a paused or unidentified front, skips the read entirely.
            // A worker that hangs rather than panics holds this flag, and the host's own
            // recovery only runs when poll is reached; after its in-flight window, clear the
            // flag so the next poll can time the mark out. The stale look is past its packet
            // deadline, so it cannot place a line even if it wakes.
            if look_running.load(Ordering::Acquire) != 0
                && !look_within_in_flight(look_started_at, std::time::Instant::now())
            {
                // The worker keeps its generation, so its late report cannot clear the slot of
                // the look that replaces it.
                look_running.store(0, Ordering::Release);
                eprintln!("tweakie: proactive look exceeded the in-flight window; recovering");
            }
            if look_running.load(Ordering::Acquire) == 0
                && now.wrapping_sub(last_look_check_ms) >= LOOK_CHECK_MS
            {
                last_look_check_ms = now;
                // The schedule check is the proactive host's one planned wake-up.
                common::counters::wakeup();
                let proactive = lock(&state.rules).proactive.clone();
                if proactive != last_look_rules {
                    lock(&look_host).set_rules(&proactive);
                    last_look_rules = proactive.clone();
                }
                let consent_granted = lock(&state.gate).consent() == Consent::Granted;
                // ADR-0011's one table says the proactive origin is single-turn and takes the
                // one-shot lane. Resolve rather than assume it, so a changed row stops the call
                // instead of silently running under a mode the table no longer grants. No
                // one-shot endpoint (a Claude Code subscription) likewise means no judge; the
                // schedule is not advanced for a look that could never be made.
                let plan =
                    ModelRouter::resolve_mode(ModelCallOrigin::Proactive, ModelMode::SingleTurn);
                let judge_ready = plan.lane == ModelRouteKind::OneShotModel
                    && plan.effective == ModelMode::SingleTurn
                    && lock(&state.judge).is_ready();
                // An unidentified frontmost app is not an allowed one: the reader path treats it
                // the same way, and a look must not speak about a target the policy cannot vouch
                // for.
                let allowed = geometry_snapshot
                    .focused_app
                    .as_deref()
                    .is_some_and(|id| state.capture_allows(id));
                // The loop's own gates run before the host can poll (R1): name the first refusal
                // so "the cat was silent" has a layer and a reason, and change nothing about the
                // order or the decisions themselves.
                let skip_reason = if !proactive.enabled {
                    Some(PollReason::Gated(GateDecision::Off))
                } else if !consent_granted {
                    Some(PollReason::Gated(GateDecision::Consent))
                } else if !judge_ready {
                    Some(PollReason::JudgeUnavailable)
                } else if !allowed {
                    Some(PollReason::Excluded)
                } else if !state.recording_wanted() {
                    // The Recorder may still be running while `set_recording(false)` is
                    // unwinding: without this a look could start after the user turned recent
                    // activity off (#420 F6).
                    Some(PollReason::RecordingOff)
                } else {
                    None
                };
                let ring = if skip_reason.is_none() {
                    state
                        .recorder
                        .look_ring(Duration::from_secs(proactive.event_window_secs()))
                } else {
                    None
                };
                let now_at = SystemTime::now();
                match (skip_reason, ring) {
                    (Some(reason), _) => {
                        // Lock order host -> session, as poll and settle hold them.
                        let mut host = lock(&look_host);
                        let session = lock(&state.session);
                        host.note_skip(now_at, reason, session.ledger(), &proactive);
                    }
                    (None, None) => {
                        let mut host = lock(&look_host);
                        let session = lock(&state.session);
                        host.note_skip(
                            now_at,
                            PollReason::NoInterval,
                            session.ledger(),
                            &proactive,
                        );
                    }
                    (None, Some(ring)) => {
                        let focus_at = focus_started_at(&ring.events);
                        let body_hash = current_body_hash(&ring.spans, focus_at);
                        // The trigger gates read the caller's clocks rather than sensing them
                        // again: the session's idle time and the companion's attention epoch
                        // say whether this is a moment worth a look. An unreadable idle time is
                        // no signal, and a new focus episode starts the settle window.
                        let idle = state.driver.idle_time().ok().flatten();
                        let (epoch, focus_since_ms) = {
                            let companion = lock(&state.companion);
                            (
                                companion.attention_epoch(),
                                companion.attention_focus_since_ms(),
                            )
                        };
                        let focus_since = focus_since_at(now, focus_since_ms, now_at);
                        let polled = {
                            // Lock order host -> session -> gate, as the judge worker's settle
                            // holds them; the reverse would deadlock against it.
                            let mut host = lock(&look_host);
                            let session = lock(&state.session);
                            let gate = lock(&state.gate);
                            host.poll(
                                session.ledger(),
                                &gate,
                                LookInput {
                                    now: now_at,
                                    signals: LookSignals {
                                        events: &ring.events,
                                        body_hash,
                                    },
                                    spans: &ring.spans,
                                    ring_since: ring.since,
                                    rules: &proactive,
                                    paused: ring.paused,
                                    allowed,
                                    idle,
                                    focus_since,
                                    explicit_busy: session.is_busy(),
                                    epoch,
                                    target_version: None,
                                },
                            )
                        };
                        if let Poll::Due(look) = polled {
                            // The packet's identity and action kinds come from the ring the look
                            // was scheduled from; the live slice is read by the worker after its
                            // front re-check, not from this possibly stale copy.
                            let packet = proactive::PacketInput::from_ring(&ring.events, epoch);
                            look_generation = look_generation.wrapping_add(1).max(1);
                            look_running.store(look_generation, Ordering::Release);
                            look_started_at = Some(std::time::Instant::now());
                            proactive::spawn_look(
                                &app,
                                look_host.clone(),
                                *look,
                                ring.policy_revision,
                                look_generation,
                                look_running.clone(),
                                packet,
                            );
                        }
                    }
                }
            }

            // A focus change ends the workspace a proactive bubble was about. The bubble must
            // not stay over the new app; its text waits in the tray instead, anchored to the
            // epoch it was written for.
            let epoch = lock(&state.companion).attention_epoch();
            if epoch != last_attention_epoch {
                let previous = last_attention_epoch;
                last_attention_epoch = epoch;
                // The take and the offer share `policy_change` with an allowlist save: the save
                // either drops the bubble before this takes it or discards the draft this
                // offers, so revoked text never reaches the tray through the migration.
                let offered = {
                    let _change = lock(&state.policy_change);
                    let stale = lock(&state.companion).take_proactive_bubble(now);
                    stale.is_some_and(|text| {
                        lock(&state.gate).delivery_allowed()
                            && lock(&state.drafts).offer(
                                SystemTime::now(),
                                previous,
                                "proactive",
                                None,
                                contracts::DraftPayload {
                                    body: text,
                                    ..contracts::DraftPayload::default()
                                },
                                DraftSource::Degraded,
                            )
                    })
                };
                if offered {
                    sync_draft_item(&state);
                }
            }

            // A waiting draft is short-lived: drop it once its TTL passes, so the tray never
            // offers text about a workspace the user has moved on from. The check is cheap and
            // touches the menu only when something actually expired.
            if now.wrapping_sub(last_draft_check_ms) >= 1_000 {
                last_draft_check_ms = now;
                if lock(&state.drafts).prune(SystemTime::now()) {
                    sync_draft_item(&state);
                }
            }

            if now.wrapping_sub(counters_logged_ms) >= 60_000 {
                let snapshot = common::counters::snapshot();
                let window = snapshot.since(counters_at);
                let secs = (now.wrapping_sub(counters_logged_ms) / 1_000).max(1);
                eprintln!(
                    "tweakie host counters: {} wakeups, {} OS queries in {} s",
                    window.wakeups, window.os_queries, secs
                );
                counters_at = snapshot;
                counters_logged_ms = now;
            }

            // The companion still ticks at the 240/420 ms cadence it had with the timer: a tick
            // runs no OS query, so it is not what this change removed, and its decisions must not
            // wait for a window event. It uses the latest geometry read; only that read is
            // event-driven, and the fallback above bounds its staleness. `wrapping_sub`, as in
            // the geometry schedule: a wall clock corrected backwards ticks at once instead of
            // freezing the decisions until the clock catches up.
            let tick_interval = if gliding { 420 } else { 240 };
            if now.wrapping_sub(last_tick_ms) >= tick_interval || last_emitted_view.is_none() {
                last_tick_ms = now;
                if monitors.is_empty() {
                    continue;
                }
                let cursor_pt = cursor_logical.unwrap_or((0.0, 0.0));
                let cursor_mon_idx = cursor_info.and_then(|(_, idx, _)| idx);
                let z_windows = &geometry_snapshot.z_windows;
                let focused_app = geometry_snapshot.focused_app.clone();
                let focused_win_info = geometry_snapshot.focused_win_info.clone();

                // Determine active monitor: the focused window's own display (resolved from the
                // driver's display, since mixed-DPI logical rects can overlap); else the monitor
                // containing its center; else the cursor's; else the primary monitor. The
                // display is matched against the current monitor list, so a list that changed
                // since the read cannot mis-map a cached index.
                let active_monitor = geometry_snapshot
                    .focused_display
                    .and_then(|rect| monitor_for_bounds(&monitors, rect))
                    .and_then(|i| monitors.get(i).copied())
                    .or_else(|| {
                        focused_win_info.and_then(|(_, r)| {
                            let cx = r.x + r.width * 0.5;
                            let cy = r.y + r.height * 0.5;
                            monitors.iter().find(|m| m.contains_point(cx, cy)).copied()
                        })
                    })
                    .or_else(|| cursor_mon_idx.and_then(|i| monitors.get(i).copied()))
                    .unwrap_or(monitors[0]);
                // While the user attends the chatbox the cat is frozen where it settled: use the
                // display the cat is shown on, not the focused window's, or clamping and placement
                // would carry the cat to another monitor. An unattended cat is free to follow the
                // focused window even though the panel stays on its own display.
                let active_monitor = if chatbox_attended {
                    let displayed = *lock(&state.displayed_avatar);
                    monitor_holding(&monitors, *lock(&state.displayed_monitor), displayed)
                        .unwrap_or(active_monitor)
                } else {
                    active_monitor
                };

                let mut step = lock(&state.companion).tick(
                    now,
                    active_monitor.work_rect,
                    cursor_pt,
                    z_windows,
                    focused_app.as_deref(),
                    None,
                );
                // A proactive bubble the user let time out is an ignoring outcome for the gate,
                // exactly as a dismissal is. The coordinator reports an expiry once.
                if lock(&state.companion).take_expired_bubble() == Some(BubbleOrigin::Proactive) {
                    lock(&state.gate).record(BubbleOutcome::Ignored);
                }

                current_avatar_rect = step.avatar_rect;
                let used_physical = cursor_info.is_some_and(|(_, _, phys)| phys);
                let drawn = *lock(&state.displayed_avatar);
                // Resolve the monitor the cat is drawn on before replacing `last_active_monitor`
                // with the destination monitor: the source is what makes this leg cross-display.
                let source_monitor =
                    monitor_holding(&monitors, *lock(&state.displayed_monitor), drawn)
                        .or(frame_monitor)
                        .or(last_active_monitor);
                last_active_monitor = Some(active_monitor);
                last_used_physical = used_physical;
                let next_target = (step.avatar_rect.x, step.avatar_rect.y);
                let same_target = last_target
                    .is_some_and(|(x, y)| (x - next_target.0).hypot(y - next_target.1) <= 0.5);
                let source_display = source_monitor
                    .map(|m| m.work_rect)
                    .unwrap_or_else(|| lock(&state.companion).display());
                let teleport_active = lock(&state.companion).is_teleporting();

                if teleport_active {
                    // `tick` returned the departure/arrival pose. The window itself moves only on
                    // the `Swap` action above, so locomotion must stay settled here.
                    motion.settle_at((drawn.x, drawn.y));
                    walk_leg = None;
                    frame_pos = Some((drawn.x, drawn.y));
                    last_target = Some(next_target);
                    apply_companion_step(
                        &app,
                        &step,
                        false,
                        cursor_logical,
                        source_monitor.as_ref(),
                        used_physical,
                    );
                    last_interactive = Some(false);
                    current_avatar_rect = step.avatar_rect;
                    last_emitted_view = Some(step.avatar_view);
                } else {
                    let cross_display = source_monitor
                        .is_some_and(|source| !same_physical_monitor(&source, &active_monitor));
                    let teleport_distance =
                        (next_target.0 - drawn.x).hypot(next_target.1 - drawn.y);
                    let decision = teleport_gate.update(
                        now,
                        cross_display,
                        teleport_distance,
                        active_monitor.work_rect,
                        next_target,
                    );
                    let facing_hint = teleport_facing_hint(
                        source_monitor.as_ref(),
                        (drawn.x, drawn.y),
                        &active_monitor,
                        next_target,
                    );
                    match decision {
                        TeleportDecision::Teleport => {
                            let destination = ScreenRect {
                                x: next_target.0,
                                y: next_target.1,
                                width: AVATAR_SIZE.0,
                                height: AVATAR_SIZE.1,
                            };
                            let mut teleport_step = lock(&state.companion).begin_teleport(
                                now,
                                drawn,
                                destination,
                                source_display,
                                active_monitor.work_rect,
                                facing_hint,
                            );
                            teleport_step.raise_chatbox = step.raise_chatbox.take();
                            teleport_step.dismiss_chatbox = step.dismiss_chatbox;
                            teleport_gate.mark_teleported(now);
                            teleport_target_monitor = Some(active_monitor);
                            motion.settle_at((drawn.x, drawn.y));
                            walk_leg = None;
                            frame_pos = Some((drawn.x, drawn.y));
                            last_target = Some(next_target);
                            apply_companion_step(
                                &app,
                                &teleport_step,
                                false,
                                cursor_logical,
                                source_monitor.as_ref(),
                                used_physical,
                            );
                            // The cat is already shrinking/fading; do not capture clicks there.
                            last_interactive = Some(false);
                            current_avatar_rect = teleport_step.avatar_rect;
                            last_emitted_view = Some(teleport_step.avatar_view);
                        }
                        TeleportDecision::Hold => {
                            let mut held = lock(&state.companion).hold_for_teleport(
                                now,
                                drawn,
                                source_display,
                                facing_hint,
                            );
                            held.raise_chatbox = step.raise_chatbox.take();
                            held.dismiss_chatbox = step.dismiss_chatbox;
                            motion.settle_at((drawn.x, drawn.y));
                            walk_leg = None;
                            frame_pos = Some((drawn.x, drawn.y));
                            last_target = Some(next_target);
                            apply_companion_step(
                                &app,
                                &held,
                                false,
                                cursor_logical,
                                source_monitor.as_ref(),
                                used_physical,
                            );
                            last_interactive =
                                Some(cursor_logical.is_some_and(|c| {
                                    is_cursor_over_avatar_body(c, held.avatar_rect)
                                }));
                            current_avatar_rect = held.avatar_rect;
                            last_emitted_view = Some(held.avatar_view);
                        }
                        TeleportDecision::None => {
                            teleport_target_monitor = None;
                            let initial = motion.set_target(next_target, step.avatar_view.dock);
                            if initial {
                                let phys =
                                    physical_point(&active_monitor, next_target.0, next_target.1);
                                walk_leg = Some(WalkLeg {
                                    start: phys,
                                    end: phys,
                                    from: next_target,
                                    to: next_target,
                                });
                                frame_pos = Some(next_target);
                            } else if !same_target {
                                // A new leg: interpolate from where the cat is drawn, on the
                                // display it is drawn on, to the new destination on the active
                                // display. Its parameter space starts at the controller's own
                                // last frame position, so the first frame after the retarget
                                // projects to `start` rather than outside the leg.
                                let from_monitor = frame_monitor
                                    .or_else(|| {
                                        monitor_holding(
                                            &monitors,
                                            *lock(&state.displayed_monitor),
                                            drawn,
                                        )
                                    })
                                    .unwrap_or(active_monitor);
                                walk_leg = Some(WalkLeg {
                                    start: physical_point(&from_monitor, drawn.x, drawn.y),
                                    end: physical_point(
                                        &active_monitor,
                                        next_target.0,
                                        next_target.1,
                                    ),
                                    from: frame_pos.unwrap_or(next_target),
                                    to: next_target,
                                });
                            }
                            last_target = Some(next_target);
                            apply_companion_step(
                                &app,
                                &step,
                                initial,
                                cursor_logical,
                                Some(&active_monitor),
                                used_physical,
                            );
                            if initial {
                                *lock(&state.displayed_avatar) = step.avatar_rect;
                                *lock(&state.displayed_monitor) = Some(active_monitor);
                                frame_monitor = Some(active_monitor);
                            }
                            last_interactive =
                                Some(cursor_logical.is_some_and(|c| {
                                    is_cursor_over_avatar_body(c, step.avatar_rect)
                                }));
                            last_emitted_view = Some(step.avatar_view);
                        }
                    }
                }
            }

            if let Some(frame) = motion.step(dt_ms) {
                frame_pos = Some(frame.pos);
                let mut drawn = frame.pos;
                if frame.moved
                    && let Ok(avatar) = avatar_window(&app)
                {
                    // A logical walk crosses a mixed-DPI desktop through a space whose monitors
                    // each use their own origin and scale, so converting each frame with the
                    // display it happens to be over teleports at the boundary. On Windows, where
                    // the explicit physical mapping is authoritative, interpolate the whole leg
                    // in physical pixels instead: the motion stays continuous across displays.
                    let monitor = if cfg!(windows) {
                        let leg = walk_leg.unwrap_or_else(|| {
                            let p = frame_monitor
                                .or(last_active_monitor)
                                .map(|m| physical_point(&m, frame.pos.0, frame.pos.1))
                                .unwrap_or(frame.pos);
                            WalkLeg {
                                start: p,
                                end: p,
                                from: frame.pos,
                                to: frame.pos,
                            }
                        });
                        let (px, py) = leg.physical_at(frame.pos);
                        let _ = avatar.set_position(PhysicalPosition::new(
                            px.round() as i32,
                            py.round() as i32,
                        ));
                        // Physical rects do not overlap, so this is the display the cat is on.
                        // Map the drawn physical point back to that display's logical space:
                        // hit-testing and the settle-on-attend path must follow where the cat is
                        // drawn, not the motion controller's destination-space frame point.
                        let monitor = monitors
                            .iter()
                            .find(|m| m.contains_physical_point(px, py))
                            .copied()
                            .or(last_active_monitor);
                        if let Some(m) = monitor {
                            drawn = logical_point(&m, px, py);
                        }
                        monitor
                    } else {
                        let cx = frame.pos.0 + AVATAR_SIZE.0 * 0.5;
                        let cy = frame.pos.1 + AVATAR_SIZE.1 * 0.5;
                        let monitor = frame_monitor
                            .filter(|m| m.contains_point(cx, cy))
                            .or_else(|| monitors.iter().find(|m| m.contains_point(cx, cy)).copied())
                            .or(last_active_monitor);
                        set_companion_window_pos(
                            &avatar,
                            frame.pos.0,
                            frame.pos.1,
                            monitor.as_ref(),
                            last_used_physical,
                        );
                        monitor
                    };
                    frame_monitor = monitor;
                    *lock(&state.displayed_monitor) = monitor;
                }
                current_avatar_rect.x = drawn.0;
                current_avatar_rect.y = drawn.1;
                *lock(&state.displayed_avatar) = ScreenRect {
                    x: drawn.0,
                    y: drawn.1,
                    width: AVATAR_SIZE.0,
                    height: AVATAR_SIZE.1,
                };
                let updated_view = lock(&state.companion).sync_live_motion(
                    now,
                    frame.gait,
                    frame.facing,
                    frame.speed,
                );
                if should_emit_avatar_view(last_emitted_view.as_ref(), &updated_view) {
                    let _ = app.emit_to(AVATAR, "avatar-state", &updated_view);
                    last_emitted_view = Some(updated_view);
                }
            }
            // The open card belongs to the cat: it follows the drawn position. The side chosen at
            // open is kept while it fits; `place_chatbox` flips it near a display edge.
            if chatbox_open {
                let drawn = *lock(&state.displayed_avatar);
                let monitor = monitor_holding(&monitors, *lock(&state.displayed_monitor), drawn)
                    .or_else(|| monitors.first().copied());
                let placement = ((drawn.x, drawn.y), monitor);
                let moved = last_chatbox_avatar.is_none_or(|(last, last_monitor)| {
                    (last.0 - drawn.x).hypot(last.1 - drawn.y) >= 1.0 || last_monitor != monitor
                });
                if moved {
                    place_chatbox_with(&app, &monitors);
                    last_chatbox_avatar = Some(placement);
                }
            } else {
                last_chatbox_avatar = None;
            }

            // Keep transparent corners/borders 100% click-through; only the cat body captures
            // clicks. A teleport makes the body temporarily invisible, so it stays click-through.
            let teleporting_now = lock(&state.companion).is_teleporting();
            let interactive = !teleporting_now
                && cursor_logical
                    .is_some_and(|c| is_cursor_over_avatar_body(c, current_avatar_rect));
            if last_interactive != Some(interactive)
                && let Ok(avatar) = avatar_window(&app)
            {
                let _ = avatar.set_ignore_cursor_events(!interactive);
                last_interactive = Some(interactive);
            }
        }
    });
}

pub fn hide_panel(app: &AppHandle) {
    let state = app.state::<App>();
    state.cancel_tails();
    state.cancel_tools();
    commands::abort_task(&state);
    lock(&state.session).cancel();
    // Closing ends the ask, so a pending confirmation goes with it exactly as the cancel command
    // clears it.
    commands::clear_action(&state);
    {
        // Same side-then-companion order as `place_chatbox_with`: a placement cannot restore a
        // side after this close has cleared it.
        let mut side = lock(&state.chatbox_side);
        *side = None;
        let mut companion = lock(&state.companion);
        companion.set_chatbox(None);
        companion.dismiss_chatbox();
    }
    if let Some(panel) = app.get_webview_window(PANEL) {
        let _ = panel.hide();
    }
    sync_companion_overlays(app);
}

/// Shows Settings, building the window if needed. False when it could not be built.
pub fn open_settings(app: &AppHandle) -> bool {
    open_settings_page(app, None)
}

/// Shows Settings on one rail page (such as "activity"), building the window if needed.
fn open_settings_at(app: &AppHandle, page: &str) -> bool {
    open_settings_page(app, Some(page))
}

fn open_settings_page(app: &AppHandle, page: Option<&str>) -> bool {
    let state = app.state::<App>();
    {
        // Persist the default choice on first open, like the Swift app.
        let mut settings = lock(&state.settings);
        if settings.agent.is_none() {
            settings.agent = Some(AgentChoice::detect());
        }
    }
    let _ = state.save_settings();

    if let Some(w) = app.get_webview_window(SETTINGS) {
        // A minimized window would be shown while still minimized, so asking for Settings
        // again would look like nothing happened. Only then: `SW_RESTORE` also un-maximizes,
        // and a maximized Settings window must stay maximized.
        if w.is_minimized().unwrap_or(false) {
            let _ = w.unminimize();
        }
        let _ = w.show();
        let _ = w.set_focus();
        if let Some(page) = page {
            // The window is already loaded; an unknown page id keeps the current page.
            let _ = w.eval(format!("showPage({page:?})"));
        }
        return true;
    }
    // The hash is how a fresh window learns its first page; settings.js honors it.
    let url = match page {
        Some(page) if page != "model" => format!("settings.html#{page}"),
        _ => "settings.html".to_string(),
    };
    let built = WebviewWindowBuilder::new(app, SETTINGS, WebviewUrl::App(url.into()))
        .title(tr("window.settings", "Tweakie Settings"))
        .initialization_script(crate::i18n::init_script())
        // Wide enough for the navigation rail beside one column of settings; narrower windows
        // collapse the rail to icons (settings.html's 620px breakpoint).
        .inner_size(720.0, 760.0)
        .min_inner_size(480.0, 520.0)
        .resizable(true)
        .center()
        .focused(true)
        .build();
    match built {
        Ok(w) => {
            let _ = w.set_focus();
            true
        }
        Err(e) => {
            eprintln!("tweakie: could not open Settings: {e}");
            false
        }
    }
}

/// Drops the waiting draft and closes any card the panel opened from it. A policy or proactive
/// change lets text captured under the old rules outlive them otherwise: the card is panel-local
/// once the tray takes the draft, so the lane alone cannot reach it.
pub(crate) fn revoke_draft(state: &App) {
    lock(&state.drafts).discard();
    sync_draft_item(state);
    if let Some(app) = state.handle.get() {
        let _ = app.emit("draft-revoked", ());
    }
}

/// Shows or hides the tray's draft item. It is enabled only while a draft is waiting; the label
/// never carries the text, because a system menu is not one of Tweakie's own excluded windows.
pub(crate) fn sync_draft_item(state: &App) {
    if let Some(item) = state.draft_item.get() {
        let live = lock(&state.drafts).live(SystemTime::now()).is_some();
        let _ = item.set_enabled(live);
    }
}

/// Whether a draft's stored workspace still passes the allowlist. The draft keeps the stable id
/// the call authorized, never the ring's display name, so this is the same key the worker used.
fn draft_workspace_allowed(workspace: Option<&str>, allows: impl Fn(&str) -> bool) -> bool {
    workspace.is_none_or(allows)
}

/// The tray's draft item: opens the waiting draft in the composer. A draft is taken only while
/// proactive still allows it; turning the switch off drops it before this can run.
fn open_draft(app: &AppHandle) {
    let state = app.state::<App>();
    if !lock(&state.gate).delivery_allowed() {
        revoke_draft(&state);
        return;
    }
    let draft = lock(&state.drafts).take(SystemTime::now());
    sync_draft_item(&state);
    let Some(draft) = draft else { return };
    // The policy may have changed since the draft was written: text captured from an app the
    // user has since revoked is not opened.
    if !draft_workspace_allowed(draft.workspace.as_deref(), |id| state.capture_allows(id)) {
        return;
    }
    // The draft is shown as its own card, not pasted into a new ask: it has no external effect,
    // so opening it captures nothing and spends no turn.
    show_panel_opened(app, None, Some(DraftCard::from(draft.draft)));
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let state = app.state::<App>();
    let ask_item = MenuItem::with_id(
        app,
        "ask",
        tr("tray.ask", "Ask Tweakie"),
        true,
        None::<&str>,
    )?;
    let record_item = CheckMenuItem::with_id(
        app,
        "record",
        tr("tray.record", "Record Recent Activity"),
        true,
        state.recording_wanted(),
        None::<&str>,
    )?;
    // #420: proactive looks need the recent-activity memory. Without recording the item is shown
    // disabled with the reason in its title, instead of silently doing nothing when clicked.
    let proactive_item = CheckMenuItem::with_id(
        app,
        "proactive",
        if state.recording_wanted() {
            tr("tray.proactive", "Proactive looks")
        } else {
            tr(
                "tray.proactive-needs-record",
                "Proactive looks (needs Recent Activity)",
            )
        },
        state.recording_wanted(),
        lock(&state.gate).rules().enabled,
        None::<&str>,
    )?;
    // A proactive draft waits here instead of interrupting; it is enabled only while one is
    // live, and the menu never shows its text.
    let draft_item = MenuItem::with_id(
        app,
        "draft",
        tr("tray.draft", "Open draft"),
        false,
        None::<&str>,
    )?;
    // The action e-stop and its explicit resume: one item whose title follows the gate.
    let actions_item = MenuItem::with_id(
        app,
        "actions",
        if state.guard.stopped() {
            tr("tray.actions-resume", "Resume actions")
        } else {
            tr("tray.actions-stop", "Stop actions")
        },
        true,
        None::<&str>,
    )?;
    let settings_item = MenuItem::with_id(
        app,
        "settings",
        tr("tray.settings", "Settings…"),
        true,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(
        app,
        "quit",
        tr("tray.quit", "Quit Tweakie"),
        true,
        None::<&str>,
    )?;
    let mut items: Vec<&dyn tauri::menu::IsMenuItem<Wry>> = vec![&ask_item];
    // Only where the driver can pause recording: elsewhere it would record nothing.
    if state.can_record() {
        items.push(&record_item);
        items.push(&proactive_item);
        items.push(&draft_item);
    }
    items.extend([
        &actions_item as &dyn tauri::menu::IsMenuItem<Wry>,
        &settings_item as &dyn tauri::menu::IsMenuItem<Wry>,
        &separator,
        &quit_item,
    ]);
    let menu = Menu::with_items(app, &items)?;
    let _ = state.action_item.set(actions_item);
    let _ = state.ask_item.set(ask_item);
    let _ = state.record_item.set(record_item);
    let _ = state.proactive_item.set(proactive_item);
    let _ = state.draft_item.set(draft_item);

    TrayIconBuilder::with_id(TRAY)
        .icon(tauri::image::Image::from_bytes(include_bytes!(
            "../icons/tray.png"
        ))?)
        .icon_as_template(true)
        .tooltip("Tweakie")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "ask" => ask(app.clone()),
            "record" => {
                let state = app.state::<App>();
                let (on, first) = {
                    let settings = lock(&state.settings);
                    (!settings.record_activity, !settings.record_notice_shown)
                };
                // The first time, open Settings instead and leave the switch to the user there:
                // they read the note on the macOS screen-access prompt before it appears.
                if cfg!(target_os = "macos")
                    && on
                    && first
                    && state.can_record()
                    && open_settings_at(app, "activity")
                {
                    state.sync_tray(app, false);
                    return;
                }
                if let Err(e) = state.set_recording(app, on) {
                    eprintln!("tweakie: {e}");
                }
            }
            "proactive" => {
                let state = app.state::<App>();
                if !state.recording_wanted() || lock(&state.gate).consent() != Consent::Granted {
                    // Recording is the precondition, and the first-run question is answered in
                    // Settings; the item is disabled in the first case, so this only covers a
                    // stale menu state. Either way, send the user where the answer lives, and
                    // undo the check the click just toggled: only an actual switch change may
                    // leave the tray saying on (#420 F2).
                    state.sync_tray(app, state.recording_wanted());
                    open_settings_at(app, "proactive");
                    return;
                }
                let on = !lock(&state.gate).rules().enabled;
                if let Err(e) = commands::set_proactive_switch(app, &state, on) {
                    eprintln!("tweakie: {e}");
                    state.sync_tray(app, state.recording_wanted());
                }
            }
            "actions" => {
                let state = app.state::<App>();
                // One item toggles: a stopped gate resumes, an open gate stops. Read the gate
                // once so the title and the toggle describe the same state even after a hand
                // edit changed the policy file.
                let live = state.guard.stopped();
                commands::refresh_action_item(&state, live);
                if let Err(note) = commands::set_actions_stopped(app, !live) {
                    eprintln!("tweakie: {note}");
                }
            }
            "draft" => open_draft(app),
            "settings" => {
                open_settings(app);
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;
    Ok(())
}

fn main() {
    let driver = current_driver();
    let recorder = Arc::new(Recorder::new(driver.clone()));
    let tails = Tails::new(driver.clone(), recorder.clone());
    let readers = build_readers(driver.clone());
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            commands::panel_state,
            commands::submit,
            commands::cancel,
            commands::confirm_action,
            commands::dismiss_action,
            commands::authorize_action,
            commands::set_action_estop,
            commands::revoke_action_grant,
            commands::export_look_timeline,
            commands::export_tool_calls,
            commands::choose_export_dir,
            commands::set_export_dir,
            commands::open_export_folder,
            commands::close_panel,
            commands::copy_draft,
            commands::new_conversation,
            commands::set_mode,
            commands::set_default_mode,
            commands::history,
            commands::resume,
            commands::clear_history,
            commands::delete_conversation,
            commands::resize_panel,
            commands::chatbox_activity,
            commands::open_settings_window,
            commands::settings_state,
            commands::set_agent,
            commands::save_model,
            commands::test_connection,
            commands::save_api_key,
            commands::claude_code_status,
            commands::set_hotkey,
            commands::set_language,
            commands::relaunch,
            commands::set_record_activity,
            commands::avatar_state,
            commands::bubble_state,
            commands::highlight_state,
            commands::companion_avatar_click,
            commands::companion_bubble_action,
            commands::companion_submit_analysis,
            commands::set_allowed_apps,
            commands::running_apps,
            commands::request_permission,
            commands::usage_state,
            commands::clear_usage,
            commands::preview_proactive_patch,
            commands::save_proactive_patch,
            commands::set_proactive_enabled,
            commands::grant_proactive_consent,
            commands::decline_proactive_consent,
            commands::ask_proactive_consent_again,
            commands::reload_rules,
            commands::save_usage_rules,
            commands::advanced_state,
            commands::save_advanced_patch,
            commands::open_rules_file,
            commands::set_remember_text,
            commands::set_text_span_settle,
        ])
        .setup(move |app| {
            // A tray app: no Dock icon or app switcher entry on macOS.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let paths = app.path();
            let config_dir = paths.app_config_dir()?;
            let settings_path = Settings::path(config_dir.clone());
            let rules_path = config_dir.join("rules.toml");
            // Settings first: the interface language is resolved before any string is built
            // (rules notes included), and it never changes again under this process.
            let mut settings = Settings::load(&settings_path);
            crate::i18n::init(settings.language);
            let (mut rules, rules_note) = crate::settings::load_rules(&config_dir);
            // A pre-#417 rules file's never-captured list used to win over an allow switch. The
            // migration strips it from the file, so turn those switches off before any capture
            // starts and say so on Access — not as a rejected rules file.
            let turned_off = crate::settings::migrate_legacy_denied_apps(&config_dir, &mut settings);
            let app_access_note = if turned_off.is_empty() {
                None
            } else {
                if let Err(error) = settings.save(&settings_path) {
                    eprintln!("tweakie: could not save the migrated allowlist: {error}");
                }
                Some(fill(
                    &tr(
                        "settings.access.app-access.migrated-denied-apps",
                        "Apps that were both allowed and never captured are now off: {apps}. Turn one back on here if you want it captured.",
                    ),
                    &[("apps", &turned_off.join(", "))],
                ))
            };
            // #420: a saved `enabled = true` with Recent Activity off describes a look that could
            // never run. Treat it as off and write the switch back, so the page cannot claim a
            // look is on and re-enabling recording later cannot resurrect it.
            let recording = settings.record_activity
                && !matches!(driver.capture_pause(), Err(DriverError::Unsupported { .. }));
            let auto_off = settings.proactive_auto_off;
            let mut clear_auto_off = false;
            if normalize_proactive_rules(&mut rules, recording, auto_off) {
                match crate::settings::save_rules(&rules_path, &rules) {
                    // The file now says off, so the remembered intent has been served.
                    Ok(()) => clear_auto_off = auto_off,
                    Err(error) => {
                        eprintln!(
                            "tweakie: could not save the normalized proactive switch: {error}"
                        );
                    }
                }
            } else {
                // The saved file already says off; the note must not linger and override an
                // explicit enable made after this launch (#420 F7).
                clear_auto_off = auto_off;
            }
            if clear_auto_off {
                settings.proactive_auto_off = false;
                if let Err(error) = settings.save(&settings_path) {
                    eprintln!("tweakie: could not clear the proactive auto-off note: {error}");
                }
            }
            // What Settings compares against to notice a hand edit between launches.
            let rules_mtime = std::fs::metadata(&rules_path)
                .and_then(|meta| meta.modified())
                .ok();
            // A saved `enabled = true` is the user's earlier yes to the first-run prompt: the
            // prompt is asked once per launch only when the file does not already say yes.
            let mut gate = ambient_rt::api::BubbleGate::new(rules.proactive.clone());
            if rules.proactive.enabled {
                gate.grant_consent();
            }
            let data_dir = paths.data_dir()?;
            let history_path = ConversationStore::default_path(&data_dir);
            // Hourly usage buckets live in their own domain so a restart cannot bypass an
            // hourly budget (ADR-0009). Only counts are written; details stay in memory. The
            // `[usage] persist` switch off keeps this run in memory only.
            let (mut ledger, ledger_issues) = if rules.usage.persist {
                // Apply the configured retention before the opening prune: a window above the
                // default must not lose buckets to it (F2).
                Ledger::open_with_retention(
                    UsageStore::default_path(&data_dir),
                    rules.usage.retain_days,
                )
            } else {
                (Ledger::memory(), Vec::new())
            };
            ledger.set_detail_keep(rules.usage.detail_keep);
            ledger.set_retain_days(rules.usage.retain_days);
            for issue in &ledger_issues {
                eprintln!("tweakie: usage ledger: {}", issue.message);
            }
            let media_base = data_dir.join("Tweakie");
            // Guard owns its persisted policy and audit (data ownership). A missing policy file
            // is the default-deny policy; an unreadable one fails closed and is reported in the
            // panel notes.
            let guard_base = media_base.join("guard");
            let (policy_store, guard_note) = PolicyStore::open(guard_base.join("policy.json"));
            let audit_log = AuditLog::open(guard_base.join("audit.jsonl"));
            let first_launch = settings.agent.is_none();
            // The text ring and the event window are the `[proactive]` table's numbers, not a
            // second copy in the Recorder: apply the loaded file at startup (spec §2.6, §5.1).
            recorder.set_text_ring(
                rules.proactive.text_span_keep,
                rules.proactive.text_span_tokens,
            );
            recorder.set_event_window(Duration::from_secs(rules.proactive.event_window_secs()));
            recorder.set_text_span_settle(rules.proactive.text_span_settle_secs);
            // Page-text memory is the Activity page's privacy switch (`settings.json`, default
            // on); screens and events record independently of it.
            recorder.set_text_ring_enabled(settings.remember_text);
            // The producer for the text ring (#384): reads the foreground page once it has been
            // still, into this process's Recorder. It checks the live switch and settle values
            // on every wait, so Settings needs no restart. The deny decision comes from the
            // driver's allowlist, which Settings owns: a copy taken here would go stale when the
            // list is edited.
            let text_sampler = TextSampler::new(driver.clone(), readers.clone(), recorder.clone())
                .spawn(Cancel::default());
            let companion = CompanionCoordinator::new();
            let displayed_avatar = companion.avatar_rect();
            app.manage(App {
                driver,
                settings_path,
                settings: Mutex::new(settings),
                rules: Mutex::new(rules),
                rules_note: Mutex::new(rules_note),
                app_access_note: Mutex::new(app_access_note),
                rules_path,
                rules_save: Mutex::new(()),
                rules_mtime: Mutex::new(rules_mtime),
                gate: Mutex::new(gate),
                provider: Mutex::new(None),
                judge: Mutex::new(proactive::JudgeStatus::from_provider(None)),
                drafts: Mutex::new(DraftLane::new()),
                proxy: Mutex::new(ProxySettings::default()),
                store: Mutex::new(ConversationStore::open(history_path)),
                session: Mutex::new(Session::with_ledger(ledger)),
                guard: Arc::new(Guard::new(
                    Arc::new(policy_store),
                    Arc::new(audit_log),
                )),
                action: Mutex::new(ActionState::default()),
                evidence_cache: Arc::new(EvidenceCache::new()),
                media: Arc::new(Mutex::new(MediaManager::new(media_base))),
                readers,
                reader_job: Mutex::new(None),
                task: Mutex::new(None),
                recorder,
                tails,
                post_tail: Mutex::new(None),
                return_tail_cancel: Mutex::new(None),
                hunt_cancel: Mutex::new(None),
                tool_cancel: Mutex::new(None),
                hunt_notes: Mutex::new(None),
                hunt_trace: Mutex::new(None),
                recorder_control: Mutex::new(()),
                policy_change: Mutex::new(()),
                hotkey_id: Mutex::new(None),
                hotkey_note: Mutex::new(None),
                estop_id: Mutex::new(None),
                guard_note: Mutex::new(guard_note.map(|issue| issue.message)),
                estop_note: Mutex::new(None),
                action_note: Mutex::new(None),
                action_item: OnceLock::new(),
                ask_item: OnceLock::new(),
                record_item: OnceLock::new(),
                proactive_item: OnceLock::new(),
                draft_item: OnceLock::new(),
                handle: OnceLock::new(),
                companion: Mutex::new(companion),
                chatbox_side: Mutex::new(None),
                chatbox_size: Mutex::new((PANEL_WIDTH, PANEL_COMPACT_HEIGHT)),
                displayed_avatar: Mutex::new(displayed_avatar),
                displayed_monitor: Mutex::new(None),
                _text_sampler: text_sampler,
                look_host: OnceLock::new(),
                tool_metrics: Arc::new(Mutex::new(ToolMetrics::new())),
                last_export: Mutex::new(None),
            });
            app.state::<App>().handle.set(app.handle().clone()).ok();

            let handle = app.handle();
            build_tray(handle)?;
            let state = handle.state::<App>();
            // Also installs the effective default mode for new conversations (ADR-0011).
            state.reload_provider();
            state.apply_allowed_apps();
            // Recording turned on before the note existed: show it once, since macOS repeats
            // its screen-access prompt.
            if cfg!(target_os = "macos")
                && state.recording_wanted()
                && !lock(&state.settings).record_notice_shown
                && open_settings_at(handle, "activity")
            {
                lock(&state.settings).record_notice_shown = true;
                let _ = state.save_settings();
            }
            state.apply_recording(handle);
            if let Some(note) = state.register_estop_hotkey(handle) {
                eprintln!("tweakie: {note}");
                *lock(&state.estop_note) = Some(note);
            }
            if let Some(note) = state.register_hotkey(handle) {
                eprintln!("tweakie: {note}");
            }
            // Create the panel and companion windows up front on the main thread so showing them
            // is immediate and non-activating styles apply before any `show()`.
            panel_window(handle)?;
            avatar_window(handle)?;
            bubble_window(handle)?;
            highlight_window(handle)?;
            // The one proactive schedule and diagnostics ring: the companion thread polls through
            // it and Settings exports it, so both read the same retained day.
            let look_host = Arc::new(Mutex::new(LookHost::new(&lock(&state.rules).proactive)));
            let _ = state.look_host.set(look_host);
            start_companion_loop(handle.clone());

            // Step 1 of the experience: connect an agent.
            if first_launch || lock(&state.provider).is_none() {
                open_settings(handle);
            }

            // Debug builds: open Settings even when a provider is ready, for UI checks.
            #[cfg(debug_assertions)]
            if std::env::var_os("TWEAKIE_OPEN_SETTINGS").is_some() {
                open_settings(handle);
            }

            // Debug builds: `TWEAKIE_SMOKE_DRAFT=1` opens a synthetic structured draft, for the
            // card and clipboard UI check. The text is fixed sample data and is never logged.
            #[cfg(debug_assertions)]
            if std::env::var_os("TWEAKIE_SMOKE_DRAFT").is_some() {
                let handle = handle.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    show_panel_opened(
                        &handle,
                        None,
                        Some(DraftCard {
                            body: "Thanks — Thursday at 10 works for me.".into(),
                            subject: "Re: planning".into(),
                            recipient: "Priya".into(),
                            context: "Answering the planning thread".into(),
                            source: "Mail · planning".into(),
                            commentary: "A short reply you can send.".into(),
                        }),
                    );
                });
            }

            // Debug builds: `TWEAKIE_SMOKE_QUESTION=...` opens the panel and types the question
            // into it, a scripted end-to-end check. The outcome is logged (commands::log_smoke).
            #[cfg(debug_assertions)]
            if let Ok(question) = std::env::var("TWEAKIE_SMOKE_QUESTION") {
                let handle = handle.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    ask(handle.clone());
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let _ = handle.emit_to(PANEL, "smoke-question", question);
                });
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Tweakie")
        .run(|_app, event| {
            // Closing Settings must not quit a tray app; only the Quit item does.
            if let RunEvent::ExitRequested {
                code: None, api, ..
            } = event
            {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn monitor(full: ScreenRect, phys: ScreenRect, scale: f64) -> MonitorInfo {
        MonitorInfo {
            full_rect: full,
            work_rect: full,
            phys_rect: phys,
            scale,
        }
    }

    #[test]
    fn a_focus_start_maps_onto_the_monotonic_clock() {
        let now_at = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        assert_eq!(
            focus_since_at(10_000, Some(7_500), now_at),
            Some(now_at - Duration::from_millis(2_500))
        );
        assert_eq!(focus_since_at(10_000, None, now_at), None);
        assert_eq!(
            focus_since_at(7_000, Some(7_500), now_at),
            None,
            "a backward wall clock is no signal, not a fresh focus"
        );
    }

    #[test]
    fn a_draft_rechecks_the_stable_id_it_was_written_for() {
        let allowlist = |id: &str| {
            common::app_key(id)
                == common::app_key(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe")
        };
        assert!(draft_workspace_allowed(
            Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            allowlist
        ));
        assert!(
            !draft_workspace_allowed(Some("Microsoft Edge"), allowlist),
            "the display name is not an allowlist key"
        );
        assert!(draft_workspace_allowed(None, allowlist));
    }

    #[test]
    fn a_hung_look_stops_holding_the_one_at_a_time_flag() {
        let now = std::time::Instant::now();
        assert!(look_within_in_flight(Some(now), now));
        assert!(look_within_in_flight(
            Some(now - MAX_IN_FLIGHT + Duration::from_secs(1)),
            now
        ));
        assert!(!look_within_in_flight(Some(now - MAX_IN_FLIGHT), now));
        assert!(!look_within_in_flight(None, now));
    }

    #[test]
    fn the_ask_window_is_the_event_window() {
        let default = rules::RuleSet::default();
        assert_eq!(attention_window(&default), Duration::from_secs(1_800));

        let longer = rules::RuleSet::from_toml("[proactive]\nlook-every-secs = 3600\n").unwrap();
        assert_eq!(
            attention_window(&longer),
            Duration::from_secs(5_400),
            "the read window follows the derived event retention, not a fixed 600 s"
        );
    }

    #[test]
    fn a_pointer_wake_cuts_the_loop_park_short() {
        let wake = Arc::new(PointerWake::new());
        wake.attach();
        let waker = {
            let wake = wake.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                wake.wake();
            })
        };
        let started = std::time::Instant::now();
        std::thread::park_timeout(Duration::from_secs(30));
        let slept = started.elapsed();
        waker.join().unwrap();
        assert!(slept < Duration::from_secs(5), "park slept {slept:?}");
    }

    #[test]
    fn pointer_wake_counts_deliveries() {
        let wake = PointerWake::new();
        assert_eq!(wake.delivered(), 0);
        wake.wake();
        wake.wake();
        assert_eq!(wake.delivered(), 2);
    }

    #[test]
    fn one_far_sample_without_a_wake_is_not_proof_of_a_dead_watch() {
        // A sample racing the wake it waited for, or a display rescale, moves the logical
        // cursor once; a single disagreement must not discard the far tier for good.
        let mut liveness = MotionLiveness::new(true);
        liveness.observe((10.0, 10.0), false, 0);
        liveness.observe((40.0, 10.0), false, 0);
        assert!(liveness.alive());
    }

    #[test]
    fn a_fast_interaction_iteration_does_not_accumulate_misses() {
        // Gliding/teleport iterations sleep 16 ms, faster than the drivers coalesce wakes to
        // 50 ms, so their samples must start no comparison rather than look like misses.
        let mut liveness = MotionLiveness::new(true);
        liveness.observe((10.0, 10.0), false, 0);
        liveness.observe((40.0, 10.0), false, 0);
        liveness.reset();
        liveness.observe((70.0, 10.0), false, 0);
        assert!(liveness.alive());
    }

    #[test]
    fn two_far_samples_that_moved_without_a_wake_prove_the_watch_dead() {
        let mut liveness = MotionLiveness::new(true);
        liveness.observe((10.0, 10.0), false, 0);
        // No wake and no movement: inconclusive, so still alive.
        liveness.observe((10.0, 10.0), false, 0);
        assert!(liveness.alive());
        // Two consecutive far sleeps with movement and no wake: the watch is gone.
        liveness.observe((40.0, 10.0), false, 0);
        liveness.observe((70.0, 10.0), false, 0);
        assert!(!liveness.alive());
    }

    #[test]
    fn a_far_tier_park_cut_short_by_a_wake_is_not_a_far_sample() {
        // A wake that arrives during the loop body leaves its unpark token set, so the next
        // far-tier park returns at once. Its sample must not be compared with the previous far
        // one: a move inside the drivers' 50 ms coalescing window would look like a missed wake.
        assert!(!far_sample_after(COMPANION_FAR_MS, 0));
        assert!(!far_sample_after(COMPANION_FAR_MS, 16));
        assert!(!far_sample_after(COMPANION_FAR_MS, 200));
        assert!(far_sample_after(COMPANION_FAR_MS, COMPANION_FAR_MS));
        assert!(far_sample_after(COMPANION_FAR_MS, COMPANION_FAR_MS + 3));
        assert!(
            !far_sample_after(COMPANION_NEAR_MS, COMPANION_NEAR_MS),
            "a near sleep is never a far sample however long it took"
        );
    }

    #[test]
    fn a_geometry_event_reads_the_window_list_once_the_throttle_allows() {
        // Nothing changed and no fallback due: no OS query.
        assert!(!geometry_due(10_000, 10_500, false, false, true));
        // A move arrives: one read, then the next wake inside the throttle waits...
        assert!(geometry_due(10_000, 10_500, true, false, true));
        assert!(!geometry_due(10_500, 10_550, true, false, true));
        // ...and the waiting wake is read once the floor passes, without another event.
        assert!(geometry_due(10_500, 10_600, true, false, true));
    }

    #[test]
    fn an_unexplained_empty_geometry_read_keeps_the_last_windows() {
        let mut empty_reads = 0;
        // The first empty read over a non-empty snapshot cannot be told apart from a denied
        // enumeration, so it keeps what the companion had.
        assert!(!keep_geometry_read(true, true, &mut empty_reads));
        // A second consecutive empty read is the desktop really being empty.
        assert!(keep_geometry_read(true, true, &mut empty_reads));
        // A non-empty read is always taken and restarts the streak.
        assert!(keep_geometry_read(false, true, &mut empty_reads));
        assert_eq!(empty_reads, 0);
        // With nothing cached there is nothing to protect.
        assert!(keep_geometry_read(true, false, &mut empty_reads));
    }

    #[test]
    fn a_lost_geometry_event_is_covered_by_the_fallback() {
        assert!(!geometry_due(10_000, 11_999, false, false, true));
        assert!(geometry_due(10_000, 12_000, false, false, true));
        // A wall clock corrected backwards must not freeze the read until it catches up: both
        // the fallback and the throttled branch read on the next iteration.
        assert!(geometry_due(10_000, 5_000, false, false, true));
        assert!(geometry_due(10_000, 9_950, true, false, true));
    }

    #[test]
    fn a_geometry_burst_unparks_the_loop_at_most_once_per_floor() {
        // The first wake always unparks (no unpark has happened yet), then the burst inside the
        // floor is carried by the dirty flag instead of running the whole loop body.
        assert!(unpark_allowed(0, 5_000));
        assert!(!unpark_allowed(5_000, 5_050));
        assert!(!unpark_allowed(5_000, 5_099));
        assert!(unpark_allowed(5_000, 5_100));
        // A wall clock corrected backwards must not stop wakes until it catches up again.
        assert!(unpark_allowed(5_000, 4_000));
    }

    #[test]
    fn a_gliding_geometry_read_keeps_its_wider_floor() {
        // A window drag during a walk does not rebuild the O(n²) occlusion scoring every 100 ms.
        assert!(!geometry_due(10_000, 10_300, true, true, true));
        assert!(geometry_due(10_000, 10_420, true, true, true));
        // The fallback still applies while gliding.
        assert!(geometry_due(10_000, 12_000, false, true, true));
    }

    #[test]
    fn the_first_geometry_view_is_read_at_once() {
        assert!(geometry_due(0, 0, false, false, false));
        assert!(geometry_due(0, 0, true, true, false));
    }

    #[test]
    fn a_wake_between_far_samples_keeps_the_watch_alive() {
        let mut liveness = MotionLiveness::new(true);
        liveness.observe((10.0, 10.0), false, 0);
        liveness.observe((40.0, 10.0), false, 3);
        assert!(liveness.alive());
    }

    #[test]
    fn a_near_sample_restarts_the_far_baseline() {
        let mut liveness = MotionLiveness::new(true);
        liveness.observe((10.0, 10.0), false, 0);
        // The pair on either side of a near sample must not be compared.
        liveness.observe((40.0, 10.0), true, 0);
        liveness.observe((70.0, 10.0), false, 0);
        assert!(
            liveness.alive(),
            "a near sample must reset the far baseline"
        );
    }

    #[test]
    fn a_missing_motion_watch_never_reaches_the_far_tier() {
        let mut liveness = MotionLiveness::new(false);
        liveness.observe((10.0, 10.0), false, 0);
        liveness.observe((10.0, 10.0), false, 0);
        assert!(!liveness.alive());
    }

    #[test]
    fn a_stationary_pointer_does_not_attend_a_card_that_moves_under_it() {
        // The first frame or a missing sample has no known pointer movement.
        assert_eq!(pointer_distance(None, Some((10.0, 10.0))), 0.0);
        assert_eq!(
            pointer_distance(Some((10.0, 10.0)), Some((10.0, 10.0))),
            0.0
        );
        assert!(pointer_distance(Some((10.0, 10.0)), Some((11.0, 10.0))) >= 1.0);
        assert!(pointer_distance(Some((10.0, 10.0)), Some((10.5, 10.0))) < 1.0);
        assert_eq!(pointer_distance(Some((10.0, 10.0)), None), 0.0);

        // The card sliding under a parked pointer is not attendance; once the pointer moved in,
        // resting there keeps it attended until it leaves. Sub-threshold steps accumulate, so a
        // slow entry still latches.
        assert!(!pointer_over_attends(true, false, false));
        assert!(pointer_over_attends(true, true, false));
        assert!(pointer_over_attends(true, false, true));
        assert!(!pointer_over_attends(false, true, true));
        let mut travel = 0.0;
        assert!(!hover_entry_moved(&mut travel, true, 0.4));
        assert!(!hover_entry_moved(&mut travel, true, 0.4));
        assert!(hover_entry_moved(&mut travel, true, 0.4));
        assert!(!hover_entry_moved(&mut travel, false, 0.4));
        assert_eq!(travel, 0.0);

        // Failed cursor reads hold the latch only for a bounded window.
        assert!(hover_survives_cursor_gap(true, 1_000, 1_249));
        assert!(!hover_survives_cursor_gap(true, 1_000, 1_250));
        assert!(!hover_survives_cursor_gap(false, 1_000, 1_001));
    }

    #[test]
    fn mixed_dpi_logical_rects_are_disambiguated_by_display_and_placement() {
        // A 1920-wide display at 100% and a 4K display at 150% to its right: the second's
        // logical rect starts at 1920 / 1.5 = 1280, overlapping the first's 1280..1920.
        let primary = monitor(
            rect(0.0, 0.0, 1920.0, 1080.0),
            rect(0.0, 0.0, 1920.0, 1080.0),
            1.0,
        );
        let hidpi = monitor(
            rect(1280.0, 0.0, 2560.0, 1440.0),
            rect(1920.0, 0.0, 3840.0, 2160.0),
            1.5,
        );
        let monitors = [primary, hidpi];

        // The driver's per-display bounds identify each display even where points overlap.
        assert_eq!(monitor_for_bounds(&monitors, primary.full_rect), Some(0));
        assert_eq!(monitor_for_bounds(&monitors, hidpi.full_rect), Some(1));

        // A point in the overlap is ambiguous; the monitor the cat was placed on wins.
        let cat = rect(1400.0, 200.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        assert_eq!(
            monitor_holding(&monitors, Some(hidpi), cat).map(|m| m.scale),
            Some(1.5)
        );
        assert_eq!(
            monitor_holding(&monitors, None, cat).map(|m| m.scale),
            Some(1.0)
        );

        // A cat that left the monitor it was placed on falls back to its new position.
        let moved = rect(100.0, 100.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        assert_eq!(
            monitor_holding(&monitors, Some(hidpi), moved).map(|m| m.scale),
            Some(1.0)
        );

        // A placement cached from a display that is no longer connected is not trusted, and a
        // spot on no connected display reports nothing so the caller can use the cursor's.
        let unplugged = monitor(
            rect(5000.0, 0.0, 1920.0, 1080.0),
            rect(7000.0, 0.0, 1920.0, 1080.0),
            1.0,
        );
        let on_hidpi = rect(1400.0, 200.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        assert_eq!(
            monitor_holding(&monitors, Some(unplugged), on_hidpi).map(|m| m.scale),
            Some(1.0)
        );
        let nowhere = rect(-500.0, -500.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        assert!(monitor_holding(&monitors, Some(unplugged), nowhere).is_none());
    }

    #[test]
    fn a_walk_crossing_mixed_dpi_moves_continuously_in_physical_pixels() {
        // The same 100% + 150% pair as above: the second display's logical rect starts at 1280.
        let primary = monitor(
            rect(0.0, 0.0, 1920.0, 1080.0),
            rect(0.0, 0.0, 1920.0, 1080.0),
            1.0,
        );
        let hidpi = monitor(
            rect(1280.0, 0.0, 2560.0, 1440.0),
            rect(1920.0, 0.0, 3840.0, 2160.0),
            1.5,
        );
        // From a logical point on the primary (physical 1800) into the overlap on the 4K display
        // (logical 1600 -> physical 1920 + (1600 - 1280) * 1.5 = 2400).
        let from = (1800.0, 500.0);
        let to = (1600.0, 500.0);
        let leg = WalkLeg {
            start: physical_point(&primary, from.0, from.1),
            end: physical_point(&hidpi, to.0, to.1),
            from,
            to,
        };
        assert_eq!(leg.start, (1800.0, 500.0));
        assert_eq!(leg.end, (2400.0, 750.0));

        // Sampling the 4K display with its own mapping at the boundary would jump from 1920 back
        // inside the primary; interpolating the leg never moves backwards.
        let mut previous = leg.physical_at(from).0;
        for step in 1..=20 {
            let t = f64::from(step) / 20.0;
            let pos = (from.0 + (to.0 - from.0) * t, from.1);
            let x = leg.physical_at(pos).0;
            assert!(
                x >= previous && x - previous <= 40.0,
                "physical x jumped from {previous} to {x} at step {step}"
            );
            previous = x;
        }
        assert_eq!(leg.physical_at(to), (2400.0, 750.0));
        // The drawn physical point maps back to the display's logical space, so hit-testing and
        // the chatbox anchor follow the drawn cat rather than the motion frame's raw point.
        assert_eq!(logical_point(&hidpi, 2400.0, 750.0), to);

        // A leg rebuilt mid-crossing starts its parameter space at the controller's last frame
        // position (1700) while its physical start is the drawn spot (logical 1400 on the 4K
        // display). Its first frame must continue from `start`, not snap to an end.
        let drawn = (1400.0, 500.0);
        let rebuilt = WalkLeg {
            start: physical_point(&hidpi, drawn.0, drawn.1),
            end: physical_point(&primary, 1600.0, 500.0),
            from: (1700.0, 500.0),
            to: (1600.0, 500.0),
        };
        assert_eq!(
            rebuilt.physical_at((1700.0, 500.0)),
            physical_point(&hidpi, drawn.0, drawn.1)
        );
        let first = rebuilt.physical_at((1690.0, 500.0));
        assert!(
            (first.0 - rebuilt.start.0).abs() > 0.0 && (first.0 - rebuilt.start.0).abs() < 60.0,
            "the first frame should continue from the drawn point, got {first:?}"
        );
    }

    #[test]
    fn a_proactive_switch_without_recording_is_normalized_off() {
        let mut set = rules::RuleSet::default();
        set.proactive.enabled = true;
        assert!(normalize_proactive_rules(&mut set, false, false));
        assert!(!set.proactive.enabled);
        assert!(
            !normalize_proactive_rules(&mut set, false, false),
            "an already-off switch is not a change"
        );
        set.proactive.enabled = true;
        assert!(
            !normalize_proactive_rules(&mut set, true, false),
            "recording keeps an explicit switch"
        );
        assert!(set.proactive.enabled);
    }

    #[test]
    fn a_remembered_auto_off_survives_recording_being_turned_back_on() {
        let mut set = rules::RuleSet::default();
        set.proactive.enabled = true;
        assert!(
            normalize_proactive_rules(&mut set, true, true),
            "a remembered auto-off wins even with recording on"
        );
        assert!(!set.proactive.enabled);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_activating_subclass_registers_with_valid_method_encodings() {
        use objc2::ClassType;
        use objc2_app_kit::NSWindow;

        let base = NSWindow::class();
        let sub = super::register_non_activating_subclass(c"TweakieNonActivatingWindowTest", base);
        assert_eq!(sub.superclass(), Some(base));
        assert_eq!(sub.instance_size(), base.instance_size());
    }
}
