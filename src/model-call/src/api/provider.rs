use std::fmt;
use std::sync::Arc;

use contracts::{
    ContextBundle, Issue, SideEffect, TargetModel, ToolCall, ToolManifest, ToolResult,
};
use inference::api::StructuredAgent;
use media_manager::api::ConversationTurn;

use crate::stream::AnswerStream;

/// What a provider can do with Tweakie's tools (#430). Required, like `supports_images`: a
/// backend must state its tool capability, so a new backend cannot inherit tool use by
/// omission. Anything but `TweakieTools` degrades an agent-loop request to a single turn with a
/// note; it never silently upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSupport {
    /// No tool protocol at all.
    Unsupported,
    /// The backend has its own tools (Claude Code's WebSearch/WebFetch), but not ours.
    BackendOnly,
    /// Accepts Tweakie's tool manifests and emits `AgentOutput::ToolCall`.
    TweakieTools,
}

/// A connected agent that can answer a question given Tweakie's context.
pub trait AgentProvider: Send + Sync {
    fn display_name(&self) -> String;

    /// Whether this provider is sent images. The Hunter plans no image tier for a text-only
    /// model, so the bundle it assembles is what the provider can actually carry (#4). Required,
    /// not defaulted: every provider must state what its renderer does, so a text-only backend
    /// can never inherit image support by omission.
    fn supports_images(&self) -> bool;

    /// What this backend can do with Tweakie's tools. Required for the same reason as
    /// `supports_images`.
    fn tool_support(&self) -> ToolSupport;

    /// Streams the answer as text chunks, interleaved with progress statuses. Must be called
    /// inside a Tokio runtime. Dropping the stream cancels the request.
    fn ask(&self, request: AskRequest) -> AnswerStream;

    /// One round of the agent loop. Required rather than defaulted, for the same reason as
    /// `tool_support`: a `TweakieTools` backend must render `messages` and `tools` itself, and a
    /// default that dropped them would let the run silently lose its tool turns (#437 F5). A
    /// single-turn backend implements it by forwarding to `ask` through [`AgentRound::into_ask`].
    fn ask_round(&self, round: AgentRound) -> AnswerStream;

    /// A one-shot structured call over the same connection [`AgentProvider::ask`] uses: the same
    /// endpoint, key, model and proxy. The proactive look needs one, so the user configures one
    /// connection, not two. The default says this backend has no one-shot endpoint; the reason
    /// reaches Settings, where it explains why the look is silent.
    fn structured(&self) -> Result<Arc<dyn StructuredAgent>, Issue> {
        Err(Issue::unsupported("model-call.structured"))
    }
}

/// One question with the context captured for it and the earlier turns of the same
/// conversation, oldest first.
#[derive(Debug, Clone, Default)]
pub struct AskRequest {
    pub question: String,
    /// The evidence for this turn (#12): what the Quick lane captured, or what the Hunter
    /// assembled once it is wired (#4).
    pub bundle: ContextBundle,
    pub history: Vec<ConversationTurn>,
}

/// One round of a bounded agent run (#430). Every round carries the initial bundle and history
/// beside the accumulated tool messages: the Messages API is stateless, so a later round has to
/// re-send the captured context, and the `Arc`s mean the run never copies it.
#[derive(Debug, Clone)]
pub struct AgentRound {
    /// Zero-based round index. The forced final round follows the normal rounds.
    pub round: u32,
    pub question: String,
    /// The initial bundle, re-sent on every round (a stateless provider needs it each time).
    pub bundle: Option<Arc<ContextBundle>>,
    /// The prior conversation, re-sent on every round.
    pub history: Option<Arc<Vec<ConversationTurn>>>,
    /// Tool turns accumulated so far.
    pub messages: Arc<Vec<AgentMessage>>,
    /// Empty on the forced final round.
    pub tools: Arc<Vec<AgentToolSpec>>,
    /// Tool-use guidance for a round that offers Tweakie's tools: appended to the system
    /// prompt. None on a single-turn round and on the forced final round.
    pub guidance: Option<String>,
    /// Set only on the final round: the budget is spent, answer with what you have.
    pub notice: Option<String>,
    /// Tool calls this run can still execute, including the current round. Set on a tool round
    /// after the first tool result; backends show it beside the last tool result.
    pub tool_calls_remaining: Option<u32>,
    pub target: TargetModel,
}

impl AgentRound {
    /// Whether text-shaped tool markup in this round is a call rather than prose. A normal tool
    /// round qualifies; so does the forced final round, which offers no tools but still belongs
    /// to a tool-capable run. A single-turn round stays unguarded, so its answer may quote the
    /// markup as prose.
    pub fn guards_tool_markup(&self) -> bool {
        !self.tools.is_empty() || self.notice.is_some()
    }

    /// P1's single-turn request, carried through the same port.
    pub fn single_turn(request: AskRequest, target: TargetModel) -> Self {
        Self {
            round: 0,
            question: request.question,
            bundle: Some(Arc::new(request.bundle)),
            history: Some(Arc::new(request.history)),
            messages: Arc::new(Vec::new()),
            tools: Arc::new(Vec::new()),
            guidance: None,
            notice: None,
            tool_calls_remaining: None,
            target,
        }
    }

    /// Runtime notices this round carries after its tool turns: how many tool calls remain, and
    /// the closing notice. A round with neither returns an empty list.
    pub fn runtime_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if let Some(remaining) = self.tool_calls_remaining {
            notices.push(match remaining {
                1 => "Tool calls remaining in this run: 1.".to_owned(),
                n => format!("Tool calls remaining in this run: {n}."),
            });
        }
        if let Some(notice) = &self.notice {
            notices.push(notice.clone());
        }
        notices
    }

    /// The single-turn view of this round, for a backend that cannot render tools. The tool
    /// turns and the closing notice have no place in an `AskRequest`; a `TweakieTools` backend
    /// must not use this.
    pub fn into_ask(self) -> AskRequest {
        AskRequest {
            question: self.question,
            bundle: self.bundle.as_deref().cloned().unwrap_or_default(),
            history: self.history.as_deref().cloned().unwrap_or_default(),
        }
    }
}

/// The provider-facing tool declaration: an MCP-shaped manifest without the hunt-only `tier`.
/// An `act` tool has no ladder rung, and inventing one would be a lie.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub side_effect: SideEffect,
}

impl From<&ToolManifest> for AgentToolSpec {
    fn from(manifest: &ToolManifest) -> Self {
        Self {
            name: manifest.name.clone(),
            description: manifest.description.clone(),
            input_schema: manifest.input_schema.clone(),
            side_effect: manifest.side_effect,
        }
    }
}

/// One turn of the tool conversation, in order, as the provider sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentMessage {
    AssistantText(String),
    AssistantToolCall(ToolCall),
    ToolResult(ToolResult),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    NotConfigured,
    Http {
        status: u16,
        message: String,
    },
    Api(String),
    /// The stream carried a tool call as visible text instead of the provider's tool protocol.
    /// Continuing would show the markup as an answer and save it into history (#546).
    Protocol(String),
    Refusal,
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => {
                f.write_str("No agent connected. Open Tweakie › Settings to add one.")
            }
            Self::Http { status, message } => {
                write!(f, "Agent request failed ({status}): {message}")
            }
            Self::Api(message) => write!(f, "Agent error: {message}"),
            Self::Protocol(message) => write!(f, "{message}"),
            Self::Refusal => f.write_str("The agent declined to answer this request."),
        }
    }
}

impl std::error::Error for AgentError {}
