//! The facade: everything other crates may use from `model-call`. Today it is the
//! provider interface of the Swift app's `AgentProvider`; `open(spec) -> AgentSession` (#50)
//! replaces it when the bridge exposes Tweakie's tools.

mod choice;
mod provider;

pub use crate::backends::anthropic::AnthropicProvider;
pub use crate::backends::claude_code::{ClaudeCodeEndpoint, ClaudeCodeProvider, ProxySettings};
pub use crate::backends::openai::OpenAiProvider;
pub use crate::check::test_connection;
pub use crate::model::ModelConfig;
pub use crate::stream::{AgentOutput, AnswerStream};
pub use choice::AgentChoice;
pub use provider::{
    AgentError, AgentMessage, AgentProvider, AgentRound, AgentToolSpec, AskRequest, ToolSupport,
};
