//! Claude via the Messages API over raw HTTP + SSE. Port of `AnthropicProvider.swift`.
//!
//! The base URL and model are configurable so the same provider can talk to a relay that speaks
//! the Anthropic protocol. Non-official endpoints only get the standard Messages API fields:
//! Tweakie's `output_config`/`fallbacks` extensions and their beta header are sent to Anthropic
//! itself, where they are supported.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use inference::api::{Backend, DEFAULT_MAX_TOKENS, Inference, InferenceConfig, StructuredAgent};
use media_manager::api::ConversationTurn;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{AgentError, AgentProvider, AgentRound, AskRequest, ToolSupport};
use crate::http::{ApiRequest, LineBuffer};
use crate::model::{ModelConfig, anthropic_endpoint, env_value};
use crate::prompt::TweakiePrompt;
use crate::stream::{AnswerStream, Sink};

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    pub api_key: String,
    pub model: String,
    /// low | medium | high | xhigh | max. Thinking is always on for Opus 5.5; effort is the dial.
    pub effort: String,
    pub max_tokens: u32,
    /// API root: `https://api.anthropic.com`, a relay root, or a full Messages endpoint.
    pub base_url: String,
    /// False for text-only models: the screenshot is left out, the text context stays.
    pub supports_images: bool,
}

impl AnthropicProvider {
    /// Secret-storage account the API key is kept under.
    pub const SECRET_ACCOUNT: &'static str = "anthropic-api-key";

    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            model: DEFAULT_MODEL.into(),
            effort: "medium".into(),
            max_tokens: 16_000,
            base_url: DEFAULT_BASE_URL.into(),
            supports_images: true,
        }
    }

    /// `stored` (secret storage) wins over the environment for local development. Claude Code
    /// uses `ANTHROPIC_AUTH_TOKEN` for relays and `ANTHROPIC_API_KEY` for the official API, so
    /// both are accepted. The base URL and model come from Settings only; environment variables
    /// set by other tools must not silently change which model Tweakie talks to.
    pub fn from_config(stored: Option<String>, config: &ModelConfig) -> Option<Self> {
        let api_key = stored
            .filter(|k| !k.trim().is_empty())
            .or_else(|| env_value("ANTHROPIC_API_KEY"))
            .or_else(|| env_value("ANTHROPIC_AUTH_TOKEN"))?;
        let mut provider = Self::new(api_key.trim());
        provider.base_url = config
            .base_url()
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_BASE_URL.into());
        provider.model = config
            .model()
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_MODEL.into());
        provider.supports_images = config.supports_images;
        Some(provider)
    }

    /// The version without a model config, kept for callers that only have a key.
    pub fn from_credentials(stored: Option<String>) -> Option<Self> {
        Self::from_config(stored, &ModelConfig::default())
    }

    fn is_official(&self) -> bool {
        matches!(
            self.base_url
                .trim()
                .trim_end_matches('/')
                .strip_prefix(DEFAULT_BASE_URL),
            Some("" | "/v1" | "/v1/messages")
        )
    }

    pub(crate) fn make_request(&self, request: &AskRequest) -> ApiRequest {
        let rendered = crate::render::render(&request.bundle, self.supports_images);
        let mut content = image_blocks(&rendered.images);
        content.push(json!({
            "type": "text",
            "text": TweakiePrompt::user_text(&request.question, &rendered.text),
        }));
        let mut messages = Self::messages(&request.history);
        messages.push(json!({ "role": "user", "content": content }));

        let mut headers = vec![
            ("content-type", "application/json".into()),
            ("x-api-key", self.api_key.clone()),
            ("anthropic-version", "2023-06-01".into()),
        ];
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "stream": true,
            "system": TweakiePrompt::system(false),
            "messages": messages,
        });
        if self.is_official() {
            headers.push(("anthropic-beta", "server-side-fallback-2026-07-01".into()));
            body["output_config"] = json!({ "effort": self.effort });
            // On a safety-classifier refusal, let the API re-route to a suitable model.
            body["fallbacks"] = json!("default");
        }

        ApiRequest {
            url: anthropic_endpoint(&self.base_url),
            headers,
            body,
        }
    }

    /// Earlier turns as alternating text-only user/assistant messages.
    fn messages(history: &[ConversationTurn]) -> Vec<Value> {
        history
            .iter()
            .flat_map(|turn| {
                [
                    json!({
                        "role": "user",
                        "content": TweakiePrompt::user_text_with(&turn.question, &turn.context_description),
                    }),
                    json!({ "role": "assistant", "content": turn.answer }),
                ]
            })
            .collect()
    }
}

