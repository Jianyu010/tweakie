//! L0 boundary data types (spec §4): only the values that cross from one component to another.
//! Depends on nothing but `common`. The types are plain values and serde-serializable
//! (spec §6 rule 5) so any box can later move out of process; `ContextPacket` is today's ask
//! context and becomes the minimal `ContextBundle` when the Hunter is built.

mod action;
mod attention;
mod budget;
mod content;
mod evidence;
mod hunt;
mod identity;
mod issue;
mod media;
mod packet;
mod payload;
mod presentation;
mod probe;
mod router;
mod text;
mod tool;
mod trace;
mod usage;

pub use action::{
    ActMode, ActionBatchReport, ActionBudget, ActionEffects, ActionGrant, ActionObservation,
    ActionOutcome, ActionPolicy, ActionReceipt, ActionReport, ActionRequest, ActionStepSummary,
    ActionSummary, ActionTarget, ConfirmTicket, MAX_ACTIONS_PER_RUN, NodeVerb, always_confirmed,
};
pub use attention::{
    AttentionClip, AttentionEvent, AttentionEventKind, AttentionReport, AttentionTail, CursorCrop,
    FocusHypothesis, FocusTarget, Frame, FrameTier, TailKind,
};
pub use budget::Budget;
pub use content::{
    ContentAction, ContentEditRequest, ContentKind, ContentNode, ContentRef, ContentSource,
    ContentTarget, ContentValue, DocumentId, EditMode, EditOp, EditRequestRefusal, InsertPosition,
    TargetAnchor, TargetHash, TargetVersion, WorkspaceId, WorkspaceInfo, WorkspaceSelection,
};
pub use evidence::{
    CaptureMethod, Confidence, Evidence, EvidenceContent, EvidenceHandle, Image, ImageRegion,
    Provenance, Redaction, RedactionStatus, Tier, Trust,
};
pub use hunt::{
    ContextBundle, DEFAULT_TEXT_FLOOR, HuntOutcome, HuntPlan, HuntRequest, HuntStep, TargetModel,
};
pub use identity::{NodeId, NodeRef, SnapshotId};
pub use issue::{Issue, IssueKind};
pub use media::{
    ArtifactDescriptor, EphemeralMediaDescriptor, LeaseId, MediaId, MediaKind, MediaLocation,
    MediaRef, MetadataKind, MetadataRecord, TtlPolicy,
};
pub use packet::{
    ContextPacket, ContextSummary, EarlierFrame, ReaderSummary, RecorderSummary, describe_tail,
};
pub use payload::{
    BodyAnchor, ContextPayload, DraftPayload, Freshness, ImageConsent, ImagePart, ImageReason,
    MAX_DRAFT_CHARS, MAX_DRAFT_COMMENTARY_CHARS, MAX_DRAFT_FIELD_CHARS, ReaderPart, RecorderPart,
    SensorsPart, TargetKey, TextSpan, Verdict,
};
pub use presentation::{
    AvatarAnimate, AvatarMove, DockEdge, OutputGrade, PresentationCommand, PresentationSurface,
    RaiseChatbox, ScreenRect, ShowBubble, ShowHighlight,
};
pub use probe::{
    CancelRequest, CancelTarget, Cancelled, Capabilities, CaptureKind, CapturePolicySnapshot,
    FetchMediaRequest, FreezeRequest, FreezeResponse, GetCapabilitiesRequest, Heartbeat,
    LiveTarget, MediaChunk, ObservationEvent, ObservationId, ObserveRequest, ObserveResponse,
    PROTOCOL_VERSION, PrivacyPolicy, ProbeMessage, ProbeSessionId, ProbeTrigger, RequestId,
    ScreenMeta, SubscribeRequest,
};
pub use router::{
    ModelCallOrigin, ModelMode, ModelRouteKind, RouteDecision, RoutingEvidence, ThemeSessionId,
};
pub use text::{
    DEFAULT_RECENT_ACTIVITY_TOKENS, DEFAULT_TEXT_SPAN_SENT, DEFAULT_TEXT_SPAN_TOKENS,
    MAX_BODY_BUDGET, TextBudget,
};
pub use tool::{
    CONTENT_EDIT, CONTENT_READ, DESKTOP_ACT, DESKTOP_READ, DESKTOP_SNAPSHOT, DESKTOP_WINDOWS,
    SideEffect, SnapshotScope, ToolCall, ToolCallId, ToolManifest, ToolName, ToolResult,
    TweakieTool, WORKSPACE_CURRENT,
};
pub use trace::TraceEvent;
pub use usage::{UsageBucket, UsageMode, UsageOutcome, UsageRecord, UsageTrigger};
