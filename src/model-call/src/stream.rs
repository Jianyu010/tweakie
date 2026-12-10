use std::future::Future;

use contracts::ToolCall;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::api::AgentError;

#[derive(Debug, Clone, PartialEq)]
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
    /// The model asked for a Tweakie tool (#430). A stream that carries this ends after it; the
    /// caller runs the tool and opens the next round with the result.
    ToolCall(ToolCall),
}

/// The answer as it streams in. Ends after the last chunk, or after one error.
pub struct AnswerStream {
    rx: mpsc::UnboundedReceiver<Result<AgentOutput, AgentError>>,
    task: Option<JoinHandle<()>>,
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
        Self {
            rx,
            task: Some(task),
        }
    }

    /// A finite stream that yields `outputs` in order and then ends, with no producer task.
    /// Adapters and tests use it to fake a session without a runtime; dropping it closes the
    /// channel, so a later send from a wrapper fails rather than reaching a reader.
    pub fn from_outputs(
        outputs: impl IntoIterator<Item = Result<AgentOutput, AgentError>>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        for output in outputs {
            let _ = tx.send(output);
        }
        drop(tx);
        Self { rx, task: None }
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
        if let Some(task) = self.task.take() {
            task.abort();
        }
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

    pub fn tool_call(&self, call: ToolCall) {
        let _ = self.0.send(Ok(AgentOutput::ToolCall(call)));
    }

    /// A sink and its receiver, so a test can assert the order of what a producer sent.
    #[cfg(test)]
    pub(crate) fn test_pair() -> (
        Self,
        mpsc::UnboundedReceiver<Result<AgentOutput, AgentError>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(tx), rx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// Marks that the producer future was dropped (aborted) rather than completed.
    struct Mark(Arc<AtomicBool>);

    impl Drop for Mark {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn from_outputs_yields_in_order_and_ends() {
        let mut stream = AnswerStream::from_outputs([
            Ok(AgentOutput::Text("a".into())),
            Ok(AgentOutput::Status("working".into())),
            Ok(AgentOutput::Usage {
                input_tokens: 3,
                output_tokens: 4,
            }),
        ]);
        assert_eq!(stream.next().await, Some(Ok(AgentOutput::Text("a".into()))));
        assert_eq!(
            stream.next().await,
            Some(Ok(AgentOutput::Status("working".into())))
        );
        assert!(matches!(
            stream.next().await,
            Some(Ok(AgentOutput::Usage {
                input_tokens: 3,
                output_tokens: 4
            }))
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn dropping_the_stream_aborts_the_producer() {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dropped);
        let stream = AnswerStream::spawn(move |sink| async move {
            let _mark = Mark(flag);
            loop {
                sink.text("x");
                tokio::task::yield_now().await;
            }
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        drop(stream);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            dropped.load(Ordering::SeqCst),
            "the producer task outlived the stream"
        );
    }
}