/// Every image, each after a text block naming it, in the bundle's order.
pub(crate) fn image_blocks(images: &[(String, &[u8])]) -> Vec<Value> {
    let image = |jpeg: &[u8]| {
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/jpeg",
                "data": base64::engine::general_purpose::STANDARD.encode(jpeg),
            },
        })
    };
    let mut blocks = Vec::new();
    for (label, jpeg) in images {
        blocks.push(json!({ "type": "text", "text": label }));
        blocks.push(image(jpeg));
    }
    blocks
}

impl AgentProvider for AnthropicProvider {
    fn display_name(&self) -> String {
        // A custom URL may serve any model (DeepSeek, local models, …); only Anthropic's own
        // endpoint is definitely Claude.
        if self.is_official() {
            format!("Claude ({})", self.model)
        } else {
            format!("Anthropic-compatible ({})", self.model)
        }
    }

    fn supports_images(&self) -> bool {
        self.supports_images
    }

    /// The Messages API accepts `tools`; the adapter lands in #431. Until then an agent-loop
    /// request degrades to a single turn with a note rather than sending tools that are dropped.
    fn tool_support(&self) -> ToolSupport {
        ToolSupport::Unsupported
    }

    fn ask(&self, request: AskRequest) -> AnswerStream {
        let api = self.make_request(&request);
        AnswerStream::spawn(|sink| stream(api, sink))
    }

    /// Single-turn for now; the adapter that renders `tools`/`messages` lands in #431.
    fn ask_round(&self, round: AgentRound) -> AnswerStream {
        self.ask(round.into_ask())
    }

    fn structured(&self) -> Result<Arc<dyn StructuredAgent>, contracts::Issue> {
        let inference = Inference::new(InferenceConfig {
            backend: Backend::Anthropic,
            base_url: Some(self.base_url.clone()),
            model: Some(self.model.clone()),
            api_key: Some(self.api_key.clone()),
            max_tokens: DEFAULT_MAX_TOKENS,
            ..InferenceConfig::default()
        })?;
        Ok(Arc::new(inference))
    }
}

async fn stream(api: ApiRequest, sink: Sink) -> Result<(), AgentError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| AgentError::Api(e.to_string()))?;
    let mut builder = client.post(api.url).body(api.body.to_string());
    for (name, value) in &api.headers {
        builder = builder.header(*name, value);
    }
    let response = builder
        .send()
        .await
        .map_err(|e| AgentError::Api(e.to_string()))?;

    let status = response.status().as_u16();
    if status != 200 {
        let raw = response.text().await.unwrap_or_default();
        let message = sse::error_message(&raw).unwrap_or(raw);
        return Err(AgentError::Http { status, message });
    }

    let mut bytes = response.bytes_stream();
    let mut lines = LineBuffer::default();
    let mut input_tokens = None;
    let mut output_tokens = None;
    while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|e| AgentError::Api(e.to_string()))?;
        for line in lines.push(&chunk) {
            match sse::parse(&line) {
                Some(sse::Event::Text(text)) => sink.text(text),
                Some(sse::Event::Start {
                    input_tokens: reported,
                }) => input_tokens = Some(reported),
                Some(sse::Event::Delta {
                    stop_reason,
                    input_tokens: reported_input,
                    output_tokens: reported_output,
                }) => {
                    // Some Anthropic-compatible relays report the prompt cost only here, with
                    // zeros in `message_start`; when both say, the final event wins.
                    if let Some(reported) = reported_input {
                        input_tokens = Some(reported);
                    }
                    if let Some(reported) = reported_output {
                        output_tokens = Some(reported);
                    }
                    if stop_reason.as_deref() == Some("refusal") {
                        return Err(AgentError::Refusal);
                    }
                }
                Some(sse::Event::Error(message)) => return Err(AgentError::Api(message)),
                _ => {}
            }
        }
    }
    if let (Some(input), Some(output)) = (input_tokens, output_tokens) {
        sink.usage(input, output);
    }
    Ok(())
}

