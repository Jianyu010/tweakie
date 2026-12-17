//! The bounded agent-run state machine (#430): rounds, tool calls, limits and finalization.
//!
//! Pure by design: it owns no provider, no tool, no I/O and no clock. The caller pumps one
//! stream per round, feeds every item to [`AgentRun::observe`], executes the tool the run asks
//! for, and calls [`AgentRun::complete_tool`] with the result. Elapsed time is passed in, so
//! tests are deterministic.
//!
//! The loop is bounded on four axes — rounds, tool calls, wall time and tokens — plus repeated
//! identical calls. Reaching any of them closes the tools and adds one forced final round with
//! an "answer with what you have" notice; the streamed text is never discarded.

use std::sync::Arc;
use std::time::Duration;

use contracts::{
    Budget, ContextBundle, EditMode, Issue, IssueKind, ModelMode, TargetModel, ToolCall,
    ToolResult, TweakieTool,
};
use media_manager::api::ConversationTurn;
use model_call::api::{
    AgentMessage, AgentOutput, AgentRound, AgentToolSpec, AskRequest, ToolSupport,
};

/// The forced final round's fallback instruction: spent budget, answer from what is known.
pub const FINAL_ROUND_NOTICE: &str =
    "The tool budget is spent. Answer with what you have; do not call tools.";

/// The forced final round's instruction when the round cap fired (not a spent tool budget).
pub const ROUND_LIMIT_NOTICE: &str =
    "The run reached its round limit. Answer with what you have; do not call tools.";

/// The forced final round's instruction when the tool-call cap fired.
pub const TOOL_LIMIT_NOTICE: &str =
    "The run reached its tool-call limit. Answer with what you have; do not call tools.";

/// The forced final round's instruction when the wall-clock limit fired.
pub const TIME_LIMIT_NOTICE: &str =
    "The run reached its time limit. Answer with what you have; do not call tools.";

/// The forced final round's instruction when the token budget ran out.
pub const TOKEN_LIMIT_NOTICE: &str =
    "The run reached its token budget. Answer with what you have; do not call tools.";

/// The forced final round's instruction when the same call was refused as a repeat.
pub const REPEATED_TOOL_NOTICE: &str = "The same tool call was repeated and will not run \
                                         again. Answer with what you have; do not call tools.";

/// The closing round after the run's one write (P6, #502): the effect may still be waiting for
/// the user, so the model answers rather than chaining another write.
pub const ACTION_NOTICE: &str = "The run's one write is spent or waiting for the user. Answer \
                                 with what you have; do not call tools.";

/// The system-prompt guidance for a round that offers Tweakie's tools. The tool descriptions
/// state each tool's fields; this states which route to take and what costs a call.
pub const TOOL_GUIDANCE: &str = "Tools are available. Use them instead of guessing or asking \
the user to do the work for you. This ask is bound to a workspace (an app window, document or \
page). For a bound document or page, use the content tools: content.read, then content.edit. \
The desktop tools are the fallback for apps without a content adapter. workspace.current is \
optional: content.read and content.edit already target this ask's workspace, so call it only \
when you need the workspace id, the selection or caret metadata, or the supported actions.

To change text, call content.read once, then call content.edit with mode=apply using a node's \
ref unchanged, with the op and value you want; no version needs to be copied. target=page \
finds the text in the document; target=paragraph reads only the paragraph the caret is in, \
which may be empty. A collapsed selection has no text to read, and the empty selection falls \
back to the page; do not call content.read for a selection you know is empty. If the user has \
not said what text to write, ask them instead of calling a tool. Do not repeat a read you \
already have. A successful or waiting apply ends the run. Each tool result reports how many \
tool calls remain in this run; when none remain, answer with what you have.";

/// Does this call write outside the conversation? `desktop.act` and `content.edit(mode=apply)`
/// share the run's one-write budget (#502); reads, proposals and drafts do not.
fn is_write_tool(tool: &TweakieTool) -> bool {
    match tool {
        TweakieTool::DesktopAct { .. } | TweakieTool::DesktopActBatch { .. } => true,
        TweakieTool::ContentEdit { request } => request.mode == EditMode::Apply,
        _ => false,
    }
}

/// Whether a write call's result means the run's one write is spent or waiting: an applied
/// action, one awaiting the user, an applied content edit (its evidence is written only on
/// success), or an apply waiting on the authorization card. A pure refusal leaves it unspent,
/// so the model can correct the request and retry within the run instead of the run closing as
/// if something had been written.
fn write_completed(tool: &TweakieTool, result: &ToolResult) -> bool {
    match tool {
        TweakieTool::DesktopAct { .. } | TweakieTool::DesktopActBatch { .. } => {
            result.action.as_ref().is_some_and(|summary| {
                summary.dispatched || summary.needs_confirmation || summary.needs_authorization
            })
        }
        // Applied edits carry evidence; one waiting for the panel is marked in the summary.
        TweakieTool::ContentEdit { .. } => {
            result
                .action
                .as_ref()
                .is_some_and(|summary| summary.needs_authorization)
                || !result.bundle.evidence.is_empty()
        }
        _ => false,
    }
}

/// Where the run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    AwaitingModel,
    AwaitingTool,
    /// A limit closed the tools; one final round is still to be sent (or is in flight).
    Finalizing,
    Done,
    Failed,
    Cancelled,
}

/// What the caller must apply after an input or an event.
#[derive(Debug, Clone, PartialEq)]
pub enum RunStep {
    Text(String),
    Status(String),
    Usage {
        round: u32,
        input_tokens: u64,
        output_tokens: u64,
    },
    ToolCall(ToolCall),
    /// A note about the run itself (the degraded single-turn mode), not an answer.
    Issue(Issue),
    Finalize {
        reason: FinalizeReason,
        /// The round's model output ended in a tool call the run would not execute, so the
        /// round still counts as tool work even though no `ToolCall` step follows (#546 F4).
        refused_call: bool,
    },
    Done,
    Failed(Issue),
    Cancelled(CancelReason),
}

