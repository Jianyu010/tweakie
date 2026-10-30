//! The ask panel's model: one conversation about the screen captured when the panel opened.
//! Port of `AskModel` in `AskPanel.swift`, without any UI so it can be tested.

use serde::Serialize;
use tweakie_agent_bridge::api::{AgentOutput, AskRequest};
use tweakie_contracts::{AttentionTail, ContextPacket, TailKind};
use tweakie_store::api::{Conversation, ConversationTurn};

#[derive(Debug, Default)]
pub struct Session {
    context: ContextPacket,
    conversation: Conversation,
    /// The question being answered (or that failed), shown below the finished turns.
    pending: Option<String>,
    answer: String,
    status: Option<String>,
    error: Option<String>,
    busy: bool,
    /// Bumped whenever a run starts or is abandoned, so late output from it is dropped.
    run: u64,
}

/// Everything the panel shows. Sent whole on every change; answers are small.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PanelState {
    pub chip: String,
    pub notes: Vec<String>,
    pub turns: Vec<TurnView>,
    pub pending: Option<String>,
    pub answer: String,
    pub status: Option<String>,
    pub error: Option<String>,
    pub busy: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TurnView {
    pub question: String,
    pub answer: String,
}

impl Session {
    /// Opens a new conversation about `context`.
    pub fn reset(&mut self, context: ContextPacket) {
        self.context = context;
        self.new_conversation();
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

    /// Continues a past conversation: new questions are sent with its turns and the current
    /// screen.
    pub fn resume(&mut self, conversation: Conversation) {
        self.cancel();
        self.conversation = conversation;
        self.clear_pending();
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
            TailKind::Return => self.context.return_tail = Some(tail),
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
        self.context.return_tail = None;
        self.context.post_tail = None;
    }

    /// Starts answering `question` and returns the run id, or `None` when the question is empty
    /// or an answer is already coming. The request is built by [`Self::request`] once the tails
    /// that arrive during the grace are attached, so the bundle carries them.
    pub fn begin(&mut self, question: &str) -> Option<u64> {
        let question = question.trim();
        if question.is_empty() || self.busy {
            return None;
        }
        self.run += 1;
        self.clear_pending();
        self.pending = Some(question.to_owned());
        self.busy = true;
        Some(self.run)
    }

    /// The request to send for run `run`, with the context and tails as they are now, or `None`
    /// when that run was abandoned or has not started.
    pub fn request(&self, run: u64) -> Option<AskRequest> {
        if run != self.run || !self.busy {
            return None;
        }
        Some(AskRequest {
            question: self.pending.clone()?,
            // The Quick lane has no hunt yet: the packet's own items are the bundle (#12).
            bundle: tweakie_hunter::api::v0_bundle(&self.context),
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
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use tweakie_contracts::{
        AttentionEvent, AttentionEventKind, AttentionTail, EarlierFrame, FocusTarget, Frame,
        FrameTier, TailKind,
    };
    use tweakie_store::api::ConversationStore;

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

    #[test]
    fn a_policy_change_clears_context_history_and_the_running_request() {
        let mut s = session();
        let run = s.begin("What is this?").unwrap();
        assert!(s.request(run).is_some());

        s.clear_for_policy_change();
        assert!(s.request(run).is_none());
        assert!(s.snapshot(Vec::new()).turns.is_empty());

        let next = s.begin("Ask again").unwrap();
        let request = s.request(next).unwrap();
        assert!(request.history.is_empty());
        assert!(!s.snapshot(Vec::new()).chip.contains("Preview"));
    }

    #[test]
    fn a_tail_never_carries_into_the_next_request() {
        let tail = AttentionTail {
            kind: TailKind::Return,
            left_at: SystemTime::now(),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        };
        let mut s = session();
        s.context.return_tail = Some(tail.clone());
        s.context.post_tail = Some(tail);
        let run = s.begin("Next?").unwrap();
        let next = s.request(run).unwrap();
        assert!(
            !next
                .bundle
                .evidence
                .iter()
                .any(|e| e.provenance.tool == "attention_tail"),
            "no tail item in the next request"
        );
        s.cancel();

        // The finish path clears them from the session too.
        s.context.return_tail = Some(AttentionTail {
            kind: TailKind::Return,
            left_at: SystemTime::now(),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        });
        let run = s.begin("One more?").unwrap();
        s.apply(
            run,
            tweakie_agent_bridge::api::AgentOutput::Text("ok".into()),
        );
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
        let req = s.request(run).unwrap();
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
        let follow_up = s.request(run).unwrap();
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
        assert_eq!(s.request(run).unwrap().history.len(), 1);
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
            "tweakie-history-{}-{unique}.json",
            std::process::id()
        ));
        let mut store = ConversationStore::open(&path);
        store.save(&saved).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        // Remove before asserting, so a failure never leaves the synthetic history behind. The
        // store holds no open handle, but dropping it first keeps the delete valid on Windows.
        drop(store);
        std::fs::remove_file(&path).unwrap();
        for secret in ["SecretBank", "Statement", "Account number", "jpeg"] {
            assert!(!raw.contains(secret), "{secret} leaked to disk: {raw}");
        }
    }
}
