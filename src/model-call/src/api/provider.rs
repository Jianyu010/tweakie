use std::fmt;
use std::sync::Arc;

use contracts::{ContextBundle, Issue};
use inference::api::StructuredAgent;
use media_manager::api::ConversationTurn;

use crate::stream::AnswerStream;

/// A connected agent that can answer a question given Tweakie's context.
pub trait AgentProvider: Send + Sync {
    fn display_name(&self) -> String;

    /// Whether this provider is sent images. The Hunter plans no image tier for a text-only
    /// model, so the bundle it assembles is what the provider can actually carry (#4). Required,
    /// not defaulted: every provider must state what its renderer does, so a text-only backend
    /// can never inherit image support by omission.
    fn supports_images(&self) -> bool;

    /// Streams the answer as text chunks, interleaved with progress statuses. Must be called
    /// inside a Tokio runtime. Dropping the stream cancels the request.
    fn ask(&self, request: AskRequest) -> AnswerStream;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    NotConfigured,
    Http { status: u16, message: String },
    Api(String),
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
            Self::Refusal => f.write_str("The agent declined to answer this request."),
        }
    }
}

impl std::error::Error for AgentError {}