/// Why the tools closed and a final round was forced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizeReason {
    RoundLimit,
    ToolLimit,
    WallLimit,
    TokenLimit,
    RepeatedTool,
    PolicyChanged,
    /// The run's one action is done; no second action follows in the same run (P6).
    ActionUsed,
}

/// Why the run stopped without a final round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    NewAsk,
    PanelClosed,
    PolicyChanged,
}

/// The loop's ceilings. `Budget::actions` is the first source for the tool-call cap; the
/// defaults fill the rest (#430).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLimits {
    /// Normal model rounds, not counting the forced final round.
    pub max_rounds: u32,
    pub max_tool_calls: u32,
    pub max_wall: Duration,
    /// Total input+output tokens across the run; `None` means no hard cap.
    pub max_tokens: Option<u64>,
}

impl RunLimits {
    /// The plan's budget wins where it has a value; defaults fill the rest.
    pub fn from_budget(budget: Budget) -> Self {
        Self {
            max_rounds: 6,
            max_tool_calls: budget.actions.unwrap_or(8),
            max_wall: budget.time.unwrap_or(Duration::from_secs(90)),
            max_tokens: budget.tokens.or(Some(64_000)),
        }
    }
}

impl Default for RunLimits {
    fn default() -> Self {
        Self::from_budget(Budget::default())
    }
}

/// One bounded agent run.
pub struct AgentRun {
    state: RunState,
    question: String,
    bundle: Arc<ContextBundle>,
    history: Arc<Vec<ConversationTurn>>,
    messages: Vec<AgentMessage>,
    tools: Vec<AgentToolSpec>,
    target: TargetModel,
    limits: RunLimits,
    round: u32,
    tool_calls_used: u32,
    total_tokens: u64,
    usage_seen: bool,
    round_text: String,
    pending_call: Option<ToolCall>,
    last_tool: Option<TweakieTool>,
    repeat_run: u32,
    tools_closed: bool,
    final_sent: bool,
    /// The limit that closed the tools, so the closing notice names the real reason.
    final_reason: Option<FinalizeReason>,
    /// The run's one write — `desktop.act` or `content.edit(mode=apply)` — is spent or waiting
    /// for the user (#502). Set when a write completes, not when it is asked for: a refused
    /// write spends nothing. A second write is refused and the tools close when it completes;
    /// `propose` reads and stays free.
    write_used: bool,
}

impl AgentRun {
    /// Starts a run. The returned steps carry any degradation note: an `AgentLoop` request on
    /// a provider that cannot take Tweakie's tools becomes a single turn and says why, rather
    /// than silently upgrading.
    pub fn start(
        request: AskRequest,
        mode: ModelMode,
        support: ToolSupport,
        target: TargetModel,
        limits: RunLimits,
        tools: Vec<AgentToolSpec>,
    ) -> (Self, Vec<RunStep>) {
        let mut run = Self {
            state: RunState::AwaitingModel,
            question: request.question,
            bundle: Arc::new(request.bundle),
            history: Arc::new(request.history),
            messages: Vec::new(),
            tools,
            target,
            limits,
            round: 0,
            tool_calls_used: 0,
            total_tokens: 0,
            usage_seen: false,
            round_text: String::new(),
            pending_call: None,
            last_tool: None,
            repeat_run: 0,
            tools_closed: false,
            final_sent: false,
            final_reason: None,
            write_used: false,
        };
        let mut steps = Vec::new();
        if mode != ModelMode::AgentLoop {
            run.degrade_single_turn(1);
        } else {
            match support {
                ToolSupport::TweakieTools => {}
                ToolSupport::BackendOnly => {
                    steps.push(RunStep::Issue(Issue::new(
                        IssueKind::Unsupported,
                        "this provider's tools are its own; it cannot run Tweakie's tool loop, \
                         answering single-turn",
                    )));
                    run.degrade_single_turn(1);
                }
                ToolSupport::Unsupported => {
                    steps.push(RunStep::Issue(Issue::new(
                        IssueKind::Unsupported,
                        "this provider cannot run Tweakie's tool loop; answering single-turn",
                    )));
                    run.degrade_single_turn(1);
                }
            }
        }
        (run, steps)
    }

    fn degrade_single_turn(&mut self, rounds: u32) {
        self.tools.clear();
        self.limits.max_rounds = rounds;
    }

    /// The next round to send, or `None` when none may be sent. Every round carries the initial
    /// bundle and history, because the provider APIs are stateless: a later round re-sends the
    /// captured context beside the accumulated tool messages. The copies share the run's `Arc`s.
    /// The forced final round carries no tools and the closing notice.
    pub fn take_round(&mut self) -> Option<AgentRound> {
        if !matches!(self.state, RunState::AwaitingModel | RunState::Finalizing) {
            return None;
        }
        if self.tools_closed {
            if self.final_sent {
                return None;
            }
        } else if self.round >= self.limits.max_rounds {
            // A normal round would exceed the round cap; the caller must `end_stream`.
            return None;
        }
        let offers_tools = !self.tools_closed && !self.tools.is_empty();
        let round = AgentRound {
            round: self.round,
            question: self.question.clone(),
            bundle: Some(Arc::clone(&self.bundle)),
            history: Some(Arc::clone(&self.history)),
            messages: Arc::new(self.messages.clone()),
            tools: Arc::new(if self.tools_closed {
                Vec::new()
            } else {
                self.tools.clone()
            }),
            guidance: offers_tools.then(|| self.tool_guidance()),
            notice: self.tools_closed.then(|| self.closing_notice()),
            // The first round has no tool result to carry the count; its guidance names the cap.
            tool_calls_remaining: (offers_tools && !self.messages.is_empty())
                .then(|| self.tool_calls_remaining()),
            target: self.target,
        };
        if self.tools_closed {
            self.final_sent = true;
        }
        self.round += 1;
        self.usage_seen = false;
        self.round_text.clear();
        Some(round)
    }

    /// Tool calls still executable from the start of the round about to be sent: the smaller of
    /// the call cap and the rounds that can still run a tool (the last normal round has no
    /// follow-up round left for a tool result).
    pub fn tool_calls_remaining(&self) -> u32 {
        if self.tools_closed {
            return 0;
        }
        let by_calls = self
            .limits
            .max_tool_calls
            .saturating_sub(self.tool_calls_used);
        let by_rounds = self
            .limits
            .max_rounds
            .saturating_sub(1)
            .saturating_sub(self.round);
        by_calls.min(by_rounds)
    }

