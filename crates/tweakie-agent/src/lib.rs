//! Model backends. Tweakie owns context; providers own the thinking.
//!
//! Port of `Sources/TweakieCore/Agent`: [`AnthropicProvider`] (Messages API over SSE) and
//! [`ClaudeCodeProvider`] (the local `claude` CLI in headless mode), the shared prompt, and
//! the conversation history store. Nothing here touches the OS beyond files, processes and
//! HTTP; secrets come from the caller (the app reads them through `OsDriver::secret_get`).

mod anthropic;
mod choice;
mod claude_code;
mod conversation;
mod prompt;
mod provider;

pub use anthropic::AnthropicProvider;
pub use choice::AgentChoice;
pub use claude_code::{ClaudeCodeProvider, ProxySettings};
pub use conversation::{Conversation, ConversationStore, ConversationTurn};
pub use prompt::TweakiePrompt;
pub use provider::{AgentError, AgentOutput, AgentProvider, AnswerStream, AskRequest, Sink};
