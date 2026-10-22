use std::fmt;
use std::future::Future;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tweakie_contracts::ContextPacket;

use tweakie_store::api::ConversationTurn;

/// A connected agent that can answer a question given Tweakie's context.
pub trait AgentProvider: Send + Sync {
    fn display_name(&self) -> String;

    /// Streams the answer as text chunks, interleaved with progress statuses. Must be called
    /// inside a Tokio runtime. Dropping the stream cancels the request.
    fn ask(&self, request: AskRequest) -> AnswerStream;
}

/// One question with the context captured for it and the earlier turns of the same
/// conversation, oldest first.
#[derive(Debug, Clone, Default)]
pub struct AskRequest {
    pub question: String,
    pub context: ContextPacket,
    pub history: Vec<ConversationTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutput {
    /// A chunk of the answer.
    Text(String),
    /// What the agent is doing right now, e.g. "Searching the web…".
    Status(String),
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

/// The answer as it streams in. Ends after the last chunk, or after one error.
pub struct AnswerStream {
    rx: mpsc::UnboundedReceiver<Result<AgentOutput, AgentError>>,
    task: JoinHandle<()>,
}

impl AnswerStream {
    /// Runs `produce` on the Tokio runtime. It sends outputs through the sender; its error,
    /// if any, becomes the stream's last item.
    pub fn spawn<F, Fut>(produce: F) -> Self
    where
        F: FnOnce(Sink) -> Fut,
        Fut: Future<Output = Result<(), AgentError>> + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let fut = produce(Sink(tx.clone()));
        let task = tokio::spawn(async move {
            if let Err(e) = fut.await {
                let _ = tx.send(Err(e));
            }
        });
        Self { rx, task }
    }

    pub async fn next(&mut self) -> Option<Result<AgentOutput, AgentError>> {
        self.rx.recv().await
    }

    /// Collects the whole answer text, ignoring statuses. Handy in tests and probes.
    pub async fn collect_text(mut self) -> Result<String, AgentError> {
        let mut answer = String::new();
        while let Some(item) = self.next().await {
            if let AgentOutput::Text(chunk) = item? {
                answer += &chunk;
            }
        }
        Ok(answer)
    }
}

impl Drop for AnswerStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Where a provider sends its outputs.
#[derive(Clone)]
pub struct Sink(mpsc::UnboundedSender<Result<AgentOutput, AgentError>>);

impl Sink {
    pub fn text(&self, chunk: impl Into<String>) {
        let _ = self.0.send(Ok(AgentOutput::Text(chunk.into())));
    }

    pub fn status(&self, status: impl Into<String>) {
        let _ = self.0.send(Ok(AgentOutput::Status(status.into())));
    }
}