    /// The guidance carried by a round that offers tools.
    fn tool_guidance(&self) -> String {
        let cap = self
            .limits
            .max_tool_calls
            .min(self.limits.max_rounds.saturating_sub(1));
        format!(
            "{TOOL_GUIDANCE}\n\nThis run allows at most {cap} tool call{} in total.",
            if cap == 1 { "" } else { "s" }
        )
    }

    /// The closing round's notice named after the limit that closed the tools.
    fn closing_notice(&self) -> String {
        if self.write_used {
            return ACTION_NOTICE.to_owned();
        }
        match self.final_reason {
            Some(FinalizeReason::RoundLimit) => ROUND_LIMIT_NOTICE,
            Some(FinalizeReason::ToolLimit) => TOOL_LIMIT_NOTICE,
            Some(FinalizeReason::WallLimit) => TIME_LIMIT_NOTICE,
            Some(FinalizeReason::TokenLimit) => TOKEN_LIMIT_NOTICE,
            Some(FinalizeReason::RepeatedTool) => REPEATED_TOOL_NOTICE,
            _ => FINAL_ROUND_NOTICE,
        }
        .to_owned()
    }

    /// Feeds one stream item. Items that arrive after the run ended are dropped.
    pub fn observe(&mut self, output: AgentOutput, elapsed: Duration) -> Vec<RunStep> {
        if matches!(
            self.state,
            RunState::Done | RunState::Failed | RunState::Cancelled
        ) {
            return Vec::new();
        }
        // Usage is charged in any still-open state, including `AwaitingTool`: providers report
        // the round's tokens at the end of the stream, after the tool call block (#437 F4).
        if let AgentOutput::Usage {
            input_tokens,
            output_tokens,
        } = output
        {
            // One usage record per round; a provider that reports again in the same stream must
            // not be counted twice (#430).
            if self.usage_seen {
                return Vec::new();
            }
            self.usage_seen = true;
            self.total_tokens += input_tokens + output_tokens;
            return vec![RunStep::Usage {
                round: self.round.saturating_sub(1),
                input_tokens,
                output_tokens,
            }];
        }
        // P2 runs one tool call per stream. A second call while the first is still awaiting its
        // result is answered with a note, not dropped silently: `tool_call`'s own pending guard
        // is unreachable once the state guard below would return (#432 review F5).
        if self.state == RunState::AwaitingTool && matches!(output, AgentOutput::ToolCall(_)) {
            return vec![RunStep::Issue(Issue::new(
                IssueKind::Unsupported,
                "one tool call per stream; the extra call is ignored",
            ))];
        }
        if !matches!(self.state, RunState::AwaitingModel | RunState::Finalizing) {
            return Vec::new();
        }
        match output {
            AgentOutput::Text(chunk) => {
                self.round_text += &chunk;
                vec![RunStep::Text(chunk)]
            }
            AgentOutput::Status(status) => vec![RunStep::Status(status)],
            // Handled above, before the state guard, so the match needs its arm only.
            AgentOutput::Usage { .. } => Vec::new(),
            AgentOutput::ToolCall(call) => self.tool_call(call, elapsed),
        }
    }

    fn tool_call(&mut self, call: ToolCall, elapsed: Duration) -> Vec<RunStep> {
        if self.pending_call.is_some() {
            return vec![RunStep::Issue(Issue::new(
                IssueKind::Unsupported,
                "one tool call per stream; the extra call is ignored",
            ))];
        }
        if call.id.0.trim().is_empty() {
            let issue = Issue::new(IssueKind::Failed, "the tool call has no id");
            self.state = RunState::Failed;
            return vec![RunStep::Failed(issue)];
        }
        // The run's one write is already spent (#502): a second write is answered with this note
        // rather than run. The first write also closes the tools when it completes, so this is
        // the clearer answer for a call that raced the closing round.
        if self.write_used && is_write_tool(&call.tool) {
            return vec![RunStep::Issue(Issue::new(
                IssueKind::Unsupported,
                "one write per run; this call is not run",
            ))];
        }
        if self.tools_closed || self.tools.is_empty() {
            let issue = Issue::new(
                IssueKind::Unsupported,
                "tools are closed; answer with what you have",
            );
            self.state = RunState::Failed;
            return vec![RunStep::Failed(issue)];
        }
        self.note_repeat(&call.tool);
        if self.repeat_run >= 3 {
            return self.finalize_refused(FinalizeReason::RepeatedTool);
        }
        if self.tool_calls_used >= self.limits.max_tool_calls {
            return self.finalize_refused(FinalizeReason::ToolLimit);
        }
        if self.round >= self.limits.max_rounds {
            return self.finalize_refused(FinalizeReason::RoundLimit);
        }
        if self
            .limits
            .max_tokens
            .is_some_and(|max| self.total_tokens >= max)
        {
            return self.finalize_refused(FinalizeReason::TokenLimit);
        }
        if elapsed >= self.limits.max_wall {
            return self.finalize_refused(FinalizeReason::WallLimit);
        }
        self.tool_calls_used += 1;
        self.pending_call = Some(call.clone());
        self.state = RunState::AwaitingTool;
        vec![RunStep::ToolCall(call)]
    }

    fn note_repeat(&mut self, tool: &TweakieTool) {
        if self.last_tool.as_ref() == Some(tool) {
            self.repeat_run += 1;
        } else {
            self.last_tool = Some(tool.clone());
            self.repeat_run = 1;
        }
    }

    fn finalize(&mut self, reason: FinalizeReason) -> Vec<RunStep> {
        self.finalize_with(reason, false)
    }

    /// The call is refused, but the model still made it: the round did tool work (#546 F4).
    fn finalize_refused(&mut self, reason: FinalizeReason) -> Vec<RunStep> {
        self.finalize_with(reason, true)
    }

