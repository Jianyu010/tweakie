//! The proactive judge's model port and worker (context supply v2 §4.3, #403).
//!
//! `ambient_rt::LookHost` decides when a look is due and what it may show. This module supplies
//! the two things it cannot own: the one-shot agent the connected provider exposes, and the
//! worker that makes the blocking call off the companion loop. The model call is the only
//! blocking part of a look, so it runs on its own thread and the loop keeps drawing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ambient_rt::api::{
    AnalysisResult, Cancel, DEFAULT_INPUT_TOKENS, Delivered, DraftSource, GateDecision, Judge,
    JudgePrompt, Look, LookHost, LookStop, MIN_IDLE, PacketObservation, PacketSlice, PacketSource,
    Route, SliceKind, WorkPacket, WorkspaceIdentity, reservation_for_limits, route, spoken_line,
    workspace_kind,
};
use common::tokens::window_around;
use contracts::{
    AttentionEvent, AttentionEventKind, Budget, DocumentId, DraftPayload, Issue, OutputGrade,
    PrivacyPolicy, TargetAnchor, TargetHash, TargetVersion, TextBudget, UsageMode, Verdict,
    WorkspaceId,
};
use driver::{OsDriver, Permission, PermissionState, PermissionStatus, Platform};
use inference::api::{JudgeInput, StructuredAgent, judge as judge_call};
use model_call::api::AgentProvider;
use protocols::api::{
    LiveHandle, LiveTextBodyRead, LiveTextContentReader, ReaderApp, ReaderContext,
    WORD_WORKSPACE_ID, WordContentRead, WordContentReader, WordContentSlice, WordTarget,
    is_wps_writer,
};
use tauri::{AppHandle, Manager};

use crate::companion::BubbleOrigin;
use crate::{App, lock};

/// Whether the connected agent can answer a look, and why not when it cannot. The reason is
/// Settings' copy: the toggle says a look is on, so it must also say what stops it rather than
/// leave an old "not connected in this build" note.
#[derive(Clone)]
pub enum JudgeStatus {
    Ready(Arc<dyn StructuredAgent>),
    /// Why there is no one-shot agent, in the words Settings shows.
    Unavailable(String),
}

impl JudgeStatus {
    /// Takes the agent the provider already built for [`AgentProvider::ask`], so both modes use
    /// one connection: the same endpoint, key, model and proxy. A provider without a one-shot
    /// endpoint (a Claude Code subscription login) reports its reason instead.
    pub fn from_provider(provider: Option<&dyn AgentProvider>) -> Self {
        let Some(provider) = provider else {
            return Self::Unavailable(
                "No agent is connected. Choose one in Settings to enable proactive looks.".into(),
            );
        };
        match provider.structured() {
            Ok(agent) => Self::Ready(agent),
            Err(issue) => Self::Unavailable(issue.message),
        }
    }

    /// Whether a look could make its call now.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    /// Why a look cannot be answered, for Settings. `None` when it can.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready(_) => None,
            Self::Unavailable(reason) => Some(reason),
        }
    }
}

/// `inference::judge` behind the host's port, with the lane's budget.
struct InferenceJudge {
    agent: Arc<dyn StructuredAgent>,
    budget: Budget,
}

impl Judge for InferenceJudge {
    fn judge(&self, prompt: &JudgePrompt) -> Result<Verdict, Issue> {
        let input = JudgeInput {
            digest: &prompt.digest,
            said_recently: &prompt.said_recently,
        };
        judge_call(&*self.agent, &input, self.budget, Cancel::default())
    }

    fn model(&self) -> Option<String> {
        self.agent.model()
    }
}

/// Clears this look's slot in the one-look-at-a-time flag however the worker ends, including a
/// panic. The flag holds the running look's generation, so a worker that outlived the in-flight
/// window and reports late cannot clear a newer look's slot.
struct RunningFlag {
    running: Arc<AtomicU64>,
    generation: u64,
}

/// What the loop observed when the look became due, for the one bounded packet. Identity only:
/// no action kinds, element text, URL or selection (the interval summary carries what happened;
/// the live slice supplies content).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketInput {
    pub epoch: u64,
    pub app: Option<String>,
    pub title: Option<String>,
}

impl PacketInput {
    pub fn from_ring(events: &[AttentionEvent], epoch: u64) -> Self {
        let focus = events.iter().rev().find_map(|event| match &event.kind {
            AttentionEventKind::FocusChanged {
                app, window_title, ..
            } => Some((app.clone(), window_title.clone())),
            _ => None,
        });
        let (app, title) = focus.unwrap_or_default();
        Self { epoch, app, title }
    }
}

/// The live read behind one packet: the driver for the local live-text reader and the captured
/// front as the readers see it. The caller has already checked the app allowlist, capture pause
/// and policy revision, so a read here is only ever made for an allowed front.
pub struct PacketRead<'a> {
    pub driver: &'a Arc<dyn OsDriver>,
    pub context: &'a ReaderContext,
    pub body_tokens: TextBudget,
    pub include_selection: bool,
}

/// Whether the selection may be read: the ask path's privacy policy gates it. No configurable
/// `PrivacyPolicy` exists yet; the probe and ask readers use the default, so the look follows
/// the same policy here and the choice has one place to change.
fn include_selection() -> bool {
    PrivacyPolicy::default().include_selection
}

/// What one live read found: the selection and the body around it, each with the version of the
/// target it came from.
#[derive(Clone, Default)]
struct ContentRead {
    selection: Option<(PacketSlice, TargetVersion)>,
    body: Option<(PacketSlice, TargetVersion)>,
    /// The reader proved the body window covers the selection's raw range, so the selection
    /// would repeat text the body already carries.
    selection_in_body: bool,
}

impl ContentRead {
    fn is_empty(&self) -> bool {
        self.selection.is_none() && self.body.is_none()
    }
}

/// The packet for a due look: the interval summary, the identity and the live reader's selection
/// and body around it, read now through the bounded local readers. A failed read or an app with
/// no readable text contributes no slice: the packet says nothing it did not read.
pub fn build_packet(look: &Look, input: &PacketInput, read: &PacketRead<'_>) -> WorkPacket {
    let cancel = Cancel::default();
    let deadline = Instant::now() + Duration::from_secs(2);
    let content = read_content(read, deadline, &cancel);
    assemble_packet(look, input, content)
}