/// Parses Messages API server-sent events. Each `data:` line carries a complete JSON event,
/// so lines are handled independently (blank separator lines are ignored).
pub(crate) mod sse {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    pub enum Event {
        Text(String),
        /// `message_start`: what the request's prompt cost.
        Start {
            input_tokens: u64,
        },
        /// `message_delta`: the run's stop reason and its cumulative token counts.
        Delta {
            stop_reason: Option<String>,
            input_tokens: Option<u64>,
            output_tokens: Option<u64>,
        },
        Error(String),
        Other,
    }

    #[derive(Deserialize)]
    struct Payload {
        #[serde(rename = "type")]
        kind: Option<String>,
        message: Option<Message>,
        delta: Option<Delta>,
        usage: Option<Usage>,
        error: Option<ApiError>,
    }

    #[derive(Deserialize)]
    struct Message {
        usage: Option<Usage>,
    }

    #[derive(Deserialize)]
    struct Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    }

    #[derive(Deserialize)]
    struct Delta {
        #[serde(rename = "type")]
        kind: Option<String>,
        text: Option<String>,
        stop_reason: Option<String>,
    }

    #[derive(Deserialize)]
    struct ApiError {
        message: String,
    }

    pub fn parse(line: &str) -> Option<Event> {
        let json = line.strip_prefix("data:")?.trim();
        let Payload {
            kind,
            message,
            delta,
            usage,
            error,
        } = serde_json::from_str(json).ok()?;
        Some(match kind?.as_str() {
            "content_block_delta" => match delta {
                Some(Delta {
                    kind: Some(k),
                    text: Some(text),
                    ..
                }) if k == "text_delta" => Event::Text(text),
                _ => Event::Other,
            },
            "message_start" => match message.and_then(|m| m.usage) {
                Some(Usage {
                    input_tokens: Some(input_tokens),
                    ..
                }) => Event::Start { input_tokens },
                _ => Event::Other,
            },
            "message_delta" => Event::Delta {
                stop_reason: delta.and_then(|d| d.stop_reason),
                input_tokens: usage.as_ref().and_then(|u| u.input_tokens),
                output_tokens: usage.and_then(|u| u.output_tokens),
            },
            "error" => Event::Error(error.map_or_else(|| "unknown error".into(), |e| e.message)),
            _ => Event::Other,
        })
    }

    /// Extracts `error.message` from a non-streaming JSON error body.
    pub fn error_message(body: &str) -> Option<String> {
        serde_json::from_str::<Payload>(body)
            .ok()?
            .error
            .map(|e| e.message)
    }
}

#[cfg(test)]
mod tests {
    use super::sse::{Event, parse};
    use super::*;
    use contracts::ContextBundle;

    #[test]
    fn text_delta() {
        let line = r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#;
        assert_eq!(parse(line), Some(Event::Text("Hello".into())));
    }

    #[test]
    fn thinking_delta_is_ignored() {
        let line = r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#;
        assert_eq!(parse(line), Some(Event::Other));
    }