    fn finalize_with(&mut self, reason: FinalizeReason, refused_call: bool) -> Vec<RunStep> {
        self.tools_closed = true;
        self.final_reason = Some(reason);
        self.state = RunState::Finalizing;
        vec![RunStep::Finalize {
            reason,
            refused_call,
        }]
    }

    /// The stream ended. In `AwaitingTool` a tool call completed the phase, so there is nothing
    /// to finish; otherwise the text streamed in this round is the answer, and a round with no
    /// text is a failure rather than an empty answer.
    pub fn end_stream(&mut self, _elapsed: Duration) -> Vec<RunStep> {
        if matches!(self.state, RunState::AwaitingTool) {
            return Vec::new();
        }
        if self.state == RunState::Finalizing && !self.final_sent {
            // A limit cut this round short; the forced final round still has to answer.
            return Vec::new();
        }
        if !matches!(self.state, RunState::AwaitingModel | RunState::Finalizing) {
            return Vec::new();
        }
        if self.round_text.trim().is_empty() {
            let issue = Issue::new(IssueKind::Failed, "the model returned no answer");
            self.state = RunState::Failed;
            return vec![RunStep::Failed(issue)];
        }
        self.state = RunState::Done;
        vec![RunStep::Done]
    }

    /// The caller executed the pending tool; the result opens the next round.
    pub fn complete_tool(&mut self, result: ToolResult, elapsed: Duration) -> Vec<RunStep> {
        let Some(call) = self.pending_call.clone() else {
            return Vec::new();
        };
        if self.state != RunState::AwaitingTool {
            return Vec::new();
        }
        if result.id != call.id {
            let issue = Issue::new(IssueKind::Failed, "the tool result does not match the call");
            self.state = RunState::Failed;
            return vec![RunStep::Failed(issue)];
        }
        self.pending_call = None;
        // A refused write spends nothing: the model gets another round to correct it.
        let write_done = is_write_tool(&call.tool) && write_completed(&call.tool, &result);
        self.messages.push(AgentMessage::AssistantToolCall(call));
        self.messages.push(AgentMessage::ToolResult(result));
        self.state = RunState::AwaitingModel;
        // One write per run (#502): once it is done — or waiting for the user — the model
        // answers instead of chaining another write.
        if write_done {
            self.write_used = true;
            return self.finalize(FinalizeReason::ActionUsed);
        }
        if elapsed >= self.limits.max_wall {
            return self.finalize(FinalizeReason::WallLimit);
        }
        if self
            .limits
            .max_tokens
            .is_some_and(|max| self.total_tokens >= max)
        {
            return self.finalize(FinalizeReason::TokenLimit);
        }
        Vec::new()
    }

    /// Stops the run; no round is returned afterwards. Late stream items are ignored.
    pub fn cancel(&mut self, reason: CancelReason) -> Vec<RunStep> {
        if matches!(
            self.state,
            RunState::Done | RunState::Failed | RunState::Cancelled
        ) {
            return Vec::new();
        }
        self.state = RunState::Cancelled;
        vec![RunStep::Cancelled(reason)]
    }

    pub fn state(&self) -> RunState {
        self.state
    }

    /// The round most recently started (0 before the first one).
    pub fn round(&self) -> u32 {
        self.round.saturating_sub(1)
    }

    pub fn tool_calls_used(&self) -> u32 {
        self.tool_calls_used
    }

    pub fn tokens_used(&self) -> u64 {
        self.total_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{
        ActionEffects, ActionSummary, CaptureMethod, Confidence, ContentEditRequest, ContentRef,
        DocumentId, EditOp, Evidence, EvidenceContent, EvidenceHandle, InsertPosition, Provenance,
        Redaction, RedactionStatus, TargetAnchor, TargetHash, TargetVersion, Tier, ToolCallId,
        Trust, WorkspaceId,
    };

    fn tool_specs() -> Vec<AgentToolSpec> {
        vec![crate::harness::desktop::desktop_snapshot_spec()]
    }

    fn start(mode: ModelMode, support: ToolSupport, limits: RunLimits) -> AgentRun {
        AgentRun::start(
            AskRequest::default(),
            mode,
            support,
            TargetModel::default(),
            limits,
            tool_specs(),
        )
        .0
    }

    fn looping() -> AgentRun {
        start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits::default(),
        )
    }