/// The packet from one already-read content pair: versions first (the selection's decides the
/// target, the body's stands in for a bare caret), then a selection the body repeats is dropped.
fn assemble_packet(look: &Look, input: &PacketInput, content: ContentRead) -> WorkPacket {
    let selection_version = content
        .selection
        .as_ref()
        .map(|(_, version)| version.clone());
    let body_version = content.body.as_ref().map(|(_, version)| version.clone());
    let target_version = packet_target_version(&selection_version, &body_version);
    let content = without_repeated_selection(content);
    WorkPacket {
        epoch: input.epoch,
        now: Some(look.at),
        workspace: WorkspaceIdentity {
            app: input.app.clone(),
            kind: input.app.as_deref().and_then(workspace_kind),
            title: input.title.clone(),
        },
        target_version,
        interval: look.prompt.digest.clone(),
        selection: content.selection.map(|(slice, _)| slice),
        body: content.body.map(|(slice, _)| slice),
        said_recently: look.prompt.said_recently.clone(),
    }
}

/// The selection reads once when the reader proved the body window covers its raw range: the
/// body is sliced around the selection anchor, so sending both would repeat the same text. The
/// check runs on raw ranges rather than masked text, because distinct secrets mask to the same
/// token. The selection's version still decides the packet's target.
fn without_repeated_selection(content: ContentRead) -> ContentRead {
    let repeated = content.selection.is_some() && content.selection_in_body;
    ContentRead {
        selection: if repeated { None } else { content.selection },
        body: content.body,
        selection_in_body: false,
    }
}

/// Reads the packet's content from local readers only: Word and WPS Writer over COM, else the
/// live-text reader through UI Automation / Accessibility for any other allowed app. There is no
/// fetch chain, web request or file read here. A password field focus, an Accessibility permission
/// reported as denied, an empty selection or a failed read contributes nothing.
fn read_content(read: &PacketRead<'_>, deadline: Instant, cancel: &Cancel) -> ContentRead {
    // The COM readers are Windows-only; on another platform the front is read through the
    // live-text reader below.
    if read.context.platform == Platform::Windows {
        let word = word_content(&WordContentReader::new(), read, deadline, cancel);
        match word {
            Some(content) if !content.is_empty() => return content,
            // The front is a Word window served over COM: a Word dialog exposed as a text
            // pattern is not the document the look was about, so it is not read through the
            // live-text channel.
            Some(_) => return ContentRead::default(),
            None => {}
        }
        if is_wps_writer(read.context)
            && let Some(content) =
                word_content(&WordContentReader::wps_writer(), read, deadline, cancel)
            && !content.is_empty()
        {
            return content;
        }
    }
    if accessibility_denied(&**read.driver) {
        return ContentRead::default();
    }
    read_live_text(read, deadline, cancel)
}

/// Reads the selection and the paragraph window through one Word/WPS COM reader. `None` when the
/// front is not the app that channel serves; `Some` with an empty read when it is but nothing
/// could be read.
fn word_content(
    reader: &WordContentReader,
    read: &PacketRead<'_>,
    deadline: Instant,
    cancel: &Cancel,
) -> Option<ContentRead> {
    let context = read.context;
    let selection_result = if read.include_selection {
        Some(reader.read(
            context,
            Some(WordTarget::Selection),
            None,
            None,
            Some(deadline),
            cancel,
        ))
    } else {
        None
    };
    // `NotWord` is answered before any live call, so a selection read that says so means the
    // front is not this channel; without a selection read the window read is the one that does.
    if matches!(selection_result, Some(Ok(WordContentRead::NotWord))) {
        return None;
    }
    let window_result = reader.read(
        context,
        Some(WordTarget::ParagraphWindow),
        None,
        None,
        Some(deadline),
        cancel,
    );
    if selection_result.is_none() && matches!(window_result, Ok(WordContentRead::NotWord)) {
        return None;
    }
    let selection = match selection_result {
        Some(Ok(WordContentRead::Slice(slice))) if !slice.text.trim().is_empty() => Some(slice),
        _ => None,
    };
    let window = match window_result {
        Ok(WordContentRead::Slice(slice)) if !slice.text.trim().is_empty() => Some(slice),
        _ => None,
    };
    Some(word_content_from_slices(
        selection,
        window,
        read.body_tokens,
    ))
}

fn word_content_from_slices(
    selection: Option<WordContentSlice>,
    window: Option<WordContentSlice>,
    body_tokens: TextBudget,
) -> ContentRead {
    // Only a whole selection slice names one document range; a truncated slice's range covers
    // just the prefix it shows, so it is never dropped as repeated.
    let selection_range = selection
        .as_ref()
        .filter(|slice| slice.next.is_none())
        .map(|slice| (slice.chunk_start, slice.chunk_end));
    let selection = selection.map(|slice| {
        let version = version_of(&slice);
        let mut packet_slice =
            PacketSlice::new(SliceKind::Selection, PacketSource::Com, slice.text);
        packet_slice.hash = Some(slice.hash);
        packet_slice.truncated = slice.next.is_some();
        (packet_slice, version)
    });
    let mut selection_in_body = false;
    let body = window.map(|slice| {
        let version = version_of(&slice);
        let chars: Vec<char> = slice.text.chars().collect();
        // The reader reports the caret's character offset in the masked window; without it the
        // window midpoint is the only estimate left.
        let anchor = slice
            .anchor
            .map(|anchor| anchor as usize)
            .unwrap_or(chars.len() / 2)
            .min(chars.len());
        let (start, end) = window_around(&chars, anchor, body_tokens.tokens());
        if let Some((from, to)) = selection_range {
            let covered_start = slice.chunk_start + utf16_units(&chars[..start]);
            let covered_end = slice.chunk_start + utf16_units(&chars[..end]);
            selection_in_body = from >= covered_start && to <= covered_end;
        }
        let text: String = chars[start..end].iter().collect();
        let mut packet_slice = PacketSlice::new(SliceKind::Body, PacketSource::Com, text);
        packet_slice.hash = Some(slice.hash);
        // The reader caps one slice and names the rest through `next`; a packet window cut by
        // the body budget says so too instead of letting the cut pass as the whole body.
        packet_slice.truncated = slice.next.is_some() || start > 0 || end < chars.len();
        (packet_slice, version)
    });
    ContentRead {
        selection,
        body,
        selection_in_body,
    }
}

/// The UTF-16 units `chars` occupy, matching Word's document coordinates.
fn utf16_units(chars: &[char]) -> u32 {
    chars
        .iter()
        .map(|ch| ch.len_utf16() as u32)
        .fold(0, u32::saturating_add)
}

