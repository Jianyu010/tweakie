use std::future::Future;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::api::AgentError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutput {
    /// A chunk of the answer.
    Text(String),
    /// What the agent is doing right now, e.g. "Searching the web…".
    Status(String),
    /// What the request cost, when the backend reports it: sent once, after the last text chunk.
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
}

/// The answer as it streams in. Ends after the last chunk, or after one error.
pub struct AnswerStream {
    rx: mpsc::UnboundedReceiver<Result<AgentOutput, AgentError>>,
    task: JoinHandle<()>,
}

impl AnswerStream {
    /// Runs `produce` on the Tokio runtime. It sends outputs through the sender; its error,
    /// if any, becomes the stream's last item.
    pub(crate) fn spawn<F, Fut>(produce: F) -> Self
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
pub(crate) struct Sink(mpsc::UnboundedSender<Result<AgentOutput, AgentError>>);

impl Sink {
    pub fn text(&self, chunk: impl Into<String>) {
        let _ = self.0.send(Ok(AgentOutput::Text(chunk.into())));
    }

    pub fn status(&self, status: impl Into<String>) {
        let _ = self.0.send(Ok(AgentOutput::Status(status.into())));
    }

    pub fn usage(&self, input_tokens: u64, output_tokens: u64) {
        let _ = self.0.send(Ok(AgentOutput::Usage {
            input_tokens,
            output_tokens,
        }));
    }
}
