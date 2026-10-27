//! Claude via the Messages API over raw HTTP + SSE. Port of `AnthropicProvider.swift`.
//!
//! The base URL and model are configurable so the same provider can talk to a relay that speaks
//! the Anthropic protocol. Non-official endpoints only get the standard Messages API fields:
//! Tweakie's `output_config`/`fallbacks` extensions and their beta header are sent to Anthropic
//! itself, where they are supported.

use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tweakie_contracts::ContextPacket;
use tweakie_store::api::ConversationTurn;

use crate::api::{AgentError, AgentProvider, AskRequest};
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
        let mut content = Vec::new();
        if self.supports_images {
            content.extend(image_blocks(&request.context));
        }
        let text = if self.supports_images {
            TweakiePrompt::user_text(&request.question, &request.context)
        } else {
            TweakiePrompt::user_text_without_images(&request.question, &request.context)
        };
        content.push(json!({ "type": "text", "text": text }));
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

/// Every image, each after a text block naming it: the previous turn's tail, the earlier screens,
/// the current screen, then this turn's return tail.
pub(crate) fn image_blocks(context: &ContextPacket) -> Vec<Value> {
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
    for (label, jpeg) in TweakiePrompt::labelled_images(context) {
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

    fn ask(&self, request: AskRequest) -> AnswerStream {
        let api = self.make_request(&request);
        AnswerStream::spawn(|sink| stream(api, sink))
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
    while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|e| AgentError::Api(e.to_string()))?;
        for line in lines.push(&chunk) {
            match sse::parse(&line) {
                Some(sse::Event::Text(text)) => sink.text(text),
                Some(sse::Event::Stop(reason)) if reason == "refusal" => {
                    return Err(AgentError::Refusal);
                }
                Some(sse::Event::Error(message)) => return Err(AgentError::Api(message)),
                _ => {}
            }
        }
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
        Stop(String),
        Error(String),
        Other,
    }

    #[derive(Deserialize)]
    struct Payload {
        #[serde(rename = "type")]
        kind: Option<String>,
        delta: Option<Delta>,
        error: Option<ApiError>,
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
        let payload: Payload = serde_json::from_str(json).ok()?;
        let delta = payload.delta;
        Some(match payload.kind.as_deref()? {
            "content_block_delta" => match delta {
                Some(Delta {
                    kind: Some(k),
                    text: Some(text),
                    ..
                }) if k == "text_delta" => Event::Text(text),
                _ => Event::Other,
            },
            "message_delta" => match delta.and_then(|d| d.stop_reason) {
                Some(reason) => Event::Stop(reason),
                None => Event::Other,
            },
            "error" => Event::Error(
                payload
                    .error
                    .map_or_else(|| "unknown error".into(), |e| e.message),
            ),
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
    fn stop_reason() {
        let line = r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}"#;
        assert_eq!(parse(line), Some(Event::Stop("refusal".into())));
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

    fn packet() -> ContextPacket {
        ContextPacket {
            app_name: Some("Preview".into()),
            screenshot_jpeg: Some(vec![0xFF, 0xD8]),
            ..Default::default()
        }
    }

    #[test]
    fn earlier_screens_come_first_with_their_labels() {
        let context = ContextPacket {
            earlier_frames: vec![tweakie_contracts::EarlierFrame {
                display: 1,
                label: "Safari — \"Paper\", before switching to Xcode 2.0 s ago".into(),
                jpeg: vec![1],
            }],
            ..packet()
        };
        let blocks = image_blocks(&context);
        let kinds: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["text", "image", "text", "image"]);
        assert!(
            blocks[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Earlier screen: Safari")
        );
        assert_eq!(blocks[2]["text"], "Current screen:");
        let current_only = image_blocks(&packet());
        assert_eq!(current_only.len(), 2, "the current screen is labelled too");
        assert_eq!(current_only[0]["text"], "Current screen:");
    }

    #[test]
    fn request_shape() {
        let provider = AnthropicProvider::new("test-key");
        let request = provider.make_request(&AskRequest {
            question: "Where is this?".into(),
            context: packet(),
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
        assert_eq!(content[0]["text"], "Current screen:");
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
            context: packet(),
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
            context: packet(),
            history: vec![turn],
        });
        let messages = request.body["messages"].as_array().unwrap();
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, [Some("user"), Some("assistant"), Some("user")]);
        let first = messages[0]["content"].as_str().unwrap();
        assert!(first.ends_with("What is this?"));
        assert!(first.contains("app: Preview"));
        assert_eq!(messages[1]["content"], "A map of Paris.");
        assert_eq!(messages[2]["content"][0]["text"], "Current screen:");
        assert_eq!(messages[2]["content"][1]["type"], "image");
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
    fn stored_key_wins() {
        assert_eq!(
            AnthropicProvider::from_credentials(Some("sk-1".into())).map(|p| p.api_key),
            Some("sk-1".into())
        );
    }
}
