//! The facade: everything other crates may use from `inference`.

use common::Cancel;
use contracts::{Budget, Issue, IssueKind};
use serde_json::Value;

use crate::clients::Client;
pub use crate::clients::{
    ANTHROPIC_BASE_URL, ANTHROPIC_DEFAULT_MODEL, AnthropicAuth, Backend, DEFAULT_MAX_TOKENS,
    InferenceConfig, OPENAI_BASE_URL,
};
pub use crate::judge::{JudgeInput, MAX_LINE_CHARS, judge};
pub use crate::schema::Schema;

/// Everything a one-shot structured call needs. The caller supplies the schema; the agent
/// parses the returned value into its own type.
pub struct StructuredRequest<'a> {
    pub system: &'a str,
    pub prompt: &'a str,
    pub images: &'a [Vec<u8>],
    pub schema: &'a Value,
    pub budget: Budget,
    pub cancel: &'a Cancel,
}

/// A one-shot structured call over an already-configured connection. [`Inference`] implements it
/// for the API backends; the Agent Bridge implements it for the connection it owns, so callers
/// like the proactive judge share the ask's endpoint, key and proxy instead of rebuilding them.
pub trait StructuredAgent: Send + Sync {
    fn infer_value(&self, request: StructuredRequest<'_>) -> Result<Value, Issue>;

    /// The model id this agent sends, when it has one; the usage record names the model.
    fn model(&self) -> Option<String> {
        None
    }
}

/// One-shot structured model calls. Unconfigured until [`Inference::new`] is given a backend and
/// credentials; the caller keeps the API key in the OS secret store and passes it in.
#[derive(Debug, Default)]
pub struct Inference {
    client: Option<Client>,
}

impl Inference {
    /// A client for the configured backend. Fails with a short issue when the configuration
    /// cannot reach a model (an Anthropic key or an OpenAI-compatible model id is missing).
    pub fn new(config: InferenceConfig) -> Result<Self, Issue> {
        Ok(Self {
            client: Some(Client::new(config)?),
        })
    }

    /// `infer::<T>(prompt, images) -> T`: one model call whose answer is parsed as `T`. The
    /// request carries `T::json_schema()` and forces the answer tool, so the model returns
    /// structured data rather than prose. `images` are JPEGs. Obeys `budget.time` as the upper
    /// bound on the call and stops before starting when `cancel` is already set. An unconfigured
    /// `Inference` returns an `Unsupported` issue.
    pub fn infer<T: Schema>(
        &self,
        prompt: &str,
        images: &[Vec<u8>],
        budget: Budget,
        cancel: Cancel,
    ) -> Result<T, Issue> {
        self.infer_with_system("", prompt, images, budget, cancel)
    }

    /// [`Inference::infer`] with a system prompt. The judge uses this so its short instructions
    /// are a role of their own rather than part of the user turn (#335); an empty `system` is
    /// exactly [`Inference::infer`].
    pub fn infer_with_system<T: Schema>(
        &self,
        system: &str,
        prompt: &str,
        images: &[Vec<u8>],
        budget: Budget,
        cancel: Cancel,
    ) -> Result<T, Issue> {
        let schema = T::json_schema();
        let value = self.infer_value(StructuredRequest {
            system,
            prompt,
            images,
            schema: &schema,
            budget,
            cancel: &cancel,
        })?;
        serde_json::from_value(value).map_err(schema_issue)
    }
}

impl StructuredAgent for Inference {
    fn infer_value(&self, request: StructuredRequest<'_>) -> Result<Value, Issue> {
        let Some(client) = &self.client else {
            return Err(Issue::unsupported("inference.infer"));
        };
        client.infer_value(
            request.system,
            request.prompt,
            request.images,
            request.schema.clone(),
            request.budget,
            request.cancel,
        )
    }

