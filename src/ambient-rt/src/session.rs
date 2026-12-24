//! The ask panel's model: one conversation about the screen captured when the panel opened.
//! Port of `AskModel` in `AskPanel.swift`, without any UI so it can be tested.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use contracts::{
    AttentionClip, AttentionTail, ContextBundle, ContextPacket, ContextPayload, ContextSummary,
    DEFAULT_TEXT_FLOOR, Evidence, ImageConsent, ImagePart, Issue, ModelMode, TailKind, UsageMode,
    UsageOutcome, UsageRecord, UsageTrigger,
};
use media_manager::api::{Conversation, ConversationTurn};
use model_call::api::{AgentOutput, AskRequest};
use serde::Serialize;

use crate::diff::DiffBaseline;
use crate::harness::desktop::DesktopBinding;
use crate::ledger::Ledger;

#[derive(Debug)]
pub struct Session {
    context: ContextPacket,
    /// The rolling buffer's clip taken before any Tweakie UI appeared, for the hunt's Attention
    /// step (#4, slice D). Empty when the recorder was off or the app had none. Shared, because
    /// it can hold the recorder's frames (up to ~15 MB) and a submit must not copy them.
    clip: Arc<AttentionClip>,
    /// The assembled payload the status line reads (spec §3.1). The packet stays for the
    /// request and history; the payload is what the model will see, including the reader body
    /// that arrives after the panel is open. `None` before S3-5 assembles one (and for a
    /// conversation created without a capture).
    payload: Option<ContextPayload>,
    /// The look's captured image as the panel assembled it. The payload's copy can be cleared by
    /// a policy decision while the look is open; this one lets a later submit that sends the
    /// screen put the same image (a `MediaRef`, never pixels) back into the mirror.
    look_image: Option<ImagePart>,
    /// Whether the final request kept an image, tracked apart from `payload.image`: a media-store
    /// refusal leaves no `MediaRef` while the packet's screenshot can still be sent.
    image_kept: bool,
    /// The look's reader read kept in memory for this conversation's follow-ups. The history
    /// stores no reader body, so a replay cannot restore it; cancel, resume, a new conversation
    /// and a dialogue policy change drop it.
    retained_read: Option<RetainedRead>,
    /// Reader issue messages merged into `payload.sensors.capture_issues`, so clearing the
    /// reader mirror also removes its notes even before the first submit retained a read.
    reader_notes: Vec<String>,
    /// Bumped whenever `clear_retained_read` drops the read during an ask-policy change, so an
    /// in-flight submit cannot keep the old-policy read after the change.
    read_epoch: u64,
    /// What the user did right after asking, once the tail settles. It is not part of the packet:
    /// it becomes `ContextBundle::return_tail` of this turn's request (#4, slice D).
    return_tail: Option<AttentionTail>,
    conversation: Conversation,
    /// The answer mode a new conversation starts with, from Settings. `None` conversations
    /// (legacy rows) still replay as `SingleTurn`; this never rewrites an existing choice.
    default_mode: ModelMode,
    /// The app and window this conversation's capture bound to, for P5's read-only desktop
    /// tools. `None` after a resume or when the capture was refused; the tools then refuse too.
    desktop: Option<DesktopBinding>,
    /// The previous finished turn's description and the facts the next turn's diff compares,
    /// kept in memory only: a new conversation or a resume clears it (#4, slice F).
    baseline: Option<DiffBaseline>,
    /// The question being answered (or that failed), shown below the finished turns.
    pending: Option<String>,
    answer: String,
    status: Option<String>,
    error: Option<String>,
    busy: bool,
    /// A past conversation shown for reading only, never replayed to a provider (#177 F8).
    read_only: bool,
    /// Bumped whenever a run starts or is abandoned, so late output from it is dropped.
    run: u64,
    /// Bumped whenever the conversation is replaced (new, resumed, policy reset), so the panel
    /// can drop per-conversation view state without the backend emitting a separate event.
    conversation_epoch: u64,
    /// Model-call usage: the persisted hourly buckets plus this run's detail ring (ADR-0009).
    ledger: Ledger,
    /// When the run started, then the moment of the last usage charge. Each record's latency
    /// is the interval since the previous charge, so round two is not reported as instant.
    /// `None` between runs.
    last_charge: Option<Instant>,
    /// The provider name for the next usage output. Set by the app before sending, because the
    /// session does not own provider configuration.
    usage_model: Option<String>,
    /// What the next request sends: images and visible-text characters. Counts only, set by the
    /// app when it has the assembled request.
    usage_facts: (u64, u64),
    /// The rounds of this run that already charged the ledger. `AgentRun` dedupes a repeated
    /// usage report within a round; this is the second guard and the only ledger writer, so a
    /// replayed round never bills twice (#432). A provider error that reported no usage occupies
    /// its own round, so a later round's error is still counted.
    usage_charged_rounds: HashSet<u32>,
    /// Whether the round in flight streamed visible text, and whether it ended in a tool call.
    /// The ledger's outcome is per call, so a tool-only round is recorded as `Tool`, not as the
    /// model choosing to stay quiet (#546).
    round_spoke: bool,
    round_tool: bool,
    /// The round `round_spoke`/`round_tool` describe; `note_round` resets them for a new round.
    round_noted: Option<u32>,
    /// This run's rounds, tool calls and tokens for the panel's cost line. Counts only, never
    /// content. Reset when a new run starts; a finished or failed run's counts stay visible
    /// until then, so the user can see what the answer cost (P3 §6).
    run_usage: Option<RunUsage>,
}

impl Default for Session {
    fn default() -> Self {
        Self::with_ledger(Ledger::memory())
    }
}

/// The look's reader evidence, kept in memory only for follow-ups in the same conversation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RetainedRead {
    pub evidence: Vec<Evidence>,
    pub issues: Vec<Issue>,
}

/// Everything the panel shows. Sent whole on every change; answers are small.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PanelState {
    pub chip: String,
    /// Sanitized facts for the status capsule and its details. Display-only: the request still
    /// uses the packet's own description and never reads this value.
    pub context: ContextSummary,
    pub notes: Vec<String>,
    pub turns: Vec<TurnView>,
    pub pending: Option<String>,
    pub answer: String,
    pub status: Option<String>,
    pub error: Option<String>,
    pub busy: bool,
    /// A past conversation shown for reading only; the panel must not offer to send to it.
    pub read_only: bool,
    /// Whether the configured provider can receive the captured screenshot. Display only: the
    /// page uses it to avoid claiming an attachment a text-only model never gets.
    pub vision: bool,
    /// Whether the look's reader is still working, so the panel can say `reading…` instead of
    /// an empty body. Display only; the app fills it, since the reader job is not the session's.
    pub reading: bool,
    /// The most recent charged call and this hour's totals, when the ledger has any. Display
    /// only: the page shows what one real call cost.
    pub usage: Option<UsageSummary>,
    /// The effective mode of this conversation: the user's stored choice, or `SingleTurn` for
    /// a conversation that never chose. Display and submission both read it.
    pub mode: ModelMode,
    /// Whether the configured provider can run Tweakie's tool loop (`ToolSupport::TweakieTools`).
    /// A capability, not a permission. The session does not own provider configuration, so the
    /// app fills this like `vision`.
    pub agent_loop_available: bool,
    /// Why the loop is unavailable, for display beside a disabled control. The app fills it.
    pub agent_loop_reason: Option<String>,
    /// This run's rounds, tool calls and tokens, when a run has started. Counts only.
    pub run_usage: Option<RunUsage>,
    /// The action card: a pending confirmation or the last action's ticket-free outcome. The
    /// app fills it; the session does not own the action policy.
    pub action: Option<ActionView>,
    /// Whether the action e-stop is set, from the runtime flag or the persisted policy. The
    /// panel shows the stopped state and offers the explicit resume on this. The app fills it.
    pub actions_stopped: bool,
    /// The saved image-consent policy, display only: the panel's per-question screenshot control
    /// explains what "auto" does under it. The request still re-reads rules at submit.
    pub image_consent: ImageConsent,
    /// The saved text floor in estimated tokens, display only, for the same hint.
    pub text_floor_tokens: usize,
    /// Changes whenever the conversation is replaced, so the page can drop per-conversation
    /// view state (the one-shot screenshot choice) even when no panel-open event follows.
    pub conversation_epoch: u64,
}

/// One action as the panel's card shows it. It names the app, the verb and a structural target
/// summary — never page text or arguments — and carries the ticket only while it is pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionView {
    pub app: String,
    pub verb: String,
    /// A structural summary, e.g. `snapshot s-1, node uia-rt:1.2`; never node text.
    pub target: String,
    /// A batch's steps in preview order; empty for one action.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ActionStepView>,
    pub mode: String,
    /// Present while the action waits for the user's yes; the UI hands it back to `confirm`.
    pub ticket: Option<String>,
    /// Present while no grant covers the action; the card offers a session or always
    /// authorization instead of Confirm.
    pub needs_authorization: bool,
    /// Whether the policy always confirms this verb. Such a card is shown as one confirmation
    /// (with no standing "always" choice), not as an authorization followed by a second card.
    pub irreversible: bool,
    /// The bounded budget an authorization would carry, for the card's note.
    pub grant_budget: Option<GrantBudgetView>,
    /// The last click on this card asked to make the authorization permanent, but the verb is
    /// irreversible now, so the standing choice is refused. The card says so and disables it;
    /// the session choice remains.
    pub always_refused: bool,
    pub outcome: Option<ActionOutcomeView>,
}

/// One step of the batch preview: the verb and its structural target, never arguments or text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionStepView {
    pub verb: String,
    pub target: String,
}

/// The bounds an authorization carries, in the card's display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantBudgetView {
    pub per_session: u32,
    pub per_hour: u32,
}

/// What the last confirmed or dismissed action did, for display only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum ActionOutcomeView {
    Done {
        rung: String,
        dispatched: bool,
        verified: bool,
    },
    NeedsConfirmation,
    /// Pending authorization; the card shows the grant buttons rather than Confirm.
    NeedsAuthorization,
    NotDone {
        kind: String,
        message: String,
    },
    Dismissed,
}

/// The cost of one ask: how many rounds, how many tool calls, and the tokens they reported.
/// Counts only — no question, title, URL or tool result content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunUsage {
    pub rounds: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// The panel's one-line usage facts: the last call's tokens and the current hour's totals.
/// Counts only, never content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    /// The last call that spoke or stayed silent. `None` when the detail ring is empty (after a
    /// restart) or the latest call failed, so the panel never shows a failed call as 0 in/0 out.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// The current hour's persisted totals, shown even when no call happened in this process.
    pub hour_calls: u64,
    pub hour_tokens: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnView {
    pub question: String,
    pub answer: String,
    pub tool_calls: u32,
}