fn read_live_text(read: &PacketRead<'_>, deadline: Instant, cancel: &Cancel) -> ContentRead {
    let reader = LiveTextContentReader::new(Arc::clone(read.driver));
    match reader.read_body(
        read.context,
        read.body_tokens,
        read.include_selection,
        Some(deadline),
        cancel,
    ) {
        Ok(Some(found)) => live_content(*found),
        _ => ContentRead::default(),
    }
}

fn live_content(found: LiveTextBodyRead) -> ContentRead {
    let LiveTextBodyRead {
        channel,
        document,
        selection,
        body,
        selection_in_body,
    } = found;
    let workspace_id = WorkspaceId(channel.workspace_id().into());
    let document_id = DocumentId(document.id);
    let version = |hash: &str, anchor: String| TargetVersion {
        workspace_id: workspace_id.clone(),
        document_id: document_id.clone(),
        target_anchor: TargetAnchor(anchor),
        target_hash: TargetHash(hash.to_owned()),
    };
    let selection = selection.map(|slice| {
        let version = version(&slice.hash, format!("selection:{}", slice.chunk_start));
        let mut packet_slice = PacketSlice::new(SliceKind::Selection, PacketSource::Ax, slice.text);
        packet_slice.hash = Some(slice.hash);
        packet_slice.truncated = slice.truncated;
        (packet_slice, version)
    });
    let body = body.map(|slice| {
        let version = version(&slice.hash, format!("body:{}", slice.chunk_start));
        let mut packet_slice = PacketSlice::new(SliceKind::Body, PacketSource::Ax, slice.text);
        packet_slice.hash = Some(slice.hash);
        packet_slice.truncated = slice.truncated;
        (packet_slice, version)
    });
    ContentRead {
        selection,
        body,
        selection_in_body,
    }
}

/// Whether the OS reports Accessibility denied: the live-text reader reads through the
/// accessibility tree, so it is skipped then, matching the ask path's permission gate.
fn accessibility_denied(driver: &dyn OsDriver) -> bool {
    permission_is_denied(&driver.permissions(), Permission::Accessibility)
}

fn permission_is_denied(statuses: &[PermissionStatus], permission: Permission) -> bool {
    statuses
        .iter()
        .any(|status| status.permission == permission && status.state == PermissionState::Denied)
}

/// The captured front as the readers see it: the identity the front re-check authorized, with a
/// live handle bound to its process and window.
fn reader_context(front: Option<&driver::FocusedApp>, driver: &dyn OsDriver) -> ReaderContext {
    let Some(front) = front else {
        return ReaderContext::default();
    };
    ReaderContext {
        app: Some(ReaderApp {
            id: front.id.clone(),
            name: front.name.clone(),
            pid: front.pid,
            window_title: front.window_title.clone(),
        }),
        live: LiveHandle::capture(driver, front),
        platform: driver.platform(),
        ..ReaderContext::default()
    }
}

fn version_of(slice: &WordContentSlice) -> TargetVersion {
    TargetVersion {
        workspace_id: WorkspaceId(WORD_WORKSPACE_ID.into()),
        document_id: DocumentId(slice.document.id.clone()),
        target_anchor: TargetAnchor(format!("{}:{}", slice.target.as_str(), slice.chunk_start)),
        target_hash: TargetHash(slice.hash.clone()),
    }
}

/// The version a packet names: the selection's, else the body's. Build and settle share this
/// rule, so the settle-time re-read compares against the target the packet used.
fn packet_target_version(
    selection: &Option<TargetVersion>,
    body: &Option<TargetVersion>,
) -> Option<TargetVersion> {
    selection.clone().or_else(|| body.clone())
}

/// The version of the same target `build_packet` chose, for the settle-time check: the
/// selection's, or the body's when there is no selection (a bare caret). `None` when neither can
/// be read: a packet that named a version is then withheld as moved rather than shown against an
/// unverified target.
fn current_target_version(read: &PacketRead<'_>) -> Option<TargetVersion> {
    let cancel = Cancel::default();
    let deadline = Instant::now() + Duration::from_secs(1);
    let content = read_content(read, deadline, &cancel);
    let selection_version = content.selection.map(|(_, version)| version);
    let body_version = content.body.map(|(_, version)| version);
    packet_target_version(&selection_version, &body_version)
}

/// The judge call's time budget: the table's limit, but never past the packet's deadline. A look
/// answers about what the user was looking at; a call that outlives that has nothing to deliver.
fn call_time(configured_secs: u64, remaining: Duration) -> Duration {
    Duration::from_secs(configured_secs.max(1)).min(remaining)
}

impl Drop for RunningFlag {
    fn drop(&mut self) {
        let _ =
            self.running
                .compare_exchange(self.generation, 0, Ordering::Release, Ordering::Acquire);
    }
}

/// Whether the capture policy and pause state are still the ones the ring was copied under.
/// Settings publishes a change and starts a provider under `policy_change`; taking the same lock
/// orders this check with it, so a revocation that already landed cannot be crossed. A stopped
/// recorder holds capture.
fn capture_unchanged(state: &App, policy_revision: u64) -> bool {
    let _change = lock(&state.policy_change);
    capture_unchanged_locked(state, policy_revision)
}

/// [`capture_unchanged`] with `policy_change` already held: the check and the text-keeping action
/// it guards happen in one critical section, so a revocation cannot land between them.
fn capture_unchanged_locked(state: &App, policy_revision: u64) -> bool {
    state.driver.capture_policy_revision() == policy_revision && !state.recorder.capture_paused()
}

/// Whether the frontmost app is one the policy allows right now. The loop checked the geometry
/// snapshot's front at poll time; a blocking call gives the user time to switch away, and a
/// bubble over a private or unidentified app would speak about what they left. Tweakie's own
/// windows are never a look target, as the recorder excludes them.
fn front_allowed(state: &App) -> bool {
    front_app(state).is_some_and(|id| state.capture_allows(&id))
}

/// The frontmost app, when it is not Tweakie itself.
fn focused_app(state: &App) -> Option<driver::FocusedApp> {
    common::counters::os_query();
    match state.driver.focused_app() {
        Ok(front) if front.pid != Some(std::process::id()) => Some(front),
        _ => None,
    }
}

/// The frontmost app's id or name, when it is not Tweakie itself.
fn front_app(state: &App) -> Option<String> {
    focused_app(state).and_then(|front| front.id.or(front.name))
}

