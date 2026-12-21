//! The facade: everything other crates may use from `ambient-rt`. `start(trigger)`,
//! `events()`, `confirm(ticket)` and `cancel()` (#50) replace it as the runtime grows.

pub use crate::behavior_engine::{BehaviorEngine, GeometrySnapshot, GeometrySource, WindowFrame};
pub use crate::bubble_gate::{
    BubbleGate, BubbleOutcome, Consent, GateDecision, IGNORE_WINDOW, MAX_COOLING,
    MIN_IGNORE_SAMPLES, topic_key,
};
pub use crate::core::{Core, CoreDecision, CoreOutcome};
pub use crate::delivery::{DRAFT_TTL, Draft, DraftLane, DraftSource, Route, route};
pub use crate::diff::DiffBaseline;
pub use crate::digest::{
    Coverage, DigestLimits, Episode, IntervalDigest, MAX_EPISODES, MAX_SPANS, SPAN_TOKENS,
    SpanExcerpt, digest, digest_with_limits,
};
pub use crate::harness::act::{ActTools, ActionOffer, ActionRenewal, desktop_act_spec};
pub use crate::harness::agent_run::{
    ACTION_NOTICE, AgentRun, CancelReason, FINAL_ROUND_NOTICE, FinalizeReason,
    REPEATED_TOOL_NOTICE, ROUND_LIMIT_NOTICE, RunLimits, RunState, RunStep, TIME_LIMIT_NOTICE,
    TOKEN_LIMIT_NOTICE, TOOL_GUIDANCE, TOOL_LIMIT_NOTICE,
};
pub use crate::harness::content::{
    CONTENT_EDIT, CONTENT_READ, ContentApplied, ContentApply, ContentApplyEffects,
    ContentApplyRequest, ContentOffer, ContentRead, ContentReadPort, ContentReadRequest,
    ContentReadResult, ContentTools, ContentWritePort, MAX_CONTENT_READ_TOKENS, WORKSPACE_CURRENT,
    WorkspaceRead, WorkspaceReadPort, content_edit_spec, content_read_spec, workspace_current_spec,
};
pub use crate::harness::context_engine::{
    AssembledContext, ContextEngine, UNTRUSTED_CLOSE, UNTRUSTED_OPEN,
};
pub use crate::harness::desktop::{
    ActionGate, DESKTOP_READ, DESKTOP_SNAPSHOT, DesktopBinding, DesktopTools, desktop_read_spec,
    desktop_snapshot_spec, tool_specs,
};
pub use crate::harness::tool_dispatch::{ToolDispatchPort, ToolPolicyPort};
pub use crate::harness::tool_host::ToolHost;
pub use crate::harness::workflow_management::{
    AmbientAnalysis, AmbientTask, FlowOutcome, MetadataPort, WorkflowManagement,
};
pub use crate::hunt::{HuntInput, fallback, hunt};
pub use crate::judge_schedule::{Digest, JudgeSchedule, LookSignals, MIN_LOOK_GAP, NotDueReason};
pub use crate::lanes::Lane;
pub use crate::ledger::{
    DEFAULT_DETAIL_KEEP, DEFAULT_RETAIN_HOURS, HourTotals, Ledger, Reservation, UsageTotals,
    hour_start,
};
pub use crate::look_diagnostics::{
    BubbleDelivery, JudgeAnswer, JudgeObservation, LookBudget, LookCounts, LookDiagnostics,
    LookObservation, LookStage, LookStop, MAX_ENTRIES, PacketObservation, PollReason, RETAIN,
    tally,
};
pub use crate::look_host::{
    Delivered, Judge, JudgePrompt, Look, LookHost, LookInput, LookOutcome, MAX_IN_FLIGHT, MIN_IDLE,
    Poll, SAID_RECENTLY, SYSTEM_TOKENS, Settlement, current_body_hash, focus_started_at,
    look_topic, spoken_line, target_moved,
};
pub use crate::media_port::media_port;
pub use crate::model_router::{
    AgentOpen, AgentSessionPort, LanePlan, ModeResolution, ModelRouter, ModelTask, OneShotAnswer,
    OneShotModelPort,
};
pub use crate::presentation::{
    AnalysisResult, ArbiterOutput, HighlightRequest, PresentationArbiter,
};
pub use crate::probe_client::{fetch_into, fetch_media};
pub use crate::replay::{
    CheckOutcome, LookCheck, LookReplay, SilenceLayer, WhyNow, decode_timeline, encode_timeline,
    render as render_replay,
};
pub use crate::session::{
    ActionOutcomeView, ActionStepView, ActionView, GrantBudgetView, PanelState, RetainedRead,
    Session, TurnView, UsageSummary,
};
pub use crate::tails::{GRACE, PostTail, TAIL_LENGTH, TailSource, Tails, WATCH_LIMIT};
pub use crate::theme_router::{
    AMBIGUITY_MARGIN, AmbiguityResolver, MAX_STORED_CONTENT_REFS, MatchExplanation, ThemeRouter,
    evidence_from_event,
};
pub use crate::tool_eval::{
    CardEvent, CardKind, CardOutcome, ToolCallEvent, ToolEvent, ToolMetrics, ToolOutcome, ToolRow,
    ToolStats, ToolSummary, decode as decode_tool_calls, encode as encode_tool_calls,
    render as render_tool_calls, summary as summarize_tool_calls,
};
pub use crate::wiring::system_proxy;
pub use crate::work_packet::{
    DEFAULT_INPUT_TOKENS, HARD_INPUT_TOKENS, MAX_NODE_CHARS, MAX_NODES, MAX_OUTPUT_TOKENS,
    MAX_PACKET_SPANS, MAX_SELECTION_CHARS, PacketSlice, PacketSource, RenderedPacket, SliceKind,
    WorkPacket, WorkspaceIdentity, reservation_for, reservation_for_limits, workspace_kind,
};
pub use crate::worker_router::{
    TaskExecutor, TaskFailure, TaskId, TaskOutcome, TaskReport, TaskSpec, WorkerConfig,
    WorkerRouter,
};
pub use crate::working_set::{
    AttentionInputs, AttentionView, AttentionWorkingSet, InteractionKind, MAX_SWITCH_CHAIN,
    WorkingSetConfig, WorkingWindow, unoccluded_area,
};
pub use common::Cancel;
pub use contracts::{ModelCallOrigin, ModelMode};
pub use driver::UiSnapshot;
pub use probe::api::{RingItem, ring_items};
