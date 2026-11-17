//! The ask panel's model: one conversation about the screen captured when the panel opened.
//! Port of `AskModel` in `AskPanel.swift`, without any UI so it can be tested.

use std::sync::Arc;

use contracts::{
    AttentionClip, AttentionTail, ContextBundle, ContextPacket, ContextSummary, TailKind,
};
use media_manager::api::{Conversation, ConversationTurn};
use model_call::api::{AgentOutput, AskRequest};
use serde::Serialize;

use crate::diff::DiffBaseline;

#[derive(Debug, Default)]
pub struct Session {
    context: ContextPacket,
    /// The rolling buffer's clip taken before any Tweakie UI appeared, for the hunt's Attention
    /// step (#4, slice D). Empty when the recorder was off or the app had none. Shared, because
    /// it can hold the recorder's frames (up to ~15 MB) and a submit must not copy them.
    clip: Arc<AttentionClip>,
    /// What the user did right after asking, once the tail settles. It is not part of the packet:
    /// it becomes `ContextBundle::return_tail` of this turn's request (#4, slice D).
    return_tail: Option<AttentionTail>,
    conversation: Conversation,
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
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TurnView {
    pub question: String,
    pub answer: String,
}

impl Session {
    /// Opens a new conversation about `context`.
    pub fn reset(&mut self, context: ContextPacket) {
        self.reset_with_clip(context, AttentionClip::default());
    }

    /// Opens a new conversation about `context`, keeping the clip the hunt's Attention step reads.
    pub fn reset_with_clip(&mut self, context: ContextPacket, clip: AttentionClip) {
        self.context = context;
        self.clip = Arc::new(clip);
        self.new_conversation();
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

    pub fn new_conversation(&mut self) {
        self.resume(Conversation::default());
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
        self.conversation = conversation;
        self.read_only = false;
        // A resumed conversation has no in-memory base (the baseline is never written to disk),
        // and a new one has none either: the first turn sends the full text (#4, slice F).
        self.baseline = None;
        self.clear_pending();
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
                self.return_tail = Some(tail);
            }
            TailKind::Post => self.context.post_tail = Some(tail),
        }
        true
    }

    /// Abandons the running answer, if any.
    pub fn cancel(&mut self) {
        self.run += 1;
        if self.busy {
            self.clear_pending();
        }
    }

    fn clear_pending(&mut self) {
        self.pending = None;
        self.answer.clear();
        self.status = None;
        self.error = None;
        self.busy = false;
        self.clear_tails();
    }

    /// Tails belong to one turn: a return tail to the ask that captured it, a post tail to the
    /// turn that consumes it. Neither carries into a later request, and neither stays in memory
    /// once the turn ends, failed or not.
    fn clear_tails(&mut self) {
        self.return_tail = None;
        self.context.return_tail = None;
        self.context.post_tail = None;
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
                self.answer += &chunk;
            }
            AgentOutput::Status(status) => self.status = Some(status),
            // The panel does not show cost; the use-case runner records it.
            AgentOutput::Usage { .. } => {}
        }
        true
    }

    /// Ends run `run` successfully. Returns the conversation to save.
    pub fn finish(&mut self, run: u64) -> Option<Conversation> {
        if run != self.run || !self.busy {
            return None;
        }
        let question = self.pending.take().unwrap_or_default();
        let answer = std::mem::take(&mut self.answer);
        self.conversation.turns.push(ConversationTurn::new(
            question,
            answer,
            &self.context.describe_for_history(),
        ));
        // Only a finished turn leaves a base: the history stores this turn's description, so the
        // next request's diff can count on the model having it (#4, slice F).
        self.baseline = Some(DiffBaseline::of(&self.context));
        self.clear_pending();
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
        true
    }

    pub fn snapshot(&self, notes: Vec<String>) -> PanelState {
        PanelState {
            chip: self.context.chip_summary(),
            context: self.context.summary(),
            notes,
            turns: self
                .conversation
                .turns
                .iter()
                .map(|t| TurnView {
                    question: t.question.clone(),
                    answer: t.answer.clone(),
                })
                .collect(),
            pending: self.pending.clone(),
            answer: self.answer.clone(),
            status: self.status.clone(),
            error: self.error.clone(),
            busy: self.busy,
            read_only: self.read_only,
            // The session does not own provider configuration; `App::panel_snapshot` fills this.
            vision: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use contracts::{
        AttentionEvent, AttentionEventKind, AttentionTail, EarlierFrame, FocusTarget, Frame,
        FrameTier, TailKind,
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
        assert!(value["context"]["issues"].is_array());
        assert!(value.get("read_only").is_none(), "the page reads camelCase");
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
}