/// A payload copy of a tail. The payload is metadata-only, so its copy never carries frames
/// (#385, #406).
fn events_only(mut tail: AttentionTail) -> AttentionTail {
    tail.frames.clear();
    tail
}

impl Session {
    /// A session backed by `ledger`. The app passes a persisted ledger; tests use
    /// [`Ledger::memory`] through [`Default`].
    pub fn with_ledger(ledger: Ledger) -> Self {
        Self {
            context: ContextPacket::default(),
            clip: Arc::new(AttentionClip::default()),
            payload: None,
            look_image: None,
            image_kept: false,
            retained_read: None,
            reader_notes: Vec::new(),
            read_epoch: 0,
            return_tail: None,
            conversation: Conversation::default(),
            default_mode: ModelMode::SingleTurn,
            desktop: None,
            baseline: None,
            pending: None,
            answer: String::new(),
            status: None,
            error: None,
            busy: false,
            read_only: false,
            run: 0,
            conversation_epoch: 0,
            ledger,
            last_charge: None,
            usage_model: None,
            usage_facts: (0, 0),
            usage_charged_rounds: HashSet::new(),
            round_spoke: false,
            round_tool: false,
            round_noted: None,
            run_usage: None,
        }
    }

    /// The usage ledger, for the app's Settings surface and periodic checkpoint tick.
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// The usage ledger, so the app can clear it or checkpoint it.
    pub fn ledger_mut(&mut self) -> &mut Ledger {
        &mut self.ledger
    }

    /// Records the app and window the pre-panel capture bound to. Cleared whenever the
    /// conversation is replaced or resumed; only a fresh capture sets it again.
    pub fn set_desktop_binding(&mut self, binding: Option<DesktopBinding>) {
        self.desktop = binding;
    }

    /// The capture binding the P5 desktop tools may read. `None` means they must refuse.
    pub fn desktop_binding(&self) -> Option<&DesktopBinding> {
        self.desktop.as_ref()
    }