    #[test]
    fn message_start_reports_prompt_tokens() {
        let line = r#"data: {"type":"message_start","message":{"id":"m","usage":{"input_tokens":1200,"output_tokens":1}}}"#;
        assert_eq!(parse(line), Some(Event::Start { input_tokens: 1200 }));
    }

    #[test]
    fn message_delta_reports_stop_reason_and_output_tokens() {
        let line = r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}"#;
        assert_eq!(
            parse(line),
            Some(Event::Delta {
                stop_reason: Some("refusal".into()),
                input_tokens: None,
                output_tokens: Some(1),
            })
        );
    }

    #[test]
    fn a_message_delta_with_only_usage_still_reports_it() {
        let line = r#"data: {"type":"message_delta","delta":{},"usage":{"output_tokens":42}}"#;
        assert_eq!(
            parse(line),
            Some(Event::Delta {
                stop_reason: None,
                input_tokens: None,
                output_tokens: Some(42),
            })
        );
    }

    #[test]
    fn a_relay_may_report_the_prompt_cost_only_in_the_delta() {
        let line = r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":32,"output_tokens":16}}"#;
        assert_eq!(
            parse(line),
            Some(Event::Delta {
                stop_reason: Some("end_turn".into()),
                input_tokens: Some(32),
                output_tokens: Some(16),
            })
        );
    }

    #[test]
    fn error_event() {
        let line =
            r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(parse(line), Some(Event::Error("Overloaded".into())));
    }

    #[test]
    fn non_data_lines_ignored() {
        assert_eq!(parse("event: message_start"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn error_body() {
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        assert_eq!(
            sse::error_message(body).as_deref(),
            Some("invalid x-api-key")
        );
        assert_eq!(sse::error_message("<html>"), None);
    }

    fn packet() -> ContextBundle {
        use crate::render::fixtures;
        fixtures::bundle(vec![
            fixtures::window("Preview"),
            fixtures::image("Current screen", &[0xFF, 0xD8]),
        ])
    }

    #[test]
    fn earlier_screens_come_first_under_fixed_labels() {
        use crate::render::fixtures;
        let earlier = "Safari — \"Paper\", before switching to Xcode 2.0 s ago";
        let bundle = fixtures::bundle(vec![
            fixtures::image(earlier, &[1]),
            fixtures::image("Current screen", &[9]),
        ]);
        let rendered = crate::render::render(&bundle, true);
        let blocks = image_blocks(&rendered.images);
        let kinds: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["text", "image", "text", "image"]);
        // The window title stays inside the fenced item's `source` attribute, not in the label.
        assert_eq!(blocks[0]["text"], "Image 1 (screenshot):");
        assert_eq!(blocks[1]["source"]["data"], "AQ==");
        assert_eq!(blocks[2]["text"], "Image 2 (screenshot):");
        assert_eq!(blocks[3]["source"]["data"], "CQ==");
    }

    #[test]
    fn request_shape() {
        let provider = AnthropicProvider::new("test-key");
        let request = provider.make_request(&AskRequest {
            question: "Where is this?".into(),
            bundle: packet(),
            history: vec![],
        });

        assert_eq!(request.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(request.header("x-api-key"), Some("test-key"));
        assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(
            request.header("anthropic-beta"),
            Some("server-side-fallback-2026-07-01")
        );

        let body = &request.body;
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["stream"], true);
        assert!(body.get("thinking").is_none());
        assert_eq!(body["output_config"]["effort"], "medium");
        assert_eq!(body["fallbacks"], "default");

        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "Image 1 (screenshot):");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["data"], "/9g=");
        let text = content.last().unwrap()["text"].as_str().unwrap();
        assert!(text.ends_with("Where is this?"));
        assert!(text.contains("app: Preview"));
    }

    #[test]
    fn official_endpoint_spellings_keep_the_extensions() {
        for base_url in [
            DEFAULT_BASE_URL,
            "https://api.anthropic.com/v1",
            "https://api.anthropic.com/v1/",
            "https://api.anthropic.com/v1/messages",
        ] {
            let provider = AnthropicProvider {
                base_url: base_url.into(),
                ..AnthropicProvider::new("k")
            };
            assert!(provider.is_official(), "{base_url}");
        }
        let relay = AnthropicProvider {
            base_url: "https://relay.example/v1".into(),
            ..AnthropicProvider::new("k")
        };
        assert!(!relay.is_official());
    }

    #[test]
    fn custom_endpoint_gets_only_standard_fields() {
        let provider = AnthropicProvider {
            base_url: "https://relay.example/v1".into(),
            model: "claude-sonnet-5".into(),
            supports_images: false,
            ..AnthropicProvider::new("relay-key")
        };
        let request = provider.make_request(&AskRequest {
            question: "What is this?".into(),
            bundle: packet(),
            history: vec![],
        });

        assert_eq!(request.url, "https://relay.example/v1/messages");
        assert_eq!(request.header("x-api-key"), Some("relay-key"));
        assert_eq!(request.header("anthropic-beta"), None);
        assert_eq!(request.body["model"], "claude-sonnet-5");
        assert!(request.body.get("output_config").is_none());
        assert!(request.body.get("fallbacks").is_none());
        let content = request.body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
    }

    #[test]
    fn sends_earlier_turns_as_messages() {
        let provider = AnthropicProvider::new("k");
        let turn = ConversationTurn::new("What is this?", "A map of Paris.", "app: Preview");
        let request = provider.make_request(&AskRequest {
            question: "And the river?".into(),
            bundle: packet(),
            history: vec![turn],
        });
        let messages = request.body["messages"].as_array().unwrap();
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, [Some("user"), Some("assistant"), Some("user")]);
        let first = messages[0]["content"].as_str().unwrap();
        assert!(first.ends_with("What is this?"));
        assert!(first.contains("app: Preview"));
        assert_eq!(messages[1]["content"], "A map of Paris.");
        assert_eq!(messages[2]["content"][0]["text"], "Image 1 (screenshot):");
        assert_eq!(messages[2]["content"][1]["type"], "image");
    }

    #[test]
    fn a_bubble_turn_sends_its_observation_without_a_user_question() {
        let provider = AnthropicProvider::new("k");
        let turn = ConversationTurn::new("", "This test looks flaky.", "app: Preview");
        let request = provider.make_request(&AskRequest {
            question: "Why?".into(),
            bundle: packet(),
            history: vec![turn],
        });
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(
            messages[0]["content"],
            "<context>\napp: Preview\n</context>"
        );
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "This test looks flaky.");
    }

    #[test]
    fn only_the_official_endpoint_is_called_claude() {
        let official = AnthropicProvider::new("k");
        assert_eq!(official.display_name(), "Claude (claude-opus-5-5)");

        let relay = AnthropicProvider {
            base_url: "https://relay.example".into(),
            model: "relay-model".into(),
            ..AnthropicProvider::new("k")
        };
        assert_eq!(relay.display_name(), "Anthropic-compatible (relay-model)");
    }

    #[test]
    fn structured_uses_the_asks_connection() {
        // #415: Settings is configured once. A plaintext relay is used as given, and the
        // one-shot call names the same model as the ask.
        let provider = AnthropicProvider {
            base_url: "http://relay.example:8080".into(),
            model: "relay-model".into(),
            ..AnthropicProvider::new("relay-key")
        };
        let agent = provider.structured().expect("a one-shot endpoint");
        assert_eq!(agent.model().as_deref(), Some("relay-model"));
    }

    #[test]
    fn stored_key_wins() {
        assert_eq!(
            AnthropicProvider::from_credentials(Some("sk-1".into())).map(|p| p.api_key),
            Some("sk-1".into())
        );
    }
}