    fn call(id: &str, _handle: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId(id.into()),
            tool: TweakieTool::DesktopSnapshot {
                scope: contracts::SnapshotScope::Foreground,
                background: false,
            },
        }
    }

    fn result(call: &ToolCall) -> ToolResult {
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle::default(),
            issues: Vec::new(),
            cached: true,
            action: None,
        }
    }

    fn text(run: &mut AgentRun, chunk: &str) {
        let steps = run.observe(AgentOutput::Text(chunk.into()), Duration::ZERO);
        assert!(matches!(steps.as_slice(), [RunStep::Text(t)] if t == chunk));
    }

    #[test]
    fn a_single_turn_sends_one_round_with_no_tools() {
        let mut run = start(
            ModelMode::SingleTurn,
            ToolSupport::TweakieTools,
            RunLimits::default(),
        );
        let round = run.take_round().expect("the first round is available");
        assert_eq!(round.round, 0);
        assert!(round.bundle.is_some());
        assert!(round.history.is_some());
        assert!(round.tools.is_empty(), "single turn offers no tools");
        assert!(round.notice.is_none());
        assert!(run.take_round().is_none());

        text(&mut run, "the answer");
        let steps = run.end_stream(Duration::ZERO);
        assert!(matches!(steps.as_slice(), [RunStep::Done]));
        assert!(
            run.take_round().is_none(),
            "a single turn never opens another"
        );
    }

    #[test]
    fn a_later_round_carries_the_tool_result_and_the_initial_context() {
        let mut run = looping();
        let first = run.take_round().expect("round 0");
        assert_eq!(first.round, 0);
        assert!(first.tools.iter().any(|t| t.name == "desktop.snapshot"));
        let first_bundle = Arc::clone(first.bundle.as_ref().expect("round 0 carries the bundle"));
        let first_history = Arc::clone(first.history.as_ref().expect("round 0 carries history"));

        text(&mut run, "let me look");
        let issued = call("call-1", "h-1");
        let steps = run.observe(AgentOutput::ToolCall(issued.clone()), Duration::ZERO);
        assert!(matches!(steps.as_slice(), [RunStep::ToolCall(c)] if *c == issued));
        assert_eq!(run.state(), RunState::AwaitingTool);
        assert!(
            run.end_stream(Duration::ZERO).is_empty(),
            "the tool phase ends the stream"
        );

        let steps = run.complete_tool(result(&issued), Duration::ZERO);
        assert!(steps.is_empty());
        assert_eq!(run.state(), RunState::AwaitingModel);

        let second = run.take_round().expect("round 1");
        assert_eq!(second.round, 1);
        // The provider APIs are stateless: the later round re-sends the initial context beside
        // the tool messages, sharing the run's Arcs rather than copying them.
        assert!(
            Arc::ptr_eq(second.bundle.as_ref().expect("the bundle"), &first_bundle),
            "the bundle is carried every round"
        );
        assert!(
            Arc::ptr_eq(
                second.history.as_ref().expect("the history"),
                &first_history
            ),
            "the history is carried every round"
        );
        assert_eq!(
            second.messages.len(),
            2,
            "the assistant call and the tool result"
        );
        assert!(matches!(
            second.messages[0],
            AgentMessage::AssistantToolCall(_)
        ));
        assert!(matches!(second.messages[1], AgentMessage::ToolResult(_)));
        assert!(!second.tools.is_empty());

        text(&mut run, "the answer");
        assert!(matches!(
            run.end_stream(Duration::ZERO).as_slice(),
            [RunStep::Done]
        ));
    }

    #[test]
    fn the_tool_limit_closes_the_tools_for_one_final_round() {
        let mut run = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_tool_calls: 1,
                ..RunLimits::default()
            },
        );
        let _first = run.take_round().expect("round 0");
        let issued = call("call-1", "h-1");
        run.observe(AgentOutput::ToolCall(issued.clone()), Duration::ZERO);
        run.complete_tool(result(&issued), Duration::ZERO);

        let second = run.take_round().expect("round 1");
        assert_eq!(second.round, 1);
        let steps = run.observe(AgentOutput::ToolCall(call("call-2", "h-2")), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::ToolLimit,
                refused_call: true,
            }]
        );

        let final_round = run.take_round().expect("the forced final round");
        assert!(
            final_round.tools.is_empty(),
            "the final round offers no tools"
        );
        assert_eq!(final_round.notice.as_deref(), Some(TOOL_LIMIT_NOTICE));
        text(&mut run, "here is what I have");
        assert!(matches!(
            run.end_stream(Duration::ZERO).as_slice(),
            [RunStep::Done]
        ));
        assert!(run.take_round().is_none());
    }

    #[test]
    fn the_round_limit_lets_the_normally_allowed_rounds_run() {
        let mut run = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_rounds: 1,
                ..RunLimits::default()
            },
        );
        let first = run.take_round().expect("round 0");
        assert_eq!(first.round, 0);
        // The one normal round already ran: a tool call cannot open another one.
        let steps = run.observe(AgentOutput::ToolCall(call("call-1", "h-1")), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::RoundLimit,
                refused_call: true,
            }]
        );
        let final_round = run.take_round().expect("the forced final round");
        assert!(final_round.tools.is_empty());
        assert_eq!(final_round.notice.as_deref(), Some(ROUND_LIMIT_NOTICE));
        text(&mut run, "answer");
        assert!(matches!(
            run.end_stream(Duration::ZERO).as_slice(),
            [RunStep::Done]
        ));
    }

    /// Two alternating tools, so the repeat guard never fires across the rounds of a test.
    fn distinct_call(index: usize) -> ToolCall {
        ToolCall {
            id: ToolCallId(format!("call-{index}")),
            tool: if index.is_multiple_of(2) {
                TweakieTool::DesktopSnapshot {
                    scope: contracts::SnapshotScope::Foreground,
                    background: false,
                }
            } else {
                TweakieTool::DesktopWindows
            },
        }
    }

    #[test]
    fn a_tool_round_carries_the_guidance_and_the_remaining_call_count() {
        let mut single = start(
            ModelMode::SingleTurn,
            ToolSupport::TweakieTools,
            RunLimits::default(),
        );
        let round = single.take_round().expect("round 0");
        assert!(round.guidance.is_none(), "a single turn offers no guidance");
        assert_eq!(round.tool_calls_remaining, None);

        let mut run = looping();
        let first = run.take_round().expect("round 0");
        let guidance = first
            .guidance
            .as_deref()
            .expect("a tool round carries guidance");
        assert!(guidance.starts_with(TOOL_GUIDANCE), "{guidance}");
        assert!(
            guidance.contains("at most 5 tool calls in total"),
            "the first round names the cap: {guidance}"
        );
        assert_eq!(
            first.tool_calls_remaining, None,
            "no tool result to carry the count yet"
        );
        assert!(first.runtime_notices().is_empty());

        let issued = call("call-1", "h-1");
        run.observe(AgentOutput::ToolCall(issued.clone()), Duration::ZERO);
        run.complete_tool(result(&issued), Duration::ZERO);
        let second = run.take_round().expect("round 1");
        assert!(second.guidance.is_some());
        assert_eq!(second.tool_calls_remaining, Some(4));
        assert_eq!(
            second.runtime_notices(),
            vec!["Tool calls remaining in this run: 4.".to_owned()]
        );
    }

    #[test]
    fn the_round_cap_gives_five_tool_calls_and_names_the_round_limit() {
        let mut run = looping();
        let expected_remaining = [None, Some(4), Some(3), Some(2), Some(1)];
        for (index, expected) in expected_remaining.into_iter().enumerate() {
            let round = run.take_round().expect("a normal round");
            assert_eq!(round.round, index as u32);
            assert_eq!(round.tool_calls_remaining, expected);
            let issued = distinct_call(index);
            let steps = run.observe(AgentOutput::ToolCall(issued.clone()), Duration::ZERO);
            assert!(matches!(steps.as_slice(), [RunStep::ToolCall(_)]));
            run.complete_tool(result(&issued), Duration::ZERO);
        }
        let last = run.take_round().expect("the sixth normal round");
        assert_eq!(last.round, 5);
        assert_eq!(
            last.tool_calls_remaining,
            Some(0),
            "no tool call can run from the last round"
        );
        let steps = run.observe(AgentOutput::ToolCall(distinct_call(5)), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::RoundLimit,
                refused_call: true,
            }]
        );
        let closing = run.take_round().expect("the forced final round");
        assert!(closing.tools.is_empty());
        assert!(closing.guidance.is_none());
        assert_eq!(closing.tool_calls_remaining, None);
        assert_eq!(closing.notice.as_deref(), Some(ROUND_LIMIT_NOTICE));
        assert!(
            closing
                .runtime_notices()
                .iter()
                .any(|notice| notice == ROUND_LIMIT_NOTICE),
            "the closing notice reaches the backend"
        );
        text(&mut run, "here is what I have");
        assert!(matches!(
            run.end_stream(Duration::ZERO).as_slice(),
            [RunStep::Done]
        ));
    }

    #[test]
    fn each_limit_closing_notice_names_its_own_reason() {
        let mut wall = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_wall: Duration::from_secs(10),
                ..RunLimits::default()
            },
        );
        wall.take_round();
        wall.observe(
            AgentOutput::ToolCall(call("call-1", "h-1")),
            Duration::from_secs(11),
        );
        let round = wall.take_round().expect("the forced final round");
        assert_eq!(round.notice.as_deref(), Some(TIME_LIMIT_NOTICE));

        let mut tokens = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_tokens: Some(10),
                ..RunLimits::default()
            },
        );
        tokens.take_round();
        tokens.observe(
            AgentOutput::Usage {
                input_tokens: 8,
                output_tokens: 4,
            },
            Duration::ZERO,
        );
        tokens.observe(AgentOutput::ToolCall(call("call-2", "h-2")), Duration::ZERO);
        let round = tokens.take_round().expect("the forced final round");
        assert_eq!(round.notice.as_deref(), Some(TOKEN_LIMIT_NOTICE));
    }

    #[test]
    fn the_wall_limit_finalizes_before_the_tool_runs() {
        let mut run = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_wall: Duration::from_secs(10),
                ..RunLimits::default()
            },
        );
        run.take_round();
        let steps = run.observe(
            AgentOutput::ToolCall(call("call-1", "h-1")),
            Duration::from_secs(11),
        );
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::WallLimit,
                refused_call: true,
            }]
        );
    }

    #[test]
    fn the_token_limit_finalizes_before_the_tool_runs() {
        let mut run = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_tokens: Some(100),
                ..RunLimits::default()
            },
        );
        run.take_round();
        let steps = run.observe(
            AgentOutput::Usage {
                input_tokens: 80,
                output_tokens: 30,
            },
            Duration::ZERO,
        );
        assert_eq!(
            steps,
            vec![RunStep::Usage {
                round: 0,
                input_tokens: 80,
                output_tokens: 30
            }]
        );
        let steps = run.observe(AgentOutput::ToolCall(call("call-1", "h-1")), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::TokenLimit,
                refused_call: true,
            }]
        );
        assert_eq!(run.tokens_used(), 110);
    }

    #[test]
    fn a_second_tool_call_in_the_same_stream_is_an_ignored_extra() {
        // The UI pump keeps one remembered call per round; the run guarantees at most one
        // `ToolCall` step before that call completes, and the extra arrives as a note (#432
        // review F5).
        let mut run = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits::default(),
        );
        run.take_round();
        let first = call("call-1", "h-1");
        let steps = run.observe(AgentOutput::ToolCall(first.clone()), Duration::ZERO);
        assert!(matches!(steps.as_slice(), [RunStep::ToolCall(c)] if *c == first));

        let steps = run.observe(AgentOutput::ToolCall(call("call-2", "h-2")), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Issue(Issue::new(
                IssueKind::Unsupported,
                "one tool call per stream; the extra call is ignored"
            ))]
        );
        assert!(run.complete_tool(result(&first), Duration::ZERO).is_empty());
    }

    #[test]
    fn the_third_consecutive_identical_call_finalizes() {
        let mut run = looping();
        for n in 1..=2 {
            run.take_round();
            let c = call(&format!("call-{n}"), "h-1");
            let steps = run.observe(AgentOutput::ToolCall(c.clone()), Duration::ZERO);
            assert!(matches!(steps.as_slice(), [RunStep::ToolCall(_)]));
            run.complete_tool(result(&c), Duration::ZERO);
        }
        run.take_round();
        let steps = run.observe(AgentOutput::ToolCall(call("call-3", "h-1")), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::RepeatedTool,
                refused_call: true,
            }]
        );
        assert!(run.take_round().expect("final round").tools.is_empty());
    }

    #[test]
    fn a_tool_call_in_the_final_round_fails_but_keeps_the_text() {
        let mut run = start(
            ModelMode::AgentLoop,
            ToolSupport::TweakieTools,
            RunLimits {
                max_tool_calls: 0,
                ..RunLimits::default()
            },
        );
        run.take_round();
        let steps = run.observe(AgentOutput::ToolCall(call("call-1", "h-1")), Duration::ZERO);
        assert!(matches!(
            steps.as_slice(),
            [RunStep::Finalize {
                reason: FinalizeReason::ToolLimit,
                refused_call: true,
            }]
        ));
        run.take_round().expect("final round");
        text(&mut run, "partial answer");
        let steps = run.observe(AgentOutput::ToolCall(call("call-2", "h-2")), Duration::ZERO);
        let [RunStep::Failed(issue)] = steps.as_slice() else {
            panic!("expected a failure: {steps:?}");
        };
        assert!(issue.message.contains("tools are closed"));
        assert_eq!(run.state(), RunState::Failed);
    }

    #[test]
    fn an_unsupported_backend_degrades_with_one_note_and_one_round() {
        let (mut run, steps) = AgentRun::start(
            AskRequest::default(),
            ModelMode::AgentLoop,
            ToolSupport::BackendOnly,
            TargetModel::default(),
            RunLimits::default(),
            tool_specs(),
        );
        assert!(
            matches!(steps.as_slice(), [RunStep::Issue(issue)] if issue.kind == IssueKind::Unsupported)
        );
        let round = run.take_round().expect("one round");
        assert!(round.tools.is_empty());
        text(&mut run, "answer");
        assert!(matches!(
            run.end_stream(Duration::ZERO).as_slice(),
            [RunStep::Done]
        ));
        assert!(run.take_round().is_none());
    }

    #[test]
    fn a_cancelled_run_opens_no_round_and_drops_late_items() {
        let mut run = looping();
        run.take_round();
        let steps = run.cancel(CancelReason::NewAsk);
        assert_eq!(steps, vec![RunStep::Cancelled(CancelReason::NewAsk)]);
        assert_eq!(run.state(), RunState::Cancelled);
        assert!(run.take_round().is_none());
        assert!(
            run.observe(AgentOutput::Text("late".into()), Duration::ZERO)
                .is_empty()
        );
        assert!(run.end_stream(Duration::ZERO).is_empty());
    }

    #[test]
    fn an_empty_stream_is_a_failure_not_an_empty_answer() {
        let mut run = looping();
        run.take_round();
        let steps = run.end_stream(Duration::ZERO);
        let [RunStep::Failed(issue)] = steps.as_slice() else {
            panic!("expected a failure: {steps:?}");
        };
        assert_eq!(issue.kind, IssueKind::Failed);
        assert_eq!(run.state(), RunState::Failed);
    }

    #[test]
    fn a_duplicate_usage_in_one_round_is_counted_once() {
        let mut run = looping();
        run.take_round();
        let first = run.observe(
            AgentOutput::Usage {
                input_tokens: 10,
                output_tokens: 5,
            },
            Duration::ZERO,
        );
        assert!(matches!(first.as_slice(), [RunStep::Usage { .. }]));
        let second = run.observe(
            AgentOutput::Usage {
                input_tokens: 10,
                output_tokens: 6,
            },
            Duration::ZERO,
        );
        assert!(second.is_empty());
        assert_eq!(run.tokens_used(), 15);
    }

    #[test]
    fn usage_reported_after_the_tool_call_is_still_charged() {
        let mut run = looping();
        run.take_round();
        let issued = call("call-1", "h-1");
        run.observe(AgentOutput::ToolCall(issued.clone()), Duration::ZERO);
        assert_eq!(run.state(), RunState::AwaitingTool);
        let steps = run.observe(
            AgentOutput::Usage {
                input_tokens: 20,
                output_tokens: 8,
            },
            Duration::ZERO,
        );
        assert!(
            matches!(
                steps.as_slice(),
                [RunStep::Usage {
                    round: 0,
                    input_tokens: 20,
                    output_tokens: 8
                }]
            ),
            "{steps:?}"
        );
        assert_eq!(run.tokens_used(), 28);
    }

    #[test]
    fn a_mismatched_tool_result_fails_the_run() {
        let mut run = looping();
        run.take_round();
        let issued = call("call-1", "h-1");
        run.observe(AgentOutput::ToolCall(issued.clone()), Duration::ZERO);
        let steps = run.complete_tool(result(&call("call-9", "h-1")), Duration::ZERO);
        let [RunStep::Failed(issue)] = steps.as_slice() else {
            panic!("expected a failure: {steps:?}");
        };
        assert!(issue.message.contains("does not match"));
        assert_eq!(run.state(), RunState::Failed);
    }

    #[test]
    fn limits_come_from_the_plans_budget_first() {
        let budget = Budget {
            actions: Some(3),
            time: Some(Duration::from_secs(30)),
            tokens: Some(2_000),
            ..Budget::default()
        };
        let limits = RunLimits::from_budget(budget);
        assert_eq!(limits.max_tool_calls, 3);
        assert_eq!(limits.max_wall, Duration::from_secs(30));
        assert_eq!(limits.max_tokens, Some(2_000));
        assert_eq!(limits.max_rounds, 6);

        let defaults = RunLimits::from_budget(Budget::default());
        assert_eq!(defaults.max_tool_calls, 8);
        assert_eq!(defaults.max_wall, Duration::from_secs(90));
        assert_eq!(defaults.max_tokens, Some(64_000));
    }

    fn act_call(id: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId(id.into()),
            tool: TweakieTool::DesktopAct {
                request: contracts::ActionRequest {
                    verb: "invoke".into(),
                    target: None,
                    args: serde_json::json!({}),
                },
                mode: contracts::ActMode::Inline,
            },
        }
    }

    fn action_result(call: &ToolCall) -> ToolResult {
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle::default(),
            issues: Vec::new(),
            cached: false,
            action: Some(contracts::ActionSummary {
                verb: "invoke".into(),
                rung: Some("uia".into()),
                dispatched: true,
                verified: false,
                effects: contracts::ActionEffects::default(),
                needs_confirmation: false,
                needs_authorization: false,
                snapshot: None,
                steps: Vec::new(),
                remaining: 0,
            }),
        }
    }

    #[test]
    fn an_act_closes_the_tools_and_asks_for_one_closing_answer() {
        let mut run = looping();
        let round = run.take_round().expect("the first round");
        assert_eq!(round.tools.len(), 1);
        let call = act_call("act-1");
        let steps = run.observe(AgentOutput::ToolCall(call.clone()), Duration::ZERO);
        assert!(matches!(steps.as_slice(), [RunStep::ToolCall(_)]));
        let steps = run.complete_tool(action_result(&call), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::ActionUsed,
                refused_call: false,
            }]
        );
        let closing = run.take_round().expect("the closing round");
        assert!(closing.tools.is_empty(), "no second action may be offered");
        assert_eq!(closing.notice.as_deref(), Some(ACTION_NOTICE));
    }

    #[test]
    fn a_second_act_after_the_first_is_refused() {
        let mut run = looping();
        run.take_round();
        let call = act_call("act-1");
        run.observe(AgentOutput::ToolCall(call.clone()), Duration::ZERO);
        run.complete_tool(action_result(&call), Duration::ZERO);
        let steps = run.tool_call(act_call("act-2"), Duration::ZERO);
        let [RunStep::Issue(issue)] = steps.as_slice() else {
            panic!("expected a note: {steps:?}");
        };
        assert!(issue.message.contains("one write per run"));
    }

    fn edit_call(id: &str, mode: EditMode) -> ToolCall {
        ToolCall {
            id: ToolCallId(id.into()),
            tool: TweakieTool::ContentEdit {
                request: ContentEditRequest {
                    reference: ContentRef("r-1".into()),
                    op: EditOp::Replace,
                    value: "new".into(),
                    mode,
                    position: InsertPosition::Before,
                    expected_version: Some(TargetVersion {
                        workspace_id: WorkspaceId("word".into()),
                        document_id: DocumentId("d-1".into()),
                        target_anchor: TargetAnchor("word:0".into()),
                        target_hash: TargetHash("h-1".into()),
                    }),
                    proposal_id: None,
                },
            },
        }
    }

    /// An applied edit: the receipt is its one evidence item.
    fn edit_result(call: &ToolCall) -> ToolResult {
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![Evidence {
                    handle: EvidenceHandle("edit:r-1".into()),
                    tier: Tier::Text,
                    content: EvidenceContent::Text("applied".into()),
                    provenance: Provenance {
                        tool: "content.edit".into(),
                        source: Some("d-1".into()),
                        at: std::time::SystemTime::now(),
                        method: CaptureMethod::Adapter,
                        confidence: Confidence::High,
                    },
                    trust: Trust::Untrusted,
                    redaction: Redaction {
                        status: RedactionStatus::None,
                    },
                    cost: Budget::default(),
                    estimate_tokens: None,
                }],
                return_tail: None,
            },
            issues: Vec::new(),
            cached: false,
            action: None,
        }
    }

    fn refused_edit_result(call: &ToolCall) -> ToolResult {
        ToolResult::failed(
            call.id.clone(),
            Issue::new(IssueKind::Failed, "the target changed; nothing was written"),
        )
    }

    /// An apply waiting for the panel's authorization: no evidence, a summary that says so.
    fn authorization_pending_edit_result(call: &ToolCall) -> ToolResult {
        let mut result = ToolResult::failed(
            call.id.clone(),
            Issue::new(
                IssueKind::PermissionDenied,
                "the edit needs the user's authorization",
            ),
        );
        result.action = Some(ActionSummary {
            verb: "content.edit".into(),
            rung: None,
            dispatched: false,
            verified: false,
            effects: ActionEffects::default(),
            needs_confirmation: false,
            needs_authorization: true,
            snapshot: None,
            steps: Vec::new(),
            remaining: 0,
        });
        result
    }

    #[test]
    fn an_apply_closes_the_tools_like_an_act() {
        let mut run = looping();
        run.take_round();
        let call = edit_call("edit-1", EditMode::Apply);
        let steps = run.observe(AgentOutput::ToolCall(call.clone()), Duration::ZERO);
        assert!(matches!(steps.as_slice(), [RunStep::ToolCall(_)]));
        let steps = run.complete_tool(edit_result(&call), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::ActionUsed,
                refused_call: false,
            }]
        );
    }

    #[test]
    fn a_refused_apply_keeps_the_run_open_for_a_retry() {
        let mut run = looping();
        run.take_round();
        let call = edit_call("edit-1", EditMode::Apply);
        run.observe(AgentOutput::ToolCall(call.clone()), Duration::ZERO);
        assert!(
            run.complete_tool(refused_edit_result(&call), Duration::ZERO)
                .is_empty(),
            "a refusal does not close the tools"
        );
        // The same proposal id can be retried in this run.
        let retry = edit_call("edit-2", EditMode::Apply);
        let steps = run.observe(AgentOutput::ToolCall(retry.clone()), Duration::ZERO);
        assert!(
            matches!(steps.as_slice(), [RunStep::ToolCall(_)]),
            "{steps:?}"
        );
        let steps = run.complete_tool(edit_result(&retry), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::ActionUsed,
                refused_call: false,
            }]
        );
    }

    #[test]
    fn an_authorization_pending_apply_spends_the_write() {
        let mut run = looping();
        run.take_round();
        let call = edit_call("edit-1", EditMode::Apply);
        run.observe(AgentOutput::ToolCall(call.clone()), Duration::ZERO);
        let steps = run.complete_tool(authorization_pending_edit_result(&call), Duration::ZERO);
        assert_eq!(
            steps,
            vec![RunStep::Finalize {
                reason: FinalizeReason::ActionUsed,
                refused_call: false,
            }],
            "a write waiting for the panel closes the run instead of allowing a second apply"
        );
        let another = edit_call("edit-2", EditMode::Apply);
        let steps = run.observe(AgentOutput::ToolCall(another), Duration::ZERO);
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, RunStep::ToolCall(_))),
            "a spent write cannot dispatch another: {steps:?}"
        );
    }

    #[test]
    fn a_proposal_is_free_and_does_not_spend_the_write() {
        let mut run = looping();
        run.take_round();
        let propose = edit_call("propose-1", EditMode::Propose);
        run.observe(AgentOutput::ToolCall(propose.clone()), Duration::ZERO);
        assert!(
            run.complete_tool(edit_result(&propose), Duration::ZERO)
                .is_empty()
        );
        let call = act_call("act-1");
        let steps = run.observe(AgentOutput::ToolCall(call), Duration::ZERO);
        assert!(
            matches!(steps.as_slice(), [RunStep::ToolCall(_)]),
            "the act still runs: {steps:?}"
        );
    }

    #[test]
    fn an_apply_after_an_act_is_refused() {
        let mut run = looping();
        run.take_round();
        let call = act_call("act-1");
        run.observe(AgentOutput::ToolCall(call.clone()), Duration::ZERO);
        run.complete_tool(action_result(&call), Duration::ZERO);
        let steps = run.tool_call(edit_call("edit-1", EditMode::Apply), Duration::ZERO);
        let [RunStep::Issue(issue)] = steps.as_slice() else {
            panic!("expected a note: {steps:?}");
        };
        assert!(issue.message.contains("one write per run"));
    }
}
