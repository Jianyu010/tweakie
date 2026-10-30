//! L0 boundary data types (spec §4): only the values that cross from one component to another.
//! Depends on nothing but `tweakie-common`. The types are plain values and serde-serializable
//! (spec §6 rule 5) so any box can later move out of process; `ContextPacket` is today's ask
//! context and becomes the minimal `ContextBundle` when the Hunter is built.

mod action;
mod attention;
mod budget;
mod evidence;
mod hunt;
mod issue;
mod packet;
mod tool;
mod trace;

pub use action::{ActMode, ActionOutcome, ActionRequest, ActionTarget, ConfirmTicket};
pub use attention::{
    AttentionClip, AttentionEvent, AttentionEventKind, AttentionReport, AttentionTail, CursorCrop,
    FocusHypothesis, FocusTarget, Frame, FrameTier, TailKind,
};
pub use budget::Budget;
pub use evidence::{
    CaptureMethod, Confidence, Evidence, EvidenceContent, EvidenceHandle, Image, ImageRegion,
    Provenance, Redaction, RedactionStatus, Tier, Trust,
};
pub use hunt::{ContextBundle, HuntOutcome, HuntPlan, HuntRequest, HuntStep, TargetModel};
pub use issue::{Issue, IssueKind};
pub use packet::{ContextPacket, EarlierFrame, describe_tail};
pub use tool::{SideEffect, ToolManifest};
pub use trace::TraceEvent;