/// Whether `front` is `app`, in either the id or the display name. The ring and the live driver
/// can name the same app differently (an executable path vs a display name, case, separators),
/// so both sides are compared as their file name without `.exe`.
fn front_is(front: &driver::FocusedApp, app: &str) -> bool {
    fn key(value: &str) -> String {
        let lower = value.trim().to_lowercase();
        let file = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
        file.strip_suffix(".exe").unwrap_or(file).to_owned()
    }
    let wanted = key(app);
    !wanted.is_empty()
        && (front
            .name
            .as_deref()
            .is_some_and(|name| key(name) == wanted)
            || front.id.as_deref().is_some_and(|id| key(id) == wanted))
}

/// The live front's stable id, when it is still the app the ring copied and the policy allows it.
/// The ring records a display name, while the driver and the allowlist key an app by its stable
/// id; authorizing the ring's name would refuse any app whose display name and executable differ.
/// The returned id is also what a tray draft keeps, so opening it later re-checks the same
/// identity.
fn authorized_front(
    front: Option<&driver::FocusedApp>,
    ring_app: Option<&str>,
    allows: impl Fn(&str) -> bool,
) -> Option<String> {
    let front = front?;
    if ring_app.is_some_and(|app| !front_is(front, app)) {
        return None;
    }
    let id = front.id.clone().or_else(|| front.name.clone())?;
    allows(&id).then_some(id)
}