    /// Names the provider and records what the live request sends, for its usage record: image
    /// count and visible-text characters. A length, never the text. Counts only.
    ///
    /// The run check happens under the same lock as the write, so a run abandoned between
    /// `request` and this call cannot overwrite the next run's provider or facts. Returns
    /// whether the facts were recorded.
    pub fn set_usage_context(
        &mut self,
        run: u64,
        model: impl Into<String>,
        images: u64,
        body_chars: u64,
    ) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        self.usage_model = Some(model.into());
        self.usage_facts = (images, body_chars);
        true
    }

    /// Opens a new conversation about `context`.
    pub fn reset(&mut self, context: ContextPacket) {
        self.reset_with_clip(context, AttentionClip::default());
    }

    /// Opens a new conversation about `context`, keeping the clip the hunt's Attention step reads.
    pub fn reset_with_clip(&mut self, context: ContextPacket, clip: AttentionClip) {
        // Abandon a running turn before installing the new look: `cancel` drops the old look's
        // tails, and running it after the assignments would clear the new look's post tail
        // instead (#406 F8).
        self.cancel();
        self.context = context;
        self.clip = Arc::new(clip);
        self.payload = None;
        self.look_image = None;
        self.image_kept = false;
        self.reader_notes.clear();
        self.new_conversation();
    }

    /// Opens a new conversation with the payload assembled from the same capture. The status
    /// line reads the payload; the request still reads the packet (S3-5a).
    pub fn reset_with_payload(
        &mut self,
        context: ContextPacket,
        clip: AttentionClip,
        payload: ContextPayload,
    ) {
        // See [`Self::reset_with_clip`]: cancel before the new look replaces the state the old
        // turn's cleanup would otherwise touch (#406 F8).
        self.cancel();
        self.context = context;
        self.clip = Arc::new(clip);
        self.payload = None;
        self.look_image = None;
        self.image_kept = false;
        self.reader_notes.clear();
        // `new_conversation` cancels too; install the new payload afterwards so its reader
        // mirror is not mistaken for the previous conversation's.
        self.new_conversation();
        self.look_image = payload.image.clone();
        self.payload = Some(payload);
    }

    /// Replaces the payload, e.g. after a capture was retaken before the panel appeared.
    ///
    /// The session's context owns the tail lifetimes; a replacement payload comes from a fresh
    /// assembly, where the return tail is still empty and the post tail may describe another
    /// capture. Rebuild both from the context so the summary read from the payload cannot hide
    /// a tail the request carries, or invent one it does not (#406 F9).
    pub fn set_payload(&mut self, mut payload: ContextPayload) {
        payload.tail = self.context.return_tail.clone().map(events_only);
        payload.recorder.tail = self.context.post_tail.clone().map(events_only);
        self.look_image = payload.image.clone();
        self.image_kept = false;
        self.reader_notes.clear();
        self.payload = Some(payload);
    }

    /// Replaces the look with a fresh capture of the app behind the open panel (#605). The
    /// conversation, its turns and the previous turn's tails stay; the look's image, reader
    /// notes and retained read belong to the old look and go with it.
    pub fn replace_look(
        &mut self,
        mut context: ContextPacket,
        clip: AttentionClip,
        mut payload: ContextPayload,
    ) {
        context.return_tail = self.context.return_tail.clone();
        context.post_tail = self.context.post_tail.clone();
        payload.tail = context.return_tail.clone().map(events_only);
        payload.recorder.tail = context.post_tail.clone().map(events_only);
        self.context = context;
        self.clip = Arc::new(clip);
        self.payload = Some(payload);
        self.look_image = None;
        self.image_kept = false;
        self.reader_notes.clear();
        self.retained_read = None;
        self.read_epoch = self.read_epoch.wrapping_add(1);
        self.desktop = None;
    }

    /// Installs the look's image when the screenshot is taken at submit (#605): the mirror the
    /// request restore reads and the payload's image part.
    pub fn set_look_image(&mut self, image: Option<ImagePart>) {
        self.look_image = image.clone();
        self.image_kept = false;
        if let Some(payload) = self.payload.as_mut() {
            payload.image = image;
        }
    }

    /// The look's captured image, kept even after a policy cleared the payload's mirror.
    pub fn look_image(&self) -> Option<&ImagePart> {
        self.look_image.as_ref()
    }

    /// Keeps the look's reader evidence for the following questions of this conversation.
    pub fn retain_read(&mut self, read: RetainedRead) {
        self.retained_read = Some(read);
    }

    /// The look's retained reader evidence, served by a follow-up's preloaded reader rung.
    pub fn retained_read(&self) -> Option<&RetainedRead> {
        self.retained_read.as_ref()
    }

    /// The ask-policy epoch an in-flight submit compares before keeping a read.
    pub fn read_epoch(&self) -> u64 {
        self.read_epoch
    }

    /// Keeps `read` only while the ask policy is still the one the submit started under.
    pub fn retain_read_if(&mut self, epoch: u64, read: RetainedRead) -> bool {
        if epoch != self.read_epoch {
            return false;
        }
        self.retained_read = Some(read);
        true
    }

    /// Drops the retained read and the payload's reader mirror after a reader or image policy
    /// change; the next request will carry neither.
    pub fn clear_retained_read(&mut self) {
        self.read_epoch = self.read_epoch.wrapping_add(1);
        self.forget_retained_read(true);
    }

    fn forget_retained_read(&mut self, clear_mirror: bool) {
        let retained = self.retained_read.take();
        if retained.is_none() && !clear_mirror {
            return;
        }
        let Some(payload) = self.payload.as_mut() else {
            self.reader_notes.clear();
            return;
        };
        payload.reader = None;
        let mut messages: HashSet<String> = self.reader_notes.drain(..).collect();
        if let Some(read) = retained {
            messages.extend(read.issues.into_iter().map(|issue| issue.message));
        }
        if !messages.is_empty() {
            payload
                .sensors
                .capture_issues
                .retain(|message| !messages.contains(message));
        }
    }

    /// Records reader notes merged into the payload so clearing the reader mirror removes them
    /// even before a read was retained.
    pub fn note_reader_issues(&mut self, issues: &[Issue]) {
        for issue in issues {
            if !self.reader_notes.contains(&issue.message) {
                self.reader_notes.push(issue.message.clone());
            }
        }
    }

    /// Records whether the final request kept an image, even when no `MediaRef` exists.
    pub fn set_image_kept(&mut self, kept: bool) {
        self.image_kept = kept;
    }

    /// The payload for this ask, when one was assembled.
    pub fn payload_mut(&mut self) -> Option<&mut ContextPayload> {
        self.payload.as_mut()
    }

    /// The context captured when the panel opened, for the Runtime's hunt.
    pub fn context(&self) -> &ContextPacket {
        &self.context
    }

    /// The clip captured before any Tweakie UI appeared, for `HuntRequest::clip`. A pointer
    /// clone: the frames are not copied.
    pub fn clip(&self) -> Arc<AttentionClip> {
        Arc::clone(&self.clip)
    }

    /// The run the panel is on. Stored notes keyed to another run belong to an earlier ask and
    /// are not shown (#4).
    pub fn run_id(&self) -> u64 {
        self.run
    }

    /// The conversation as it stands, for the app to persist (e.g. after a mode change).
    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// The mode this conversation runs with. A conversation that never chose (a legacy row or
    /// JSON) answers single-turn; it is never auto-upgraded (ADR-0011).
    pub fn mode(&self) -> ModelMode {
        self.conversation.mode.unwrap_or(ModelMode::SingleTurn)
    }

    /// A past conversation shown for reading only; it is never replayed or changed.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Records the user's mode choice for this conversation; only the next submission reads it.
    /// A read-only view never changes. Returns whether it was recorded.
    pub fn set_mode(&mut self, mode: ModelMode) -> bool {
        if self.read_only {
            return false;
        }
        self.conversation.mode = Some(mode);
        true
    }

    /// The mode a new conversation starts with, from Settings.
    pub fn default_mode(&self) -> ModelMode {
        self.default_mode
    }

    /// Sets the mode future conversations start with. Resumed conversations keep their stored
    /// mode; this never rewrites an existing choice.
    pub fn set_default_mode(&mut self, mode: ModelMode) {
        self.default_mode = mode;
    }

    pub fn new_conversation(&mut self) {
        let mode = self.default_mode;
        self.resume(Conversation {
            mode: Some(mode),
            ..Conversation::default()
        });
    }

    /// Drops everything captured under a previous app-access policy, including replayed turns.
    pub fn clear_for_policy_change(&mut self) {
        self.reset(ContextPacket {
            capture_issues: vec!["app access changed; captured context was cleared".into()],
            ..Default::default()
        });
    }

    /// Shows a question whose provider send was revoked before it could start (#177 F10).
    pub fn reject_for_policy_change(&mut self, question: &str) {
        self.clear_for_policy_change();
        if let Some(run) = self.begin(question) {
            self.fail(run, "app access changed; ask again".into());
        }
    }

    /// Continues a past conversation: new questions are sent with its turns and the current
    /// screen.
    pub fn resume(&mut self, conversation: Conversation) {
        self.cancel();
        self.conversation_epoch = self.conversation_epoch.wrapping_add(1);
        self.conversation = conversation;
        self.read_only = false;
        // A resumed conversation has no capture of its own, and a new one re-binds after its
        // capture; neither may inherit the previous conversation's window.
        self.desktop = None;
        // A resumed conversation has no in-memory base (the baseline is never written to disk),
        // and a new one has none either: the first turn sends the full text (#4, slice F).
        self.baseline = None;
        // The previous conversation's run cost must not be shown against this one.
        self.run_usage = None;
        self.clear_pending();
    }

    /// Continues a proactive bubble as a conversation (spec §4.5): the bubble's remark is the
    /// assistant's opening turn, and `observation` is that turn's history-safe description of what
    /// was on screen when the cat spoke. No user question is invented — the turn's `question`
    /// stays empty — and the user's next question is sent after it. Only the description is kept;
    /// screenshots never reach history, and the first question still sends the full capture.
    pub fn resume_from_bubble(&mut self, remark: &str, observation: &str) {
        let remark = remark.trim();
        if remark.is_empty() {
            self.new_conversation();
            return;
        }
        // The observation is the whole user-side block of the opening turn. A bubble can outlive
        // the capture that produced it; an empty description would replay as an empty user
        // message, which providers reject — say the description is missing instead.
        let observation = observation.trim();
        let observation = if observation.is_empty() {
            "The cat spoke on its own; no screen description was available."
        } else {
            observation
        };
        let mode = self.default_mode;
        self.resume(Conversation {
            turns: vec![ConversationTurn::new("", remark, observation)],
            mode: Some(mode),
            ..Conversation::default()
        });
    }

    /// Shows a past conversation without making its turns available to a provider (#177 F8).
    pub fn resume_read_only(&mut self, conversation: Conversation) {
        self.resume(conversation);
        self.read_only = true;
        self.error = Some("Read-only: app access changed since this conversation.".into());
    }

    /// The previous finished turn's baseline for the next turn's diff, if this session has one.
    pub fn baseline(&self) -> Option<DiffBaseline> {
        self.baseline.clone()
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// Records a tail attached to run `run`, so the panel chip shows it. Returns false when that
    /// run was abandoned (cancelled, closed, replaced by a new conversation or resume), in which
    /// case the caller must not send the tail.
    pub fn attach_tail(&mut self, run: u64, tail: AttentionTail) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        match tail.kind {
            TailKind::Return => {
                // Mirrored on the packet so the chip can name it; the request takes the bundle's
                // own `return_tail` field instead of an item.
                self.context.return_tail = Some(tail.clone());
                // The payload's top-level tail is this ask's return tail, not the previous
                // turn's post tail (#406). It settles after the payload was assembled, so this
                // is where it gets filled. Event-only: a return tail never sends its frames
                // (#385).
                if let Some(payload) = self.payload.as_mut() {
                    payload.tail = Some(events_only(tail.clone()));
                }
                self.return_tail = Some(tail);
            }
            TailKind::Post => {
                // The payload's recorder tail is this ask's previous post tail too, so mirror
                // it there; the payload is metadata-only, so its copy drops the frames (#406).
                if let Some(payload) = self.payload.as_mut() {
                    payload.recorder.tail = Some(events_only(tail.clone()));
                }
                self.context.post_tail = Some(tail);
            }
        }
        true
    }

    /// Abandons the running answer, if any.
    pub fn cancel(&mut self) {
        self.read_epoch = self.read_epoch.wrapping_add(1);
        self.forget_retained_read(true);
        self.run += 1;
        if self.busy {
            self.clear_pending();
            self.clear_look_post_tail();
        }
    }

    fn clear_pending(&mut self) {
        self.pending = None;
        self.answer.clear();
        self.status = None;
        self.error = None;
        self.busy = false;
        self.last_charge = None;
        self.clear_tails();
    }

    /// Drops the return tails once the turn ends, failed or not: a return tail belongs to the ask
    /// that captured it and must not carry into a later request.
    ///
    /// The post tail is not cleared here. It is the look's copy of the previous turn's post
    /// tail: it is already there when the turn starts, and the packet and the payload keep it for
    /// the same lifetime so the chip cannot name a tail the payload does not carry (or the
    /// reverse) — [`Self::clear_look_post_tail`] drops both when a turn ends (#406 F7). Clearing
    /// it here would also discard it at `begin` and on `reset_with_payload`, before the ask could
    /// use it (F6).
    fn clear_tails(&mut self) {
        self.return_tail = None;
        self.context.return_tail = None;
        // The payload's return tail is this turn's; it must not outlive it.
        if let Some(payload) = self.payload.as_mut() {
            payload.tail = None;
        }
    }

    /// Drops the look's previous post tail from the packet and the payload together once the
    /// turn that could use it has ended. They are cleared as a pair: the panel's chip and summary
    /// read the packet, the request and the payload carry the same tail, so one surviving the
    /// other would make the status line disagree with what the model was given (#406 F7).
    fn clear_look_post_tail(&mut self) {
        self.context.post_tail = None;
        if let Some(payload) = self.payload.as_mut() {
            payload.recorder.tail = None;
        }
    }

    /// Starts answering `question` and returns the run id, or `None` when the question is empty
    /// or an answer is already coming. The request is built by [`Self::request`] once the tails
    /// that arrive during the grace are attached, so the bundle carries them.
    pub fn begin(&mut self, question: &str) -> Option<u64> {
        let question = question.trim();
        if question.is_empty() || self.busy || self.read_only {
            return None;
        }
        self.run += 1;
        self.clear_pending();
        self.pending = Some(question.to_owned());
        self.busy = true;
        self.last_charge = Some(Instant::now());
        self.usage_facts = (0, 0);
        self.usage_charged_rounds.clear();
        self.round_spoke = false;
        self.round_tool = false;
        self.round_noted = None;
        // A fresh run starts with fresh counts; the previous answer's cost is not inherited.
        self.run_usage = Some(RunUsage::default());
        Some(self.run)
    }

    /// The request to send for run `run`, built from the hunt's `bundle` and the tails as they are
    /// now, or `None` when that run was abandoned or has not started. The return tail is set here,
    /// after the hunt, as the bundle's own field (#4, slice D).
    pub fn request(&self, run: u64, mut bundle: ContextBundle) -> Option<AskRequest> {
        if run != self.run || !self.busy {
            return None;
        }
        bundle.return_tail = self.return_tail.clone();
        Some(AskRequest {
            question: self.pending.clone()?,
            bundle,
            history: self.conversation.turns.clone(),
        })
    }

    /// Applies one output of run `run`. Returns false if that run was abandoned.
    pub fn apply(&mut self, run: u64, output: AgentOutput) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        match output {
            AgentOutput::Text(chunk) => {
                self.status = None;
                // A newline before a tool block is not speaking; only visible text is.
                self.round_spoke |= !chunk.trim().is_empty();
                self.answer += &chunk;
            }
            AgentOutput::Status(status) => self.status = Some(status),
            // The agent loop's tool calls are executed by the caller (the UI pump, #432);
            // the session only renders text, statuses and usage.
            AgentOutput::ToolCall(_) => {}
            // A single-turn caller has no round index; round 0 is the only round it runs. The
            // agent-loop pump charges its own rounds through `charge_round` (#432).
            AgentOutput::Usage {
                input_tokens,
                output_tokens,
            } => {
                self.charge_round(run, 0, input_tokens, output_tokens);
            }
        }
        true
    }

    /// Charges one round of run `run` once, counts only (ADR-0009). The panel reads the last
    /// record back from the ledger in `snapshot`, so it can show what one real call cost.
    /// Returns whether a record was added; a round already charged, or a run no longer live,
    /// adds nothing.
    pub fn charge_round(
        &mut self,
        run: u64,
        round: u32,
        input_tokens: u64,
        output_tokens: u64,
    ) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        if !self.usage_charged_rounds.insert(round) {
            return false;
        }
        if let Some(usage) = self.run_usage.as_mut() {
            usage.rounds = usage.rounds.max(round + 1);
            usage.input_tokens += input_tokens;
            usage.output_tokens += output_tokens;
        }
        // The outcome describes this round's call, not the turn's answer so far: a tool-only
        // round did visible work even though it streamed no text (#546).
        let outcome = if self.round_spoke {
            UsageOutcome::Spoke
        } else if self.round_tool {
            UsageOutcome::Tool
        } else {
            UsageOutcome::Silent
        };
        let now = Instant::now();
        let latency_ms = self.last_charge.replace(now).map_or(0, |started| {
            now.duration_since(started)
                .as_millis()
                .min(u64::MAX as u128) as u64
        });
        self.ledger.charge(UsageRecord {
            at: SystemTime::now(),
            mode: UsageMode::Dialogue,
            trigger: UsageTrigger::Hotkey,
            model: self.usage_model.clone(),
            input_tokens,
            output_tokens,
            cached_tokens: 0,
            images: self.usage_facts.0,
            body_chars: self.usage_facts.1,
            outcome,
            latency_ms,
        });
        true
    }

    /// Whether run `run` still owns the session: no cancel, new conversation or resume since it
    /// began, so a caller can stop before sending work for an abandoned run.
    pub fn owns_run(&self, run: u64) -> bool {
        run == self.run && self.busy
    }

    /// Counts round `round` of run `run` for the panel's cost line once its stream is open, so a
    /// round that fails or reports no usage still appears. Returns whether it counted.
    pub fn note_round(&mut self, run: u64, round: u32) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        if self.round_noted != Some(round) {
            self.round_noted = Some(round);
            self.round_spoke = false;
            self.round_tool = false;
        }
        if let Some(usage) = self.run_usage.as_mut() {
            usage.rounds = usage.rounds.max(round + 1);
        }
        true
    }

    /// Counts one tool call the model asked for in run `run`. Counts only; the call itself is
    /// executed by the caller (the UI pump, #432). Returns whether it counted.
    pub fn note_tool_call(&mut self, run: u64) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        self.round_tool = true;
        if let Some(usage) = self.run_usage.as_mut() {
            usage.tool_calls += 1;
        }
        true
    }

    /// Charges a model call that ended in a provider error. Counts one error and no tokens:
    /// the provider did not report usage, so any spend before the failure is unknown. Returns
    /// whether a record was added; a round that already charged usage or an error, or a run no
    /// longer live, is not charged again. Charging is per round, so a failure in a later round
    /// is counted even when an earlier round billed usage (#432 review F3).
    pub fn charge_provider_error(&mut self, run: u64, round: u32) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        if !self.usage_charged_rounds.insert(round) {
            return false;
        }
        if let Some(usage) = self.run_usage.as_mut() {
            usage.rounds = usage.rounds.max(round + 1);
        }
        let now = Instant::now();
        let latency_ms = self.last_charge.take().map_or(0, |started| {
            now.duration_since(started)
                .as_millis()
                .min(u64::MAX as u128) as u64
        });
        self.ledger.charge(UsageRecord {
            at: SystemTime::now(),
            mode: UsageMode::Dialogue,
            trigger: UsageTrigger::Hotkey,
            model: self.usage_model.clone(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            images: self.usage_facts.0,
            body_chars: self.usage_facts.1,
            outcome: UsageOutcome::Error,
            latency_ms,
        });
        true
    }

    /// Ends run `run` successfully. Returns the conversation to save.
    pub fn finish(&mut self, run: u64) -> Option<Conversation> {
        if run != self.run || !self.busy {
            return None;
        }
        let question = self.pending.take().unwrap_or_default();
        let answer = std::mem::take(&mut self.answer);
        let tool_calls = self.run_usage.map(|usage| usage.tool_calls).unwrap_or(0);
        let mut turn =
            ConversationTurn::new(question, answer, &self.context.describe_for_history());
        turn.tool_calls = tool_calls;
        self.conversation.turns.push(turn);
        // Only a finished turn leaves a base: the history stores this turn's description, so the
        // next request's diff can count on the model having it (#4, slice F).
        self.baseline = Some(DiffBaseline::of(&self.context));
        self.clear_pending();
        self.clear_look_post_tail();
        Some(self.conversation.clone())
    }

    /// Ends run `run` with an error, keeping the question and any partial answer on screen.
    pub fn fail(&mut self, run: u64, message: String) -> bool {
        if run != self.run || !self.busy {
            return false;
        }
        self.busy = false;
        self.status = None;
        self.error = Some(message);
        // A failed turn is over too: drop the tails and their frames so a later cancel/close
        // does not have to, and the chip stops advertising them.
        self.clear_tails();
        self.clear_look_post_tail();
        true
    }

    pub fn snapshot(&self, notes: Vec<String>) -> PanelState {
        let context = match &self.payload {
            Some(payload) => {
                let mut summary = ContextPacket::from_payload(payload, &self.context);
                // A kept screenshot without a stored `MediaRef` is still sent with the request;
                // before submit the payload's own image is the only truth.
                summary.screenshot = payload.image.is_some() || self.image_kept;
                summary
            }
            None => self.context.summary(),
        };
        PanelState {
            chip: self.context.chip_summary(),
            context,
            notes,
            turns: self
                .conversation
                .turns
                .iter()
                .map(|t| TurnView {
                    question: t.question.clone(),
                    answer: t.answer.clone(),
                    tool_calls: t.tool_calls,
                })
                .collect(),
            pending: self.pending.clone(),
            answer: self.answer.clone(),
            status: self.status.clone(),
            error: self.error.clone(),
            busy: self.busy,
            read_only: self.read_only,
            // The session does not own provider configuration or the reader job;
            // `App::panel_snapshot` fills both.
            vision: false,
            reading: false,
            usage: {
                let totals = self.ledger.hour_totals(SystemTime::now());
                let last = self.ledger.recent().iter().rev().find(|record| {
                    matches!(
                        record.outcome,
                        UsageOutcome::Spoke | UsageOutcome::Tool | UsageOutcome::Silent
                    )
                });
                // The hour totals are persisted, so they are worth showing on their own after
                // a restart; the last-call row needs a record from this process.
                (last.is_some() || totals.calls > 0).then(|| UsageSummary {
                    input_tokens: last.map(|record| record.input_tokens),
                    output_tokens: last.map(|record| record.output_tokens),
                    hour_calls: totals.calls,
                    hour_tokens: totals.tokens,
                })
            },
            mode: self.mode(),
            // The session does not own provider configuration; `App::panel_snapshot` fills
            // availability and its reason, as it does for `vision`.
            agent_loop_available: false,
            agent_loop_reason: None,
            run_usage: self.run_usage,
            // The session does not own the action policy; `App::panel_snapshot` fills these.
            action: None,
            actions_stopped: false,
            // The session does not own rules; `App::panel_snapshot` fills these.
            image_consent: ImageConsent::default(),
            text_floor_tokens: DEFAULT_TEXT_FLOOR.tokens(),
            conversation_epoch: self.conversation_epoch,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use contracts::{
        AttentionEvent, AttentionEventKind, AttentionTail, EarlierFrame, FocusTarget, Frame,
        FrameTier, RecorderPart, SensorsPart, TailKind,
    };
    use media_manager::api::ConversationStore;

    use super::*;

    fn session() -> Session {
        let mut s = Session::default();
        s.reset(ContextPacket {
            app_name: Some("Preview".into()),
            ..Default::default()
        });
        s
    }

    fn tail(kind: TailKind) -> AttentionTail {
        AttentionTail {
            kind,
            left_at: SystemTime::now(),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        }
    }

    /// The bundle the hunt produced, as the app hands it over; the session only adds the tail.
    fn bundle(s: &Session) -> ContextBundle {
        probe::api::v0_bundle(s.context())
    }

    #[test]
    fn the_status_line_reads_the_assembled_payload_when_one_exists() {
        let mut s = session();
        assert_eq!(
            s.snapshot(Vec::new()).context.app.as_deref(),
            Some("Preview"),
            "without a payload the packet still supplies the chip"
        );

        s.set_payload(ContextPayload {
            sensors: SensorsPart {
                app_name: Some("Slack".into()),
                selected_text: Some("hello".into()),
                ..Default::default()
            },
            recorder: RecorderPart::default(),
            reader: None,
            image: None,
            tail: None,
        });

        let shown = s.snapshot(Vec::new());
        assert_eq!(shown.context.app.as_deref(), Some("Slack"));
        assert_eq!(shown.context.selected_chars, Some(5));
    }

    #[test]
    fn the_look_image_survives_a_cleared_payload_mirror() {
        let mut s = session();
        let image = contracts::ImagePart {
            media: contracts::MediaRef {
                id: "look-screen".into(),
                kind: contracts::MediaKind::Screenshot,
                location: contracts::MediaLocation::Memory,
                ttl: None,
                size_bytes: 3,
                created_at: SystemTime::now(),
                issues: Vec::new(),
            },
            width: 100,
            height: 100,
            display: 0,
            region: contracts::ImageRegion::FullDisplay,
            cursor: None,
            reason: contracts::ImageReason::TextTooShort,
            consent: contracts::ImageConsent::Fallback,
        };
        let context = s.context().clone();
        s.reset_with_payload(
            context,
            AttentionClip::default(),
            ContextPayload {
                image: Some(image.clone()),
                ..Default::default()
            },
        );
        s.payload_mut().expect("payload set").image = None;
        assert_eq!(
            s.look_image(),
            Some(&image),
            "a policy-cleared mirror can still be restored for a later submit"
        );

        let context = s.context().clone();
        s.reset(context);
        assert!(s.look_image().is_none(), "a new look starts without one");
    }

    #[test]
    fn a_policy_change_clears_context_history_and_the_running_request() {
        let mut s = session();
        let run = s.begin("What is this?").unwrap();
        assert!(s.request(run, bundle(&s)).is_some());

        s.clear_for_policy_change();
        assert!(s.request(run, bundle(&s)).is_none());
        assert!(s.snapshot(Vec::new()).turns.is_empty());

        let next = s.begin("Ask again").unwrap();
        let request = s.request(next, bundle(&s)).unwrap();
        assert!(request.history.is_empty());
        assert!(!s.snapshot(Vec::new()).chip.contains("Preview"));
    }

    #[test]
    fn a_revoked_submit_keeps_its_question_and_error_visible() {
        let mut s = session();
        let run = s.begin("What is this?").unwrap();
        s.clear_for_policy_change();
        assert!(!s.fail(run, "too late".into()));

        s.reject_for_policy_change("What is this?");
        let shown = s.snapshot(Vec::new());
        assert_eq!(shown.pending.as_deref(), Some("What is this?"));
        assert_eq!(
            shown.error.as_deref(),
            Some("app access changed; ask again")
        );
        assert!(!shown.busy);
        assert!(shown.turns.is_empty());
    }

    #[test]
    fn a_tail_never_carries_into_the_next_request() {
        let mut s = session();
        let run = s.begin("Next?").unwrap();
        assert!(s.attach_tail(run, tail(TailKind::Return)));
        let next = s.request(run, bundle(&s)).unwrap();
        assert!(
            next.bundle.return_tail.is_some(),
            "this ask's tail is its own block"
        );
        assert!(
            !next
                .bundle
                .evidence
                .iter()
                .any(|e| e.provenance.source.as_deref() == Some("after_asking")),
            "and not an item"
        );
        s.cancel();

        let run = s.begin("One more?").unwrap();
        assert!(
            s.request(run, bundle(&s))
                .unwrap()
                .bundle
                .return_tail
                .is_none(),
            "a cancelled turn's tail does not carry"
        );

        // The finish path clears them from the session too.
        assert!(s.attach_tail(run, tail(TailKind::Return)));
        s.apply(run, model_call::api::AgentOutput::Text("ok".into()));
        s.finish(run).unwrap();
        assert!(s.context.return_tail.is_none() && s.context.post_tail.is_none());
    }

    /// #406: the payload's top-level tail is this ask's return tail; its recorder tail stays the
    /// previous turn's post tail. Attaching one must not overwrite the other, and a return tail
    /// reaches the payload without its frames (#385).
    #[test]
    fn the_payload_tail_is_the_return_tail_not_the_post_tail() {
        // The look-time copy, as the assembler leaves it: the post tail without frames.
        let look_post = tail(TailKind::Post);
        let mut post = look_post.clone();
        post.frames.push(Frame {
            at: SystemTime::now(),
            display: 0,
            tier: FrameTier::Tail,
            jpeg: vec![7, 8, 9],
            width: 1280,
            height: 800,
            cursor_crop: None,
        });
        let mut s = session();
        // The assembler copies the packet's post tail into the recorder part; keep the packet's
        // copy too, as the session receives it.
        let mut context = s.context().clone();
        context.post_tail = Some(look_post.clone());
        s.reset_with_payload(
            context,
            AttentionClip::default(),
            ContextPayload {
                recorder: RecorderPart {
                    tail: Some(look_post.clone()),
                    ..RecorderPart::default()
                },
                ..ContextPayload::default()
            },
        );
        assert!(s.payload_mut().unwrap().tail.is_none(), "nothing yet");

        // Starting a turn keeps the look's post tail: it is what this ask carries from the
        // previous turn, not a tail of the turn that is starting (#406 F6). Its packet copy
        // survives too, so the status line and the payload report the same tail (F7).
        let run = s.begin("What?").unwrap();
        assert_eq!(
            s.context().post_tail,
            Some(look_post.clone()),
            "the packet keeps the look's post tail with the payload's"
        );
        let shown = s.snapshot(vec![]);
        assert!(
            shown.context.previous_tail,
            "the panel reports the post tail the payload carries"
        );
        assert!(shown.chip.contains("previous tail"));
        let payload = s.payload_mut().unwrap();
        assert!(
            payload.tail.is_none(),
            "the return tail has not settled yet"
        );
        assert_eq!(
            payload.recorder.tail,
            Some(look_post),
            "the look's post tail reaches the ask"
        );

        let mut returned = tail(TailKind::Return);
        returned.frames.push(Frame {
            at: SystemTime::now(),
            display: 0,
            tier: FrameTier::Tail,
            jpeg: vec![1, 2, 3],
            width: 1280,
            height: 800,
            cursor_crop: None,
        });
        assert!(s.attach_tail(run, returned.clone()));

        // The return tail fills its own field, without pixels.
        let payload = s.payload_mut().unwrap();
        let mirrored = payload.tail.as_ref().expect("the return tail");
        assert_eq!(mirrored.kind, TailKind::Return);
        assert!(
            mirrored.frames.is_empty(),
            "a return tail reaches the payload without pixels"
        );

        // The post tail of this ask fills the recorder's field, also without pixels, and does
        // not replace the return tail.
        assert!(s.attach_tail(run, post.clone()));
        let payload = s.payload_mut().unwrap();
        assert_eq!(
            payload.tail.as_ref().map(|t| t.kind),
            Some(TailKind::Return)
        );
        let recorder_tail = payload.recorder.tail.as_ref().expect("the post tail");
        assert_eq!(recorder_tail.kind, TailKind::Post);
        assert!(
            recorder_tail.frames.is_empty(),
            "the payload is metadata-only, so its post tail keeps events, not pixels"
        );

        s.finish(run).unwrap();
        assert!(
            s.context().post_tail.is_none(),
            "the packet's look post tail ends with the turn"
        );
        let payload = s.payload_mut().unwrap();
        assert!(payload.tail.is_none(), "tails do not outlive their turn");
        assert!(
            payload.recorder.tail.is_none(),
            "the payload's post tail is cleared with the packet's, or they disagree"
        );
    }

    /// #406 F8: a new look can arrive while an answer is still streaming. The old turn must be
    /// abandoned before the new state is installed, or its cleanup clears the new look's tail.
    #[test]
    fn a_new_look_during_an_answer_keeps_its_post_tail() {
        let mut s = session();
        let run = s.begin("Still answering?").unwrap();
        assert!(s.attach_tail(run, tail(TailKind::Return)));

        let post = tail(TailKind::Post);
        let mut context = s.context().clone();
        context.post_tail = Some(post.clone());
        s.reset_with_payload(
            context,
            AttentionClip::default(),
            ContextPayload {
                recorder: RecorderPart {
                    tail: Some(post.clone()),
                    ..RecorderPart::default()
                },
                ..ContextPayload::default()
            },
        );

        assert!(!s.is_busy(), "the new look abandons the old turn");
        assert_eq!(s.context().post_tail, Some(post.clone()));
        let payload = s.payload_mut().unwrap();
        assert_eq!(
            payload.recorder.tail,
            Some(post),
            "the old turn's cleanup ran before the new look was installed"
        );
        assert!(
            payload.tail.is_none(),
            "the old turn's return tail does not carry into the new look"
        );
    }

    /// #406 F9: a whole-payload replacement must not drop tails the turn already settled; the
    /// session's context owns their lifetime and the replacement is brought in line with it.
    #[test]
    fn replacing_the_payload_keeps_the_settled_tails() {
        let mut s = session();
        let run = s.begin("What?").unwrap();
        assert!(s.attach_tail(run, tail(TailKind::Return)));
        assert!(s.attach_tail(run, tail(TailKind::Post)));

        s.set_payload(ContextPayload::default());
        let payload = s.payload_mut().unwrap();
        assert_eq!(
            payload.tail.as_ref().map(|t| t.kind),
            Some(TailKind::Return)
        );
        assert_eq!(
            payload.recorder.tail.as_ref().map(|t| t.kind),
            Some(TailKind::Post)
        );

        let shown = s.snapshot(vec![]);
        assert!(shown.context.after_asking && shown.context.previous_tail);
        assert!(shown.chip.contains("after asking") && shown.chip.contains("previous tail"));
    }

    #[test]
    fn tails_attached_to_the_running_ask_show_in_the_chip() {
        let mut s = session();
        let run = s.begin("What?").unwrap();
        // A tail from an abandoned run is refused and does not reach the chip.
        assert!(!s.attach_tail(run + 1, tail(TailKind::Return)));
        assert!(!s.snapshot(vec![]).chip.contains("after asking"));

        assert!(s.attach_tail(run, tail(TailKind::Post)));
        assert!(s.snapshot(vec![]).chip.contains("previous tail"));
        assert!(s.attach_tail(run, tail(TailKind::Return)));
        assert!(s.snapshot(vec![]).chip.contains("after asking"));
    }

    #[test]
    fn a_failed_turn_drops_its_tails() {
        let mut s = session();
        let run = s.begin("What?").unwrap();
        assert!(s.attach_tail(run, tail(TailKind::Return)));
        assert!(s.attach_tail(run, tail(TailKind::Post)));
        assert!(s.snapshot(vec![]).chip.contains("after asking"));

        assert!(s.fail(run, "the agent failed".into()));
        assert!(s.context.return_tail.is_none() && s.context.post_tail.is_none());
        assert!(!s.snapshot(vec![]).chip.contains("after asking"));
        assert!(!s.snapshot(vec![]).chip.contains("previous tail"));
    }

    #[test]
    fn answer_streams_then_becomes_a_turn() {
        let mut s = session();
        let run = s.begin("  What is this? ").unwrap();
        let req = s.request(run, bundle(&s)).unwrap();
        assert_eq!(req.question, "What is this?");
        assert!(req.history.is_empty());
        assert!(s.begin("again").is_none(), "one answer at a time");

        assert!(s.apply(run, AgentOutput::Status("Searching the web…".into())));
        assert_eq!(
            s.snapshot(vec![]).status.as_deref(),
            Some("Searching the web…")
        );
        s.apply(run, AgentOutput::Text("A map".into()));
        s.apply(run, AgentOutput::Text(" of Paris.".into()));
        let shown = s.snapshot(vec![]);
        assert_eq!(shown.answer, "A map of Paris.");
        assert_eq!(shown.status, None);
        assert!(shown.busy);

        let saved = s.finish(run).unwrap();
        assert_eq!(saved.turns[0].answer, "A map of Paris.");
        assert!(saved.turns[0].context_description.contains("app: Preview"));
        assert!(!s.is_busy());

        let run = s.begin("And the river?").unwrap();
        let follow_up = s.request(run, bundle(&s)).unwrap();
        assert_eq!(follow_up.history.len(), 1, "follow-ups carry earlier turns");
    }

    #[test]
    fn cancelled_run_output_is_dropped() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.cancel();
        assert!(!s.apply(run, AgentOutput::Text("late".into())));
        assert!(s.finish(run).is_none());
        assert_eq!(s.snapshot(vec![]).pending, None);
    }

    #[test]
    fn failure_keeps_question_and_allows_retry() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        assert!(s.fail(run, "Agent error: boom".into()));
        let shown = s.snapshot(vec![]);
        assert_eq!(shown.pending.as_deref(), Some("q"));
        assert_eq!(shown.error.as_deref(), Some("Agent error: boom"));
        assert!(s.begin("q2").is_some());
    }

    #[test]
    fn resume_continues_a_past_conversation() {
        let mut s = session();
        let run = s.begin("first").unwrap();
        let past = {
            s.apply(run, AgentOutput::Text("one".into()));
            s.finish(run).unwrap()
        };
        s.new_conversation();
        assert!(s.snapshot(vec![]).turns.is_empty());
        s.resume(past);
        let run = s.begin("second").unwrap();
        assert_eq!(s.request(run, bundle(&s)).unwrap().history.len(), 1);
    }

    #[test]
    fn a_bubble_opens_an_assistant_turn_and_the_next_question_continues_it() {
        let mut s = session();
        let observation = "captured_at: 2026-11-24T00:00:00Z\napp: Editor\nscreenshot: attached";
        s.resume_from_bubble("  This test looks flaky. ", observation);

        let shown = s.snapshot(Vec::new());
        assert_eq!(shown.turns.len(), 1);
        assert_eq!(shown.turns[0].question, "");
        assert_eq!(shown.turns[0].answer, "This test looks flaky.");
        assert!(!shown.read_only, "a bubble conversation accepts questions");
        assert!(
            s.baseline().is_none(),
            "the first question still sends its full captured text"
        );

        let run = s.begin("Why?").expect("the continuation is a live turn");
        let request = s.request(run, bundle(&s)).unwrap();
        assert_eq!(
            request.question, "Why?",
            "the user's question stays their own"
        );
        assert_eq!(request.history.len(), 1);
        assert_eq!(request.history[0].question, "");
        assert_eq!(request.history[0].answer, "This test looks flaky.");
        assert_eq!(
            request.history[0].context_description, observation,
            "the ambient observation travels with the bubble's turn, not as user text"
        );

        s.apply(run, AgentOutput::Text("A race in the test.".into()));
        let saved = s.finish(run).unwrap();
        assert_eq!(saved.turns.len(), 2);
        assert_eq!(saved.turns[1].question, "Why?");
    }

    #[test]
    fn a_bubble_without_an_observation_still_has_user_text() {
        let mut s = session();
        s.resume_from_bubble("Heads up.", "   ");
        let run = s.begin("Why?").expect("the continuation is a live turn");
        let request = s.request(run, bundle(&s)).unwrap();
        assert_eq!(request.history.len(), 1);
        assert!(
            !request.history[0].context_description.trim().is_empty(),
            "an empty description would replay as an empty user message"
        );
    }

    #[test]
    fn an_empty_bubble_remark_opens_a_plain_conversation() {
        let mut s = session();
        let run = s.begin("old").unwrap();
        s.apply(run, AgentOutput::Text("answer".into()));
        s.finish(run).unwrap();

        s.resume_from_bubble("   ", "app: Editor");
        assert!(
            s.snapshot(Vec::new()).turns.is_empty(),
            "an empty remark must not leave an empty assistant turn"
        );
    }

    #[test]
    fn read_only_history_is_visible_but_cannot_be_submitted() {
        let mut s = session();
        let run = s.begin("first").unwrap();
        let past = {
            s.apply(run, AgentOutput::Text("one".into()));
            s.finish(run).unwrap()
        };
        s.resume_read_only(past);
        let shown = s.snapshot(vec![]);
        assert_eq!(shown.turns.len(), 1);
        assert!(shown.read_only);
        assert!(
            shown
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Read-only"))
        );
        assert!(s.begin("second").is_none());
        s.new_conversation();
        assert!(s.begin("second").is_some());
    }

    #[test]
    fn a_new_conversation_or_resume_moves_the_panel_past_a_run() {
        // Notes stored for a hunt are keyed to its run; these are the moves that must hide them.
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.new_conversation();
        assert_ne!(s.run_id(), run, "a new conversation drops the old run");
        let run = s.begin("q2").unwrap();
        s.resume(Conversation::default());
        assert_ne!(s.run_id(), run, "a resume drops the old run");
    }

    #[test]
    fn a_finished_turn_writes_no_attention_or_tail_detail_to_history() {
        let at = SystemTime::now();
        let tail = AttentionTail {
            kind: TailKind::Return,
            left_at: at,
            returned_to: Some(FocusTarget {
                app: Some("SecretBank".into()),
                window_title: Some("Statement".into()),
                element: None,
            }),
            frames: vec![Frame {
                at,
                display: 1,
                tier: FrameTier::Tail,
                jpeg: vec![0xDE, 0xAD],
                width: 1512,
                height: 982,
                cursor_crop: None,
            }],
            events: vec![AttentionEvent {
                at: at + Duration::from_millis(10),
                kind: AttentionEventKind::Click {
                    display: 1,
                    x: 0.5,
                    y: 0.5,
                    element: Some("Account number".into()),
                },
            }],
            issues: Vec::new(),
        };
        let post = AttentionTail {
            kind: TailKind::Post,
            ..tail.clone()
        };
        let mut s = Session::default();
        s.reset(ContextPacket {
            app_name: Some("Preview".into()),
            recent_activity: Some("switched to SecretBank".into()),
            earlier_frames: vec![EarlierFrame {
                at,
                display: 1,
                label: "before switching to SecretBank".into(),
                jpeg: vec![0xBE, 0xEF],
                width: 1512,
                height: 982,
            }],
            ..Default::default()
        });
        let run = s.begin("What is this?").unwrap();
        // Attach after `begin`, as the real flow does: `reset`/`begin` clear tails, so a tail
        // put on the packet before them would never reach `finish` and the assertions below
        // would pass without testing anything.
        assert!(s.attach_tail(run, tail));
        assert!(s.attach_tail(run, post));
        s.apply(run, AgentOutput::Text("A statement.".into()));
        let saved = s.finish(run).unwrap();

        let description = &saved.turns[0].context_description;
        assert!(description.contains("app: Preview"));
        for secret in [
            "SecretBank",
            "Statement",
            "Account number",
            "recent_activity",
            "after_asking",
            "after_previous_question",
        ] {
            assert!(
                !description.contains(secret),
                "{secret} leaked into the history description: {description}"
            );
        }

        // The same for the file the app writes: attention and tails are memory only.
        let unique = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!(
            "tweakie-history-{}-{unique}.sqlite3",
            std::process::id()
        ));
        let mut store = ConversationStore::open(&path);
        store.save(&saved).unwrap();
        // Drop first so the connection (and its WAL) closes and checkpoints; the database is a
        // binary file, so inspect it as lossy text.
        drop(store);
        let raw = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        std::fs::remove_file(&path).unwrap();
        for suffix in ["-wal", "-shm"] {
            let sidecar = path.with_file_name(format!(
                "{}{suffix}",
                path.file_name().unwrap().to_string_lossy()
            ));
            let _ = std::fs::remove_file(sidecar);
        }
        for secret in ["SecretBank", "Statement", "Account number", "jpeg"] {
            assert!(!raw.contains(secret), "{secret} leaked to disk: {raw}");
        }
    }

    #[test]
    fn snapshot_exposes_sanitized_context_without_changing_the_model_packet() {
        let mut s = Session::default();
        s.reset(ContextPacket {
            app_name: Some("Preview".into()),
            document_path: Some("/tmp/paper.pdf".into()),
            selected_text: Some("hello".into()),
            capture_issues: vec!["no screenshot".into()],
            ..Default::default()
        });

        let shown = s.snapshot(Vec::new());
        assert_eq!(shown.context.app.as_deref(), Some("Preview"));
        assert_eq!(shown.context.document.as_deref(), Some("paper.pdf"));
        assert_eq!(shown.context.selected_chars, Some(5));
        assert_eq!(shown.context.issues, vec!["no screenshot"]);
        assert!(!shown.read_only);
        // The request still sees the packet exactly as captured; the summary added no fields.
        assert_eq!(s.context().selected_text.as_deref(), Some("hello"));
        assert!(s.context().capture_issues == vec!["no screenshot"]);
    }

    #[test]
    fn panel_state_serializes_the_context_summary_for_the_page() {
        let mut s = Session::default();
        s.reset(ContextPacket {
            app_name: Some("Preview".into()),
            selected_text: Some("hi".into()),
            ..Default::default()
        });

        let value = serde_json::to_value(s.snapshot(Vec::new())).unwrap();
        assert_eq!(value["context"]["app"], "Preview");
        assert_eq!(value["context"]["selectedChars"], 2);
        assert_eq!(value["context"]["screenshot"], false);
        assert_eq!(value["readOnly"], false);
        assert_eq!(value["vision"], false);
        assert_eq!(value["imageConsent"], "fallback");
        assert_eq!(value["textFloorTokens"], 200);
        assert_eq!(value["conversationEpoch"], 1);
        assert_eq!(value["mode"], "single-turn");
        assert_eq!(value["agentLoopAvailable"], false);
        assert!(value["agentLoopReason"].is_null());
        assert!(value["runUsage"].is_null());
        assert!(value["context"]["issues"].is_array());
        assert!(value.get("read_only").is_none(), "the page reads camelCase");
    }

    #[test]
    fn a_conversation_that_never_chose_replays_single_turn_and_keeps_its_choice() {
        let mut s = session();
        assert_eq!(s.mode(), ModelMode::SingleTurn);

        // A legacy conversation (None) is never auto-upgraded, even when new conversations
        // default to the loop.
        s.set_default_mode(ModelMode::AgentLoop);
        s.resume(Conversation::default());
        assert_eq!(s.mode(), ModelMode::SingleTurn);

        // New conversations start at the configured default.
        s.new_conversation();
        assert_eq!(s.conversation().mode, Some(ModelMode::AgentLoop));
        // A bubble with an empty remark opens a new conversation too.
        s.resume_from_bubble("", "");
        assert_eq!(s.conversation().mode, Some(ModelMode::AgentLoop));

        // A resumed conversation keeps the mode it was saved with, whatever the default is.
        let stored = Conversation {
            mode: Some(ModelMode::SingleTurn),
            ..Conversation::default()
        };
        s.resume(stored);
        assert_eq!(s.mode(), ModelMode::SingleTurn);

        // The user's choice is recorded for this conversation.
        assert!(s.set_mode(ModelMode::AgentLoop));
        assert_eq!(s.conversation().mode, Some(ModelMode::AgentLoop));
        assert_eq!(s.snapshot(Vec::new()).mode, ModelMode::AgentLoop);

        // A read-only view never changes.
        s.resume_read_only(Conversation::default());
        assert!(!s.set_mode(ModelMode::AgentLoop));
        assert_eq!(s.mode(), ModelMode::SingleTurn);
    }

    #[test]
    fn only_the_live_run_owns_the_session() {
        let mut s = session();
        let run = s.begin("Why?").expect("a run starts");
        assert!(s.owns_run(run));
        assert!(!s.owns_run(run + 1));

        // A newer conversation takes the session, so the old run stops owning it.
        s.new_conversation();
        assert!(!s.owns_run(run));
    }

    #[test]
    fn the_panel_shows_the_runs_rounds_tool_calls_and_tokens() {
        let mut s = session();
        let run = s.begin("Why?").unwrap();

        s.note_round(run, 0);
        s.apply(run, AgentOutput::Text("Looking.".into()));
        assert!(s.charge_round(run, 0, 100, 10));
        s.note_round(run, 1);
        assert!(s.note_tool_call(run));
        assert!(s.charge_round(run, 1, 200, 20));

        let counted = RunUsage {
            rounds: 2,
            tool_calls: 1,
            input_tokens: 300,
            output_tokens: 30,
        };
        assert_eq!(s.snapshot(Vec::new()).run_usage, Some(counted));
        let value = serde_json::to_value(s.snapshot(Vec::new())).unwrap();
        assert_eq!(value["runUsage"]["rounds"], 2);
        assert_eq!(value["runUsage"]["toolCalls"], 1);
        assert_eq!(value["runUsage"]["inputTokens"], 300);
        assert!(value.get("run_usage").is_none(), "the page reads camelCase");

        // The finished answer keeps its cost visible until the next run starts.
        s.finish(run);
        assert_eq!(s.snapshot(Vec::new()).run_usage, Some(counted));

        // A new run starts at zero; a provider error counts its round without tokens, so a
        // failed call is not reported as no round at all.
        let next = s.begin("And?").unwrap();
        assert_eq!(s.snapshot(Vec::new()).run_usage, Some(RunUsage::default()));
        assert!(s.charge_provider_error(next, 1));
        let failed = s.snapshot(Vec::new()).run_usage.unwrap();
        assert_eq!(failed.rounds, 2);
        assert_eq!((failed.input_tokens, failed.output_tokens), (0, 0));
    }

    #[test]
    fn a_finished_turn_keeps_its_tool_call_count_for_the_panel_and_history() {
        let mut s = session();
        let run = s.begin("Why?").unwrap();
        assert!(s.note_tool_call(run));
        assert!(s.note_tool_call(run));
        s.apply(run, AgentOutput::Text("Done.".into()));
        let saved = s.finish(run).unwrap();
        assert_eq!(saved.turns[0].tool_calls, 2);
        let panel = s.snapshot(Vec::new());
        assert_eq!(panel.turns[0].tool_calls, 2);
        let json = serde_json::to_value(&panel).unwrap();
        assert_eq!(json["turns"][0]["toolCalls"], 2, "the page reads camelCase");

        let run = s.begin("And?").unwrap();
        s.apply(run, AgentOutput::Text("Direct.".into()));
        let saved = s.finish(run).unwrap();
        assert_eq!(
            saved.turns[1].tool_calls, 0,
            "a direct answer used no tools"
        );
        assert_eq!(s.snapshot(Vec::new()).turns[1].tool_calls, 0);
    }

    #[test]
    fn a_finished_turn_leaves_a_baseline_for_the_next_diff() {
        let mut s = session();
        let run = s.begin("What is this?").unwrap();
        s.apply(run, AgentOutput::Text("A paper.".into()));
        let saved = s.finish(run).unwrap();
        let baseline = s.baseline().expect("a finished turn leaves a base");
        assert_eq!(
            baseline.text, saved.turns[0].context_description,
            "the base is the description history stores for that turn"
        );
        assert_eq!(baseline.app.as_deref(), Some("Preview"));
        assert_eq!(baseline.at, s.context.captured_at);
        assert!(!baseline.truncated);
    }

    #[test]
    fn a_new_conversation_or_resume_clears_the_baseline() {
        let mut s = session();
        let run = s.begin("What is this?").unwrap();
        s.apply(run, AgentOutput::Text("A paper.".into()));
        s.finish(run).unwrap();
        assert!(s.baseline().is_some());
        s.new_conversation();
        assert!(s.baseline().is_none(), "a new conversation has no base");

        let run = s.begin("And this?").unwrap();
        s.apply(run, AgentOutput::Text("A map.".into()));
        s.finish(run).unwrap();
        assert!(s.baseline().is_some());
        s.resume(Conversation::default());
        assert!(
            s.baseline().is_none(),
            "a resume starts without an in-memory base"
        );
    }

    #[test]
    fn a_usage_output_charges_the_ledger_and_shows_in_the_panel() {
        let mut s = session();
        let run = s.begin("What is this?").unwrap();
        assert!(s.set_usage_context(run, "test-model", 1, 400));
        s.apply(run, AgentOutput::Text("A paper.".into()));
        s.apply(
            run,
            AgentOutput::Usage {
                input_tokens: 812,
                output_tokens: 28,
            },
        );

        let shown = s.snapshot(Vec::new());
        let usage = shown.usage.expect("the panel shows the last real call");
        assert_eq!(usage.input_tokens, Some(812));
        assert_eq!(usage.output_tokens, Some(28));
        assert_eq!(usage.hour_calls, 1);
        assert_eq!(usage.hour_tokens, 840);

        let record = s.ledger().last().unwrap();
        assert_eq!(record.model.as_deref(), Some("test-model"));
        assert_eq!(record.mode, UsageMode::Dialogue);
        assert_eq!(record.trigger, UsageTrigger::Hotkey);
        assert_eq!(record.outcome, UsageOutcome::Spoke);
        assert_eq!(record.input_tokens, 812);
        assert_eq!(record.images, 1);
        assert_eq!(
            record.body_chars, 400,
            "the session records a length only, never text"
        );
    }

    #[test]
    fn a_usage_output_with_no_answer_counts_as_silence() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.apply(
            run,
            AgentOutput::Usage {
                input_tokens: 100,
                output_tokens: 0,
            },
        );

        let record = s.ledger().last().unwrap();
        assert_eq!(record.outcome, UsageOutcome::Silent);
        assert_eq!(s.snapshot(Vec::new()).usage.unwrap().hour_calls, 1);
    }

    #[test]
    fn a_tool_only_round_is_counted_as_tool_not_silence() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.note_round(run, 0);
        assert!(s.note_tool_call(run));
        assert!(s.charge_round(run, 0, 100, 20));
        s.note_round(run, 1);
        s.apply(run, AgentOutput::Text("Done.".into()));
        assert!(s.charge_round(run, 1, 100, 5));

        let outcomes: Vec<_> = s
            .ledger()
            .recent()
            .iter()
            .map(|record| record.outcome)
            .collect();
        assert_eq!(outcomes, vec![UsageOutcome::Tool, UsageOutcome::Spoke]);
        let bucket = s.ledger().bucket(
            crate::ledger::hour_start(SystemTime::now()),
            UsageMode::Dialogue,
        );
        assert_eq!(
            (bucket.tool, bucket.silent, bucket.spoke),
            (1, 0, 1),
            "a tool round is work, and only a round with no text and no tool is silent"
        );
    }

    #[test]
    fn whitespace_text_does_not_make_a_round_speak() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.note_round(run, 0);
        // Models often emit a newline before a tool block; that is not visible text.
        s.apply(run, AgentOutput::Text("\n".into()));
        assert!(s.note_tool_call(run));
        assert!(s.charge_round(run, 0, 100, 20));
        assert_eq!(s.ledger().last().unwrap().outcome, UsageOutcome::Tool);

        s.note_round(run, 1);
        s.apply(run, AgentOutput::Text(" \n\t".into()));
        assert!(s.charge_round(run, 1, 100, 1));
        assert_eq!(s.ledger().last().unwrap().outcome, UsageOutcome::Silent);
    }

    #[test]
    fn a_provider_error_charges_one_error_record_without_tokens() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        assert!(s.set_usage_context(run, "test-model", 2, 50));

        assert!(s.charge_provider_error(run, 0));
        let record = s.ledger().last().unwrap();
        assert_eq!(record.outcome, UsageOutcome::Error);
        assert_eq!((record.input_tokens, record.output_tokens), (0, 0));
        assert_eq!(record.model.as_deref(), Some("test-model"));
        assert_eq!(record.images, 2);
        assert_eq!(record.body_chars, 50);

        let usage = s.snapshot(Vec::new()).usage.unwrap();
        assert_eq!(usage.hour_calls, 1);
        assert_eq!(usage.hour_tokens, 0);
        assert_eq!(
            usage.input_tokens, None,
            "a failed call is not shown as a free call"
        );
        assert!(s.fail(run, "boom".into()));
    }

    #[test]
    fn a_repeated_usage_output_is_counted_once() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        for (input, output) in [(100, 10), (100, 12)] {
            s.apply(
                run,
                AgentOutput::Usage {
                    input_tokens: input,
                    output_tokens: output,
                },
            );
        }

        assert_eq!(s.ledger().recent().len(), 1);
        let usage = s.snapshot(Vec::new()).usage.unwrap();
        assert_eq!(usage.hour_calls, 1);
        assert_eq!(usage.hour_tokens, 110, "the first report is the call");
    }

    #[test]
    fn two_rounds_charge_once_each_and_a_replayed_round_is_ignored() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        assert!(s.charge_round(run, 0, 100, 10));
        assert!(s.charge_round(run, 1, 200, 20));
        assert!(
            !s.charge_round(run, 1, 999, 99),
            "a replayed usage for the same round is not billed twice"
        );
        assert!(
            !s.charge_round(run + 1, 2, 1, 1),
            "an abandoned run charges nothing"
        );

        assert_eq!(s.ledger().recent().len(), 2);
        assert_eq!(s.snapshot(Vec::new()).usage.unwrap().hour_tokens, 330);
    }

    #[test]
    fn a_provider_error_after_usage_is_not_counted_twice() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.apply(
            run,
            AgentOutput::Usage {
                input_tokens: 10,
                output_tokens: 2,
            },
        );
        assert!(!s.charge_provider_error(run, 0));
        assert_eq!(s.snapshot(Vec::new()).usage.unwrap().hour_calls, 1);
    }

    #[test]
    fn a_provider_error_in_a_later_round_is_charged() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        assert!(s.charge_round(run, 0, 100, 10));
        assert!(
            s.charge_provider_error(run, 1),
            "a failure in a later round is a call the ledger missed"
        );
        assert!(
            !s.charge_provider_error(run, 1),
            "the same round is not billed twice"
        );
        assert!(
            !s.charge_provider_error(run, 0),
            "a round that already reported usage is not an error call"
        );

        assert_eq!(s.ledger().recent().len(), 2);
        let usage = s.snapshot(Vec::new()).usage.unwrap();
        assert_eq!(usage.hour_calls, 2);
        assert_eq!(usage.hour_tokens, 110);
    }

    #[test]
    fn a_restarted_hour_shows_its_totals_without_a_last_call() {
        let dir = std::env::temp_dir().join(format!(
            "tweakie-session-usage-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.sqlite3");
        {
            let (mut ledger, issues) = Ledger::open(&path);
            assert!(issues.is_empty(), "{issues:?}");
            ledger.charge(UsageRecord {
                at: SystemTime::now(),
                mode: UsageMode::Dialogue,
                input_tokens: 10,
                output_tokens: 2,
                outcome: UsageOutcome::Spoke,
                ..UsageRecord::default()
            });
        }

        let (ledger, issues) = Ledger::open(&path);
        assert!(issues.is_empty(), "{issues:?}");
        let s = Session::with_ledger(ledger);
        let usage = s
            .snapshot(Vec::new())
            .usage
            .expect("the persisted hour is worth showing");
        assert_eq!(usage.hour_calls, 1);
        assert_eq!(usage.hour_tokens, 12);
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (None, None),
            "details are memory only, so no last call is claimed after a restart"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn setting_usage_context_for_an_abandoned_run_is_refused() {
        let mut s = session();
        let old = s.begin("old").unwrap();
        s.cancel();
        let fresh = s.begin("new").unwrap();

        assert!(!s.set_usage_context(old, "stale", 9, 900));
        assert!(s.set_usage_context(fresh, "fresh", 1, 10));
        s.apply(
            fresh,
            AgentOutput::Usage {
                input_tokens: 100,
                output_tokens: 5,
            },
        );

        let record = s.ledger().last().unwrap();
        assert_eq!(record.model.as_deref(), Some("fresh"));
        assert_eq!(record.images, 1);
        assert_eq!(record.body_chars, 10);
    }

    #[test]
    fn usage_does_not_survive_a_memory_ledger_but_the_session_keeps_it() {
        let mut s = session();
        let run = s.begin("q").unwrap();
        s.apply(run, AgentOutput::Text("answer".into()));
        s.apply(
            run,
            AgentOutput::Usage {
                input_tokens: 10,
                output_tokens: 2,
            },
        );
        // A new conversation is not a new ledger: the run's cost stays visible.
        s.new_conversation();
        assert_eq!(s.snapshot(Vec::new()).usage.unwrap().input_tokens, Some(10));
    }

    #[test]
    fn a_failed_turn_keeps_the_last_finished_baseline() {
        let mut s = session();
        let run = s.begin("first").unwrap();
        s.apply(run, AgentOutput::Text("one".into()));
        s.finish(run).unwrap();
        let base = s.baseline().unwrap();
        let run = s.begin("second").unwrap();
        assert!(s.fail(run, "the agent failed".into()));
        assert_eq!(
            s.baseline(),
            Some(base),
            "the stored history still ends at the finished turn"
        );
    }

    fn retained_read(body: &str) -> RetainedRead {
        RetainedRead {
            evidence: vec![contracts::Evidence {
                handle: contracts::EvidenceHandle("read-1".into()),
                tier: contracts::Tier::Text,
                content: contracts::EvidenceContent::Text(body.into()),
                provenance: contracts::Provenance {
                    tool: "webpage_reader".into(),
                    source: Some("https://example.com/article".into()),
                    at: SystemTime::now(),
                    method: contracts::CaptureMethod::Sensor,
                    confidence: contracts::Confidence::High,
                },
                trust: contracts::Trust::Untrusted,
                redaction: contracts::Redaction {
                    status: contracts::RedactionStatus::None,
                },
                cost: contracts::Budget::default(),
                estimate_tokens: None,
            }],
            issues: vec![contracts::Issue::new(
                contracts::IssueKind::Downgraded,
                "the reader skipped a sidebar",
            )],
        }
    }

    fn reader_part(body: &str) -> contracts::ReaderPart {
        contracts::ReaderPart {
            tool: "webpage_reader".into(),
            locator: ("url".into(), "https://example.com/article".into()),
            position: Vec::new(),
            attention: Vec::new(),
            freshness: contracts::Freshness::Live,
            body: body.into(),
            total_chars: body.chars().count(),
            truncated: false,
            anchor: contracts::BodyAnchor::Head,
        }
    }

    fn image_part() -> contracts::ImagePart {
        contracts::ImagePart {
            media: contracts::MediaRef {
                id: "screen".into(),
                kind: contracts::MediaKind::Screenshot,
                location: contracts::MediaLocation::Memory,
                ttl: None,
                size_bytes: 3,
                created_at: SystemTime::now(),
                issues: Vec::new(),
            },
            width: 100,
            height: 100,
            display: 0,
            region: contracts::ImageRegion::FullDisplay,
            cursor: None,
            reason: contracts::ImageReason::TextTooShort,
            consent: contracts::ImageConsent::Fallback,
        }
    }

    #[test]
    fn a_retained_read_lives_for_the_conversation_and_drops_at_every_clearing_point() {
        let read = retained_read("the body");
        let mut s = session();
        let run = s.begin("Who wrote this?").unwrap();
        s.retain_read(read.clone());
        s.apply(run, AgentOutput::Text("The author.".into()));
        s.finish(run).unwrap();
        assert_eq!(
            s.retained_read(),
            Some(&read),
            "the end of a turn keeps the read for a follow-up"
        );

        let follow = s.begin("When was it written?").unwrap();
        s.apply(follow, AgentOutput::Text("In May.".into()));
        s.finish(follow).unwrap();
        assert_eq!(
            s.retained_read(),
            Some(&read),
            "follow-up turns keep it too"
        );

        s.cancel();
        assert!(s.retained_read().is_none(), "cancel drops it");

        s.retain_read(read.clone());
        s.new_conversation();
        assert!(
            s.retained_read().is_none(),
            "a new conversation starts without one"
        );

        s.retain_read(read.clone());
        s.reset(ContextPacket::default());
        assert!(s.retained_read().is_none(), "a new look starts without one");

        s.retain_read(read.clone());
        s.resume(Conversation::default());
        assert!(
            s.retained_read().is_none(),
            "a resumed conversation never inherits one"
        );

        s.retain_read(read.clone());
        s.clear_for_policy_change();
        assert!(s.retained_read().is_none(), "a policy change drops it");

        s.retain_read(read);
        s.clear_retained_read();
        assert!(
            s.retained_read().is_none(),
            "a reader policy change drops it"
        );
    }

    #[test]
    fn replace_look_keeps_the_conversation_and_tails_but_drops_the_old_look() {
        let mut s = Session::default();
        s.reset_with_payload(
            ContextPacket {
                app_name: Some("Old".into()),
                ..Default::default()
            },
            AttentionClip::default(),
            ContextPayload {
                reader: Some(reader_part("old look body")),
                image: Some(image_part()),
                ..ContextPayload::default()
            },
        );
        s.retain_read(retained_read("old look body"));
        let run = s.begin("What is this?").unwrap();
        s.apply(run, AgentOutput::Text("An answer.".into()));
        s.finish(run).unwrap();
        s.context.post_tail = Some(AttentionTail {
            kind: TailKind::Post,
            left_at: SystemTime::now(),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        });
        let epoch = s.read_epoch();

        s.replace_look(
            ContextPacket {
                app_name: Some("New".into()),
                ..Default::default()
            },
            AttentionClip::default(),
            ContextPayload::default(),
        );

        assert_eq!(s.context().app_name.as_deref(), Some("New"));
        assert_eq!(
            s.context().post_tail.as_ref().map(|tail| tail.kind),
            Some(TailKind::Post),
            "the previous turn's post tail stays with the conversation"
        );
        let payload = s.payload_mut().unwrap();
        assert!(payload.reader.is_none(), "the old look's reader goes");
        assert_eq!(
            payload.recorder.tail.as_ref().map(|tail| tail.kind),
            Some(TailKind::Post),
            "the payload mirrors the kept tail"
        );
        assert!(payload.image.is_none());
        assert!(s.retained_read().is_none());
        assert!(s.look_image().is_none());
        assert_ne!(s.read_epoch(), epoch, "an in-flight old read is refused");
        assert_eq!(
            s.snapshot(Vec::new()).turns.len(),
            1,
            "the conversation stays"
        );
        assert!(!s.is_busy());
    }

    #[test]
    fn a_finished_turn_persists_no_reader_body() {
        const BODY: &str = "reader-body-secret-590";
        let mut s = Session::default();
        s.reset_with_payload(
            ContextPacket {
                app_name: Some("Preview".into()),
                screenshot_jpeg: Some(vec![0xAB, 0xCD]),
                ..Default::default()
            },
            AttentionClip::default(),
            ContextPayload {
                reader: Some(reader_part(BODY)),
                ..ContextPayload::default()
            },
        );
        s.retain_read(retained_read(BODY));
        let run = s.begin("What is this?").unwrap();
        s.apply(run, AgentOutput::Text("A paper.".into()));
        let saved = s.finish(run).unwrap();

        assert!(!saved.turns[0].context_description.contains(BODY));
        assert!(!serde_json::to_string(&saved).unwrap().contains(BODY));
        assert_eq!(
            s.snapshot(Vec::new())
                .context
                .reader
                .map(|reader| reader.body_chars),
            Some(BODY.chars().count()),
            "the panel still shows the read from memory"
        );

        let unique = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "tweakie-reader-history-{}-{unique}.sqlite3",
            std::process::id()
        ));
        let mut store = ConversationStore::open(&path);
        store.save(&saved).unwrap();
        drop(store);
        let raw = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        std::fs::remove_file(&path).unwrap();
        for suffix in ["-wal", "-shm"] {
            let sidecar = path.with_file_name(format!(
                "{}{suffix}",
                path.file_name().unwrap().to_string_lossy()
            ));
            let _ = std::fs::remove_file(sidecar);
        }
        assert!(!raw.contains(BODY), "the reader body leaked to disk: {raw}");
    }

    #[test]
    fn the_panel_reader_and_screenshot_state_follow_the_payload() {
        let mut s = Session::default();
        s.reset_with_payload(
            ContextPacket {
                app_name: Some("Preview".into()),
                screenshot_jpeg: Some(vec![1, 2, 3]),
                ..Default::default()
            },
            AttentionClip::default(),
            ContextPayload {
                reader: Some(reader_part("the body")),
                image: Some(image_part()),
                ..ContextPayload::default()
            },
        );
        let shown = s.snapshot(Vec::new());
        assert!(shown.context.screenshot, "a kept image shows on the panel");
        assert_eq!(
            shown.context.reader.as_ref().map(|r| r.body_chars),
            Some("the body".chars().count())
        );

        s.payload_mut().unwrap().image = None;
        let shown = s.snapshot(Vec::new());
        assert!(
            !shown.context.screenshot,
            "a payload image cleared before submit is not claimed as attached"
        );
        assert_eq!(
            shown.context.reader.as_ref().map(|r| r.body_chars),
            Some("the body".chars().count()),
            "a follow-up keeps the reader summary"
        );

        s.payload_mut().unwrap().reader = None;
        let shown = s.snapshot(Vec::new());
        assert!(
            shown.context.reader.is_none(),
            "a request without a reader body clears the reader summary"
        );
    }

    #[test]
    fn a_kept_image_without_a_media_ref_still_shows_on_the_panel() {
        let mut s = Session::default();
        s.reset_with_payload(
            ContextPacket {
                screenshot_jpeg: Some(vec![1, 2, 3]),
                ..Default::default()
            },
            AttentionClip::default(),
            ContextPayload::default(),
        );
        assert!(!s.snapshot(Vec::new()).context.screenshot);

        s.set_image_kept(true);
        assert!(
            s.snapshot(Vec::new()).context.screenshot,
            "the request kept the packet's screenshot even without a media ref"
        );
        s.set_image_kept(false);
        assert!(!s.snapshot(Vec::new()).context.screenshot);
    }

    #[test]
    fn clearing_the_retained_read_clears_the_payload_reader_mirror_and_its_notes() {
        let mut s = Session::default();
        let read = retained_read("the body");
        let note = read.issues[0].message.clone();
        s.reset_with_payload(
            ContextPacket::default(),
            AttentionClip::default(),
            ContextPayload {
                sensors: contracts::SensorsPart {
                    capture_issues: vec![note.clone(), "screen permission denied".into()],
                    ..Default::default()
                },
                reader: Some(reader_part("the body")),
                ..ContextPayload::default()
            },
        );
        assert!(s.snapshot(Vec::new()).context.reader.is_some());

        s.retain_read(read.clone());
        s.clear_retained_read();
        let shown = s.snapshot(Vec::new());
        assert!(
            shown.context.reader.is_none(),
            "the next request carries no reader, so the panel shows none"
        );
        assert_eq!(
            shown.context.issues,
            vec!["screen permission denied".to_string()]
        );

        s.retain_read(read);
        s.cancel();
        let shown = s.snapshot(Vec::new());
        assert!(
            shown.context.reader.is_none(),
            "cancel drops the mirror too"
        );
    }

    #[test]
    fn clearing_before_a_retained_read_still_drops_the_reader_mirror_and_its_notes() {
        let note = "document_reader skipped: live document text was read";
        for clear in ["policy", "cancel"] {
            let mut s = Session::default();
            s.reset_with_payload(
                ContextPacket::default(),
                AttentionClip::default(),
                ContextPayload {
                    sensors: contracts::SensorsPart {
                        capture_issues: vec![note.into(), "screen permission denied".into()],
                        ..Default::default()
                    },
                    reader: Some(reader_part("the body")),
                    ..Default::default()
                },
            );
            s.note_reader_issues(&[contracts::Issue::new(
                contracts::IssueKind::Downgraded,
                note,
            )]);
            assert!(s.retained_read().is_none());
            match clear {
                "policy" => s.clear_retained_read(),
                _ => s.cancel(),
            }
            let shown = s.snapshot(Vec::new());
            assert!(shown.context.reader.is_none(), "mirror cleared by {clear}");
            assert_eq!(
                shown.context.issues,
                vec!["screen permission denied".to_string()],
                "reader notes cleared by {clear}"
            );
        }
    }

    #[test]
    fn an_in_flight_submit_cannot_retain_a_read_after_a_policy_change() {
        let mut s = session();
        let epoch = s.read_epoch();
        let read = retained_read("old-policy body");
        assert!(s.retain_read_if(epoch, read.clone()));

        s.clear_retained_read();
        assert!(
            !s.retain_read_if(epoch, read),
            "the old-policy epoch is stale after the change"
        );
        assert!(s.retained_read().is_none());
    }
}