    fn model(&self) -> Option<String> {
        self.client.as_ref().map(|client| client.model().to_owned())
    }
}

fn schema_issue(error: serde_json::Error) -> Issue {
    Issue::new(
        IssueKind::Failed,
        format!("inference: the answer did not match the schema: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Answer {
        value: u32,
    }

    impl Schema for Answer {
        fn json_schema() -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "value": { "type": "integer" } },
                "required": ["value"],
            })
        }
    }

    #[test]
    fn infer_is_unsupported_until_configured() {
        let result = Inference::default().infer::<Answer>(
            "what is this?",
            &[],
            Budget::default(),
            Cancel::default(),
        );
        assert_eq!(result.err(), Some(Issue::unsupported("inference.infer")));
    }

    #[test]
    fn a_cancelled_call_does_not_reach_the_network() {
        let inference = Inference::new(InferenceConfig {
            backend: Backend::OpenAiCompatible,
            base_url: Some("http://127.0.0.1:9/v1".into()),
            model: Some("mock".into()),
            api_key: None,
            ..InferenceConfig::default()
        })
        .expect("configured");
        let cancel = Cancel::default();
        cancel.cancel();
        let issue = inference
            .infer::<Answer>("what?", &[], Budget::default(), cancel)
            .unwrap_err();
        assert_eq!(issue.kind, contracts::IssueKind::Cancelled);
    }

    #[test]
    fn an_openai_call_returns_the_parsed_answer() {
        let (base, server) = serve_once(
            r#"{"choices":[{"message":{"tool_calls":[{"type":"function","function":{"name":"answer","arguments":"{\"value\":42}"}}]}}]}"#,
        );
        let inference = Inference::new(InferenceConfig {
            backend: Backend::OpenAiCompatible,
            base_url: Some(format!("{base}/v1")),
            model: Some("mock-model".into()),
            api_key: Some("sk-test".into()),
            ..InferenceConfig::default()
        })
        .expect("configured");
        let answer: Answer = inference
            .infer(
                "what?",
                &[vec![0xFF, 0xD8]],
                Budget {
                    tokens: Some(16),
                    ..Budget::default()
                },
                Cancel::default(),
            )
            .expect("an answer");
        assert_eq!(answer, Answer { value: 42 });

        let request = server.join().expect("server");
        assert_eq!(request["model"], "mock-model");
        assert_eq!(
            request["max_tokens"], 16,
            "the token budget caps the answer"
        );
        assert_eq!(request["messages"][0]["content"][0]["type"], "image_url");
        assert_eq!(request["tools"][0]["function"]["name"], "answer");
        assert_eq!(
            request["tools"][0]["function"]["parameters"],
            Answer::json_schema()
        );
        assert_eq!(
            request["tool_choice"]["function"]["name"], "answer",
            "the tool is forced"
        );
    }

    #[test]
    fn an_anthropic_call_returns_the_parsed_answer() {
        let (base, server) =
            serve_once(r#"{"content":[{"type":"tool_use","name":"answer","input":{"value":7}}]}"#);
        let inference = Inference::new(InferenceConfig {
            backend: Backend::Anthropic,
            base_url: Some(base),
            model: Some("mock-model".into()),
            api_key: Some("sk-test".into()),
            max_tokens: 128,
            ..InferenceConfig::default()
        })
        .expect("configured");
        let answer: Answer = inference
            .infer("what?", &[], Budget::default(), Cancel::default())
            .expect("an answer");
        assert_eq!(answer, Answer { value: 7 });

        let request = server.join().expect("server");
        assert_eq!(request["model"], "mock-model");
        assert_eq!(request["tools"][0]["name"], "answer");
        assert_eq!(request["tool_choice"]["type"], "tool");
    }

    #[test]
    fn a_system_prompt_is_a_role_of_its_own_on_both_backends() {
        let (base, server) = serve_once(
            r#"{"choices":[{"message":{"tool_calls":[{"type":"function","function":{"name":"answer","arguments":"{\"value\":1}"}}]}}]}"#,
        );
        let inference = Inference::new(InferenceConfig {
            backend: Backend::OpenAiCompatible,
            base_url: Some(format!("{base}/v1")),
            model: Some("mock-model".into()),
            api_key: Some("sk-test".into()),
            max_tokens: 128,
            ..InferenceConfig::default()
        })
        .expect("configured");
        let answer: Answer = inference
            .infer_with_system(
                "judge rules",
                "what?",
                &[],
                Budget::default(),
                Cancel::default(),
            )
            .expect("an answer");
        assert_eq!(answer, Answer { value: 1 });
        let request = server.join().expect("server");
        assert_eq!(request["messages"][0]["role"], "system");
        assert_eq!(request["messages"][0]["content"], "judge rules");
        assert_eq!(request["messages"][1]["role"], "user");

        let (base, server) =
            serve_once(r#"{"content":[{"type":"tool_use","name":"answer","input":{"value":2}}]}"#);
        let inference = Inference::new(InferenceConfig {
            backend: Backend::Anthropic,
            base_url: Some(base),
            model: Some("mock-model".into()),
            api_key: Some("sk-test".into()),
            max_tokens: 128,
            ..InferenceConfig::default()
        })
        .expect("configured");
        let answer: Answer = inference
            .infer_with_system(
                "judge rules",
                "what?",
                &[],
                Budget::default(),
                Cancel::default(),
            )
            .expect("an answer");
        assert_eq!(answer, Answer { value: 2 });
        let request = server.join().expect("server");
        assert_eq!(request["system"], "judge rules");
        assert_eq!(
            request["messages"].as_array().map(Vec::len),
            Some(1),
            "the system prompt is not a message on Anthropic"
        );
    }

    /// A one-shot HTTP server on loopback: answers every call with `body` and hands back the
    /// request JSON it received.
    fn serve_once(body: &'static str) -> (String, JoinHandle<serde_json::Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let request = read_request(&mut stream);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).expect("write");
            request
        });
        (format!("http://{address}"), handle)
    }

    fn read_request(stream: &mut std::net::TcpStream) -> serde_json::Value {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).expect("read");
            assert!(read > 0, "the client closed before its headers");
            data.extend_from_slice(&buffer[..read]);
            if let Some(index) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&data[..header_end]);
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.trim().parse::<usize>().expect("content-length"))
            .expect("content-length");
        while data.len() < header_end + length {
            let read = stream.read(&mut buffer).expect("read");
            assert!(read > 0, "the client closed before its body");
            data.extend_from_slice(&buffer[..read]);
        }
        serde_json::from_slice(&data[header_end..header_end + length]).expect("request JSON")
    }
}