/// Makes the blocking judge call for `look` on a worker, places the line it returned, and settles
/// with whether the bubble actually appeared. `policy_revision` is the capture policy the ring
/// was copied under; the worker re-checks it (and the pause state) before sending and again
/// before showing. `running` is set by the caller to `generation` before this is called; the
/// worker clears that slot, and only that slot, when it ends.
pub fn spawn_look(
    app: &AppHandle,
    host: Arc<Mutex<LookHost>>,
    look: Look,
    policy_revision: u64,
    generation: u64,
    running: Arc<AtomicU64>,
    packet: PacketInput,
) {
    let handle = app.clone();
    let flag = Arc::clone(&running);
    let look_at = look.at;
    // Kept outside the worker so a failed spawn can still release the host's in-flight mark.
    let unstarted_host = Arc::clone(&host);
    let spawned = std::thread::Builder::new()
        .name("proactive-judge".into())
        .spawn(move || {
            let _running = RunningFlag {
                running: flag,
                generation,
            };
            let state = handle.state::<App>();
            let mut look = look;
            // The loop checks this before polling; a Settings change between the two is the only
            // way to get here without one, and then no call was made, so nothing is charged.
            let agent = match lock(&state.judge).clone() {
                JudgeStatus::Ready(agent) => agent,
                JudgeStatus::Unavailable(reason) => {
                    eprintln!("tweakie: proactive look skipped: {reason}");
                    lock(&host).stop_look(look_at, LookStop::JudgeUnavailable);
                    return;
                }
            };
            // The lane's budget is the decision table's (`[budgets]`), read per call so a rule
            // save applies to the next look. The call may not outlive the packet it reads: an
            // answer that arrives after the look's deadline describes a page the user has left.
            let budgets = lock(&state.rules).budgets.clone();
            // The packet's deadline bounds the call: an answer that arrives after it describes
            // a page the user has left, and no call is made for a packet already expired.
            let remaining = look
                .deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            if remaining.is_zero() {
                eprintln!("tweakie: proactive look skipped: the packet expired before the call");
                lock(&host).stop_look(look_at, LookStop::PacketExpired);
                return;
            }
            let output_limit = budgets.oneshot_model_max_tokens.max(1);
            // The ring was valid when the loop copied it, but the worker may have waited behind
            // another look. A lock, Secure Input, a revocation, a stopped recorder or a switch to
            // an excluded app in that gap means the prompt's interval is gone: skip without a
            // call, so nothing is spent. The loop's `allowed` came from a geometry snapshot that
            // can be seconds old; this is the call-time front. It must also still be the app the
            // ring copied, or the live slice would describe a workspace the user has left. The
            // allowlist is checked against the live stable id: the ring's display name is not an
            // allowlist key and only says which app the interval was about.
            let focused = focused_app(&state);
            let front_id = authorized_front(focused.as_ref(), packet.app.as_deref(), |id| {
                state.capture_allows(id)
            });
            let Some(front_id) = front_id.filter(|_| capture_unchanged(&state, policy_revision))
            else {
                eprintln!(
                    "tweakie: proactive look skipped: capture or front changed before the call"
                );
                lock(&host).stop_look(look_at, LookStop::FrontChanged);
                return;
            };
            // Reserve the declared input budget plus the output ceiling before the packet is
            // built: an hour that cannot afford the look must not read the user's document.
            let proactive_rules = lock(&state.rules).proactive.clone();
            let cap = u64::try_from(proactive_rules.max_tokens_per_hour).unwrap_or(u64::MAX);
            let needed = reservation_for_limits(DEFAULT_INPUT_TOKENS, output_limit);
            let reserved = {
                let mut session = lock(&state.session);
                session
                    .ledger_mut()
                    .try_reserve(SystemTime::now(), UsageMode::Proactive, needed, cap)
            };
            let Some(reservation) = reserved else {
                eprintln!(
                    "tweakie: proactive look skipped: the hour could not reserve {needed} tokens"
                );
                // The due poll already recorded the hour's budget; this is the stop that
                // followed it, not a second poll.
                lock(&host).stop_look(look_at, LookStop::OverBudget);
                return;
            };
            // The packet is built here, after the front re-check, so the slices describe what
            // is in front now rather than what the ring copied. It is fitted to the default
            // input budget; a packet that cannot fit is not sent at all, and its reservation is
            // released.
            let context = reader_context(focused.as_ref(), &*state.driver);
            let read = PacketRead {
                driver: &state.driver,
                context: &context,
                body_tokens: proactive_rules.body_tokens,
                include_selection: include_selection(),
            };
            let built = build_packet(&look, &packet, &read);
            let rendered = built.render_for(output_limit);
            if rendered.over_budget {
                eprintln!("tweakie: proactive look skipped: the packet did not fit its budget");
                lock(&state.session)
                    .ledger_mut()
                    .release_reservation(reservation);
                lock(&host).stop_look(look_at, LookStop::PacketOverBudget);
                return;
            }
            let recorded = {
                let mut host = lock(&host);
                host.note_packet(
                    look_at,
                    SystemTime::now(),
                    PacketObservation {
                        chars: rendered.chars,
                        tokens: rendered.tokens,
                        reserved: rendered.reservation,
                        nodes: u64::try_from(rendered.nodes).unwrap_or(u64::MAX),
                        hash: rendered.hash,
                        truncated: rendered.truncated,
                    },
                )
            };
            // Size, hash and version only; the packet's text never reaches a log. A stale worker's
            // packet belongs to no tracked check, so its line would only mislead.
            if recorded {
                eprintln!(
                    "tweakie: proactive packet: {} chars, ~{} tokens, reserved {}, nodes {}, hash {:016x}, target {:?}",
                    rendered.chars,
                    rendered.tokens,
                    rendered.reservation,
                    rendered.nodes,
                    rendered.hash,
                    built.target_version.as_ref().map(|version| (
                        version.target_anchor.0.as_str(),
                        version.target_hash.0.as_str()
                    )),
                );
            }
            look.prompt.digest = rendered.text;
            // The said-recently lines travel in the packet text now; the separate prompt field
            // is cleared so the model is told once and the usage estimate counts them once.
            look.prompt.said_recently.clear();
            look.input_chars = rendered.chars;
            look.target_version = built.target_version.clone();
            look.reservation = Some(reservation);
            // The call's budget is clamped to the packet's remaining lifetime now, after the
            // packet was built: building it is live read work, and a budget computed before
            // that could let the call outlive the data it reads.
            let remaining = look
                .deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            if remaining.is_zero() {
                eprintln!("tweakie: proactive look skipped: the packet expired before the call");
                lock(&state.session)
                    .ledger_mut()
                    .release_reservation(reservation);
                lock(&host).stop_look(look_at, LookStop::PacketExpired);
                return;
            }
            let budget = Budget {
                time: Some(call_time(budgets.oneshot_model_time_secs, remaining)),
                tokens: Some(output_limit),
                ..Budget::default()
            };
            let judge = InferenceJudge { agent, budget };
            let started = Instant::now();
            let result = judge.judge(&look.prompt);
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let model = judge.model();
            // Deliver exactly one of the three outcomes. A bubble needs the look's epoch, an
            // allowed front, an idle user and an open bubble gate; a text the user cannot see
            // now is kept in the tray anchored to the workspace it was about, never shown over
            // the new app. A judge draft goes to the tray directly and never becomes a bubble.
            // Privacy is re-checked here because the blocking call gave the user time to lock
            // the screen, revoke an app or turn proactive off.
            //
            // The target's version is read before the placement decision and before the
            // settlement instant and epoch are taken: an answer about a selection the user has
            // since changed must not be shown at all, and a focus switch while the read ran is
            // caught by the epoch below rather than crossing the placement check with a stale
            // one. The re-read is a live read through the same readers, so it only runs for a
            // verdict that will deliver text and only while the capture and the front still
            // allow it: after a revocation, a lock or a switch away nothing may be read.
            let channel = result.as_ref().ok().map_or(Route::Silent, route);
            let delivers = match channel {
                Route::Silent => false,
                Route::Bubble => result.as_ref().ok().and_then(spoken_line).is_some(),
                Route::Draft => result
                    .as_ref()
                    .ok()
                    .is_some_and(|verdict| !verdict.draft.is_empty()),
            };
            let current_version = match (delivers, look.target_version.is_some()) {
                (true, true)
                    if !look.expired(SystemTime::now())
                        && capture_unchanged(&state, policy_revision)
                        && front_allowed(&state) =>
                {
                    current_target_version(&read)
                }
                _ => None,
            };
            // One instant and one epoch serve the placement decision, the expiry check and the
            // settlement: a switch during placement cannot unsay a bubble already on screen, and
            // a line placed just before the deadline is not recorded Expired by a later clock.
            let at = SystemTime::now();
            let epoch = lock(&state.companion).attention_epoch();
            let moved = ambient_rt::api::target_moved(
                look.target_version.as_ref(),
                current_version.as_ref(),
            );
            let may_text = capture_unchanged(&state, policy_revision)
                && lock(&state.gate).delivery_allowed()
                && !look.expired(at);
            let idle = state.driver.idle_time().ok().flatten();
            let idle_ok = idle.is_none_or(|idle| idle >= MIN_IDLE);
            let mut delivery = Delivered::None;
            match channel {
                Route::Silent => {}
                Route::Bubble => {
                    let line = result
                        .as_ref()
                        .ok()
                        .and_then(spoken_line)
                        .unwrap_or_default();
                    // A question submitted during the call keeps the ask as the user's priority,
                    // so the remark waits; the session lock alone is taken before the gate.
                    let may_speak = may_text
                        && epoch == look.epoch
                        && front_allowed(&state)
                        && idle_ok
                        && !lock(&state.session).is_busy()
                        && lock(&state.gate).allow(at, &look.topic) == GateDecision::Allow
                        && !moved;
                    if may_speak {
                        let scene = lock(&state.companion).active_scene();
                        let mut bubble = AnalysisResult::of(&scene, OutputGrade::Bubble);
                        bubble.text = Some(line.clone());
                        let placed = crate::submit_companion_analysis(
                            &handle,
                            bubble,
                            None,
                            BubbleOrigin::Proactive,
                        );
                        if placed {
                            // The epoch or the capture policy may have moved between the
                            // decision and the surface taking the bubble. A remark about the
                            // workspace the user left is removed at once and may still reach
                            // the tray; one captured under a policy since revoked is removed
                            // and its text dropped. The companion lock is released before
                            // `capture_unchanged` takes `policy_change`, as the allowlist save
                            // holds them in the opposite order.
                            let current = lock(&state.companion).attention_epoch();
                            let still_current =
                                current == look.epoch && capture_unchanged(&state, policy_revision);
                            if still_current {
                                delivery = Delivered::Bubble;
                            } else {
                                lock(&state.companion)
                                    .discard_bubble(BubbleOrigin::Proactive, &line);
                            }
                        } else {
                            // The coordinator can still hold a bubble whose window failed to
                            // show. Drop it so a later tick cannot display a remark already
                            // settled as silent, and its TTL cannot expire as an ignore the
                            // user never caused. A different (newer) bubble is left alone.
                            lock(&state.companion).discard_bubble(BubbleOrigin::Proactive, &line);
                        }
                    }
                    if delivery == Delivered::None {
                        // Text may wait in the tray only while the policy that allowed capturing
                        // it is still in force; the check and the offer share `policy_change`,
                        // so a revocation either lands before this (dropping the text) or after
                        // (discarding the draft). An epoch change alone still falls through.
                        let kept = {
                            let _change = lock(&state.policy_change);
                            capture_unchanged_locked(&state, policy_revision)
                                && !look.expired(at)
                                && lock(&state.gate).delivery_allowed()
                                && !moved
                                && lock(&state.drafts).offer(
                                    at,
                                    look.epoch,
                                    &look.topic,
                                    Some(front_id.clone()),
                                    DraftPayload {
                                        body: line.clone(),
                                        ..DraftPayload::default()
                                    },
                                    DraftSource::Degraded,
                                )
                        };
                        if kept {
                            delivery = Delivered::Tray;
                        }
                    }
                }
                Route::Draft => {
                    // A draft is only about the workspace it was written for: a switch or a
                    // changed target before delivery makes it stale, and it is dropped rather
                    // than kept. It is kept only while the capture policy that allowed the look
                    // and the proactive switch are still as the decision saw them; the check and
                    // the offer share `policy_change`.
                    let draft = result
                        .as_ref()
                        .ok()
                        .map(|verdict| verdict.draft.clone())
                        .unwrap_or_default();
                    let kept = {
                        let _change = lock(&state.policy_change);
                        capture_unchanged_locked(&state, policy_revision)
                            && !look.expired(at)
                            && lock(&state.gate).delivery_allowed()
                            && epoch == look.epoch
                            && !moved
                            && lock(&state.drafts).offer(
                                at,
                                look.epoch,
                                &look.topic,
                                Some(front_id.clone()),
                                draft,
                                DraftSource::Routed,
                            )
                    };
                    if kept {
                        delivery = Delivered::Tray;
                    }
                }
            }
            // The tray item never carries the text: a system menu is not a Tweakie window.
            match delivery {
                Delivered::Tray => {
                    eprintln!(
                        "tweakie: proactive draft kept in the tray ({} chars)",
                        result
                            .as_ref()
                            .ok()
                            .map(|verdict| verdict.draft.body.trim().chars().count()
                                .max(verdict.line.trim().chars().count()))
                            .unwrap_or(0)
                    );
                    crate::sync_draft_item(&state);
                }
                Delivered::Bubble | Delivered::None => {}
            }
            let outcome = {
                // Lock order is host → session → gate, as the loop's poll holds them.
                let mut host = lock(&host);
                let mut session = lock(&state.session);
                let mut gate = lock(&state.gate);
                host.settle(
                    &look,
                    ambient_rt::api::Settlement {
                        result,
                        model,
                        latency_ms,
                        ledger: session.ledger_mut(),
                        gate: &mut gate,
                        at,
                        epoch,
                        target_version: current_version,
                        reservation: look.reservation,
                        delivery,
                    },
                )
            };
            if let Some(issue) = &outcome.issue {
                // Counts only: an issue names no prompt or page.
                eprintln!("tweakie: proactive look failed: {}", issue.message);
            }
        });
    if let Err(error) = spawned {
        let _ = running.compare_exchange(generation, 0, Ordering::Release, Ordering::Acquire);
        lock(&unstarted_host).stop_look(look_at, LookStop::WorkerFailed);
        eprintln!("tweakie: could not start the proactive judge: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use inference::api::Inference;
    use protocols::api::{LiveTextBodySlice, LiveTextChannel, LiveTextDocument};

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn look() -> Look {
        Look {
            at: at(0),
            topic: "topic".into(),
            prompt: JudgePrompt {
                digest: "the interval summary".into(),
                said_recently: Vec::new(),
            },
            input_chars: 20,
            epoch: 3,
            target_version: None,
            reservation: None,
            deadline: at(30),
        }
    }

    #[test]
    fn the_front_is_recognised_across_id_and_name_forms() {
        let front = driver::FocusedApp {
            name: Some("Word".into()),
            id: Some(r"C:\Program Files\Microsoft Office\WINWORD.EXE".into()),
            ..driver::FocusedApp::default()
        };
        assert!(front_is(&front, "WINWORD.EXE"));
        assert!(front_is(&front, "winword.exe"));
        assert!(front_is(&front, "Word"));
        assert!(!front_is(&front, "notepad.exe"));
        assert!(!front_is(&front, ""));
    }

    fn front(name: Option<&str>, id: Option<&str>) -> driver::FocusedApp {
        driver::FocusedApp {
            name: name.map(str::to_owned),
            id: id.map(str::to_owned),
            ..driver::FocusedApp::default()
        }
    }

    #[test]
    fn a_display_name_ring_app_is_authorized_by_the_live_stable_id() {
        let edge = front(
            Some("Microsoft Edge"),
            Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        );
        let allowlist = |id: &str| {
            common::app_key(id)
                == common::app_key(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe")
        };
        assert_eq!(
            authorized_front(Some(&edge), Some("Microsoft Edge"), allowlist),
            edge.id.clone(),
            "the ring's display name is not an allowlist key; the live stable id is"
        );
    }

    #[test]
    fn a_live_front_that_is_not_the_ring_app_is_refused() {
        let notepad = front(Some("Notepad"), Some(r"C:\Windows\System32\notepad.exe"));
        assert_eq!(
            authorized_front(Some(&notepad), Some("WINWORD.EXE"), |_| true),
            None
        );
    }

    #[test]
    fn a_revoked_live_front_is_refused() {
        let word = front(
            Some("Word"),
            Some(r"C:\Program Files\Microsoft Office\WINWORD.EXE"),
        );
        assert_eq!(authorized_front(Some(&word), Some("Word"), |_| false), None);
    }

    #[test]
    fn a_name_only_front_still_authorizes_through_its_name() {
        let notepad = front(Some("Notepad"), None);
        assert_eq!(
            authorized_front(Some(&notepad), Some("Notepad"), |id| id == "Notepad"),
            Some("Notepad".into())
        );
    }

    #[test]
    fn a_packet_input_names_only_the_identity_from_the_ring() {
        let events = vec![
            AttentionEvent {
                at: at(0),
                kind: AttentionEventKind::FocusChanged {
                    display: Some(1),
                    display_since: None,
                    app: Some("notepad.exe".into()),
                    window_title: Some("Untitled - Notepad".into()),
                },
            },
            AttentionEvent {
                at: at(5),
                kind: AttentionEventKind::Click {
                    display: 1,
                    x: 0.5,
                    y: 0.5,
                    element: Some("Delete account button".into()),
                },
            },
            AttentionEvent {
                at: at(9),
                kind: AttentionEventKind::Scroll { display: 1 },
            },
        ];
        let input = PacketInput::from_ring(&events, 3);
        assert_eq!(input.epoch, 3);
        assert_eq!(input.app.as_deref(), Some("notepad.exe"));
        assert_eq!(input.title.as_deref(), Some("Untitled - Notepad"));
        let packet = assemble_packet(&look(), &input, ContentRead::default());
        let rendered = packet.render();
        assert!(
            !rendered.text.contains("account"),
            "no element text travels"
        );
        assert!(!rendered.text.contains("click"), "no action kinds travel");
    }

    #[test]
    fn the_packet_version_prefers_the_selection_and_falls_back_to_the_body() {
        let selection = TargetVersion {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("doc".into()),
            target_anchor: TargetAnchor("selection:0".into()),
            target_hash: TargetHash("sha1:sel".into()),
        };
        let body = TargetVersion {
            target_anchor: TargetAnchor("body:0".into()),
            target_hash: TargetHash("sha1:body".into()),
            ..selection.clone()
        };
        assert_eq!(
            packet_target_version(&Some(selection.clone()), &Some(body.clone())),
            Some(selection.clone())
        );
        assert_eq!(
            packet_target_version(&None, &Some(body.clone())),
            Some(body),
            "a bare caret is judged against the body"
        );
        assert_eq!(packet_target_version(&None, &None), None);
    }

    #[test]
    fn an_empty_read_contributes_no_slice_and_no_version() {
        let input = PacketInput {
            epoch: 3,
            app: Some("notepad.exe".into()),
            title: Some("Untitled - Notepad".into()),
        };
        let packet = assemble_packet(&look(), &input, ContentRead::default());
        assert!(packet.selection.is_none());
        assert!(packet.body.is_none());
        assert!(packet.target_version.is_none());
        assert_eq!(packet.workspace.kind, None);
        let rendered = packet.render();
        assert!(!rendered.over_budget);
        assert!(rendered.text.contains("the interval summary"));
    }

    fn version(anchor: &str, hash: &str) -> TargetVersion {
        TargetVersion {
            workspace_id: WorkspaceId("live".into()),
            document_id: DocumentId("live:doc".into()),
            target_anchor: TargetAnchor(anchor.into()),
            target_hash: TargetHash(hash.into()),
        }
    }

    fn slice(kind: SliceKind, source: PacketSource, text: &str) -> PacketSlice {
        PacketSlice::new(kind, source, text)
    }

    #[test]
    fn a_selection_the_body_already_carries_travels_once_and_still_sets_the_target() {
        let selection = version("selection:0", "sha1:sel");
        let body = version("body:0", "sha1:body");
        let content = ContentRead {
            selection: Some((
                slice(SliceKind::Selection, PacketSource::Ax, "selected words"),
                selection.clone(),
            )),
            body: Some((
                slice(
                    SliceKind::Body,
                    PacketSource::Ax,
                    "Before selected words after",
                ),
                body,
            )),
            selection_in_body: true,
        };
        let input = PacketInput {
            epoch: 3,
            app: Some("notepad.exe".into()),
            title: Some("Notes - Notepad".into()),
        };
        let packet = assemble_packet(&look(), &input, content);
        assert!(packet.selection.is_none());
        assert!(packet.body.is_some());
        assert_eq!(packet.target_version, Some(selection));
        let rendered = packet.render();
        assert_eq!(rendered.text.matches("selected words").count(), 1);
        assert!(!rendered.text.contains("selection-ax"));
        assert!(rendered.text.contains("body-ax"));
    }

    #[test]
    fn a_selection_the_body_does_not_carry_travels_beside_it() {
        let selection = version("selection:0", "sha1:sel");
        let body = version("body:0", "sha1:body");
        let content = ContentRead {
            selection: Some((
                slice(SliceKind::Selection, PacketSource::Com, "selected words"),
                selection.clone(),
            )),
            body: Some((
                slice(SliceKind::Body, PacketSource::Com, "other text"),
                body,
            )),
            selection_in_body: false,
        };
        let input = PacketInput {
            epoch: 3,
            app: Some("WINWORD.EXE".into()),
            title: Some("Report.docx - Word".into()),
        };
        let packet = assemble_packet(&look(), &input, content);
        assert!(packet.selection.is_some());
        assert!(packet.body.is_some());
        assert_eq!(packet.target_version, Some(selection));
        let rendered = packet.render();
        assert!(rendered.text.contains("selection-com"));
        assert!(rendered.text.contains("body-com"));
    }

    #[test]
    fn a_live_read_versions_its_slices_under_the_channel_workspace() {
        let body_slice = LiveTextBodySlice {
            text: "the body window".into(),
            redacted: false,
            hash: "sha1:body".into(),
            truncated: true,
            chunk_start: 10,
            chunk_end: 25,
        };
        let selection_slice = LiveTextBodySlice {
            text: "selected".into(),
            redacted: false,
            hash: "sha1:sel".into(),
            truncated: false,
            chunk_start: 0,
            chunk_end: 8,
        };
        let content = live_content(LiveTextBodyRead {
            channel: LiveTextChannel::Generic,
            document: LiveTextDocument {
                id: "live:doc".into(),
                label: Some("Notes - Notepad".into()),
            },
            selection: Some(selection_slice),
            body: Some(body_slice),
            selection_in_body: false,
        });
        let (selection_slice, selection_version) = content.selection.expect("selection");
        assert_eq!(selection_slice.kind, SliceKind::Selection);
        assert_eq!(selection_slice.source, PacketSource::Ax);
        assert_eq!(selection_version.workspace_id.0, "live");
        assert_eq!(selection_version.document_id.0, "live:doc");
        assert_eq!(selection_version.target_anchor.0, "selection:0");
        assert_eq!(selection_version.target_hash.0, "sha1:sel");
        let (body_slice, body_version) = content.body.expect("body");
        assert_eq!(body_slice.kind, SliceKind::Body);
        assert_eq!(body_slice.source, PacketSource::Ax);
        assert!(body_slice.truncated);
        assert_eq!(body_slice.hash.as_deref(), Some("sha1:body"));
        assert_eq!(body_version.target_anchor.0, "body:10");
        assert_eq!(body_version.target_hash.0, "sha1:body");
    }

    #[test]
    fn a_browser_live_read_keeps_the_web_workspace() {
        let content = live_content(LiveTextBodyRead {
            channel: LiveTextChannel::Web,
            document: LiveTextDocument {
                id: "web:doc".into(),
                label: None,
            },
            selection: None,
            body: Some(LiveTextBodySlice {
                text: "page body".into(),
                redacted: false,
                hash: "sha1:body".into(),
                truncated: false,
                chunk_start: 0,
                chunk_end: 9,
            }),
            selection_in_body: false,
        });
        let (_, body_version) = content.body.expect("body");
        assert_eq!(body_version.workspace_id.0, "web");
        assert_eq!(body_version.document_id.0, "web:doc");
        assert_eq!(body_version.target_anchor.0, "body:0");
        assert_eq!(body_version.target_hash.0, "sha1:body");
    }

    #[test]
    fn a_denied_accessibility_permission_is_off() {
        let status = |permission, state| driver::PermissionStatus { permission, state };
        assert!(permission_is_denied(
            &[status(Permission::Accessibility, PermissionState::Denied)],
            Permission::Accessibility
        ));
        assert!(!permission_is_denied(
            &[
                status(Permission::Accessibility, PermissionState::Granted),
                status(Permission::Accessibility, PermissionState::Unknown),
                status(Permission::ScreenCapture, PermissionState::Denied),
            ],
            Permission::Accessibility
        ));
        assert!(!permission_is_denied(&[], Permission::Accessibility));
    }

    #[test]
    fn a_call_never_outlives_the_packet_deadline() {
        assert_eq!(
            call_time(60, Duration::from_secs(30)),
            Duration::from_secs(30),
            "the 30-second packet deadline wins over a longer configured limit"
        );
        assert_eq!(
            call_time(10, Duration::from_secs(30)),
            Duration::from_secs(10),
            "a shorter configured limit still applies"
        );
        assert_eq!(
            call_time(0, Duration::from_secs(30)),
            Duration::from_secs(1),
            "a zero limit is one second, never an unbounded call"
        );
    }

    #[test]
    fn no_agent_is_a_reported_reason() {
        let status = JudgeStatus::from_provider(None);
        assert!(!status.is_ready());
        let reason = status.reason();
        assert!(
            reason.is_some_and(|reason| reason.contains("No agent")),
            "{reason:?}"
        );
    }

    #[test]
    fn a_ready_agent_names_no_reason() {
        let status = JudgeStatus::Ready(Arc::new(Inference::default()));
        assert!(status.is_ready());
        assert_eq!(status.reason(), None);
    }

    #[test]
    fn a_stale_worker_does_not_clear_a_newer_run() {
        let running = Arc::new(AtomicU64::new(2));
        drop(RunningFlag {
            running: Arc::clone(&running),
            generation: 1,
        });
        assert_eq!(
            running.load(Ordering::Acquire),
            2,
            "the recovered look still holds its slot"
        );
        drop(RunningFlag {
            running: Arc::clone(&running),
            generation: 2,
        });
        assert_eq!(running.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_redacted_selection_the_body_does_not_cover_travels_beside_it() {
        let content = ContentRead {
            selection: Some((
                slice(SliceKind::Selection, PacketSource::Ax, "[redacted token]"),
                version("selection:0", "sha1:sel"),
            )),
            body: Some((
                slice(
                    SliceKind::Body,
                    PacketSource::Ax,
                    "other [redacted token] text",
                ),
                version("body:0", "sha1:body"),
            )),
            selection_in_body: false,
        };
        let input = PacketInput {
            epoch: 3,
            app: Some("notepad.exe".into()),
            title: None,
        };
        let packet = assemble_packet(&look(), &input, content);
        assert!(
            packet.selection.is_some(),
            "the body carries another secret"
        );
        let rendered = packet.render();
        assert!(rendered.text.contains("selection-ax"));
        assert!(rendered.text.contains("body-ax"));
    }

    fn word_slice(
        target: WordTarget,
        text: &str,
        chunk_start: u32,
        chunk_end: u32,
        anchor: Option<u32>,
        next: Option<u32>,
    ) -> WordContentSlice {
        WordContentSlice {
            document: protocols::api::WordDocument {
                id: "word:doc".into(),
                display_name: Some("Report.docx".into()),
                saved: Some(true),
            },
            target,
            start: 100,
            end: 500,
            chunk_start,
            chunk_end,
            text: text.into(),
            redacted: false,
            hash: "sha1:word".into(),
            editable: true,
            protected: false,
            read_only: false,
            next,
            anchor,
        }
    }

    #[test]
    fn a_word_body_window_centres_on_the_reported_caret() {
        let window = word_slice(
            WordTarget::ParagraphWindow,
            "0123456789",
            100,
            110,
            Some(5),
            None,
        );
        let content = word_content_from_slices(None, Some(window), TextBudget::from_tokens(2));
        let (body, _) = content.body.expect("body");
        assert_eq!(body.text, "12345678");
        assert!(body.truncated);
        assert!(!content.selection_in_body);
    }

    #[test]
    fn a_word_selection_inside_the_body_window_travels_once() {
        let selection = word_slice(WordTarget::Selection, "234", 102, 105, None, None);
        let window = word_slice(
            WordTarget::ParagraphWindow,
            "0123456789",
            100,
            110,
            Some(5),
            None,
        );
        let content =
            word_content_from_slices(Some(selection), Some(window), TextBudget::from_tokens(10));
        assert!(content.selection_in_body);
        let input = PacketInput {
            epoch: 3,
            app: Some("WINWORD.EXE".into()),
            title: None,
        };
        let packet = assemble_packet(&look(), &input, content);
        assert!(packet.selection.is_none());
        assert!(packet.body.is_some());
        assert_eq!(
            packet.target_version.expect("version").target_anchor.0,
            "selection:102"
        );
    }

    #[test]
    fn a_word_selection_outside_the_body_window_travels_beside_it() {
        let selection = word_slice(WordTarget::Selection, "01", 100, 102, None, None);
        let window = word_slice(
            WordTarget::ParagraphWindow,
            "0123456789",
            100,
            110,
            Some(5),
            None,
        );
        let content =
            word_content_from_slices(Some(selection), Some(window), TextBudget::from_tokens(2));
        assert!(!content.selection_in_body);
        assert!(content.selection.is_some());
    }

    #[test]
    fn a_truncated_word_selection_is_never_dropped_as_repeated() {
        let selection = word_slice(WordTarget::Selection, "234", 102, 105, None, Some(105));
        let window = word_slice(
            WordTarget::ParagraphWindow,
            "0123456789",
            100,
            110,
            Some(5),
            None,
        );
        let content =
            word_content_from_slices(Some(selection), Some(window), TextBudget::from_tokens(10));
        assert!(!content.selection_in_body);
        let rendered_packet = assemble_packet(
            &look(),
            &PacketInput {
                epoch: 3,
                app: Some("WINWORD.EXE".into()),
                title: None,
            },
            content,
        );
        assert!(rendered_packet.selection.is_some());
    }
}
