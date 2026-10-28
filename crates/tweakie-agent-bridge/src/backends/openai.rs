//! Any OpenAI-compatible chat-completions endpoint (OpenAI, DeepSeek, a local gateway, ...).
//!
//! The endpoint streams `chat/completions` SSE. The screenshot is sent as a base64 `image_url`
//! part when the configured model accepts images; text-only models get the same context without
//! it, so they still answer from the app, window title, URL, selection and cursor.

use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tweakie_contracts::ContextPacket;
use tweakie_store::api::ConversationTurn;

use crate::api::{AgentError, AgentProvider, AskRequest};
use crate::http::{ApiRequest, LineBuffer};
use crate::model::{ModelConfig, env_value, openai_chat_endpoint};
use crate::prompt::TweakiePrompt;
use crate::stream::{AnswerStream, Sink};

/// Endpoint used when Settings has no base URL. OpenAI's API root.
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// A model behind an OpenAI-compatible API.
#[derive(Debug, Clone)]
pub struct OpenAiProvider {
    /// Optional: local gateways often need no key.
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub supports_images: bool,
}

impl OpenAiProvider {
    /// Secret-storage account the API key is kept under.
    pub const SECRET_ACCOUNT: &'static str = "openai-api-key";

    /// `stored` (secret storage) wins over `OPENAI_API_KEY` for local development. The base URL
    /// comes from Settings, else OpenAI's API root. A model is always required — there is no
    /// sensible default across compatible providers.
    pub fn from_config(stored: Option<String>, config: &ModelConfig) -> Option<Self> {
        let api_key = stored
            .filter(|k| !k.trim().is_empty())
            .or_else(|| env_value("OPENAI_API_KEY"))
            .map(|k| k.trim().to_owned());
        let base_url = config
            .base_url()
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let model = config.model().map(str::to_owned)?;
        Some(Self {
            api_key,
            base_url,
            model,
            supports_images: config.supports_images,
        })
    }

    pub(crate) fn make_request(&self, request: &AskRequest) -> ApiRequest {
        let mut messages = Vec::with_capacity(request.history.len() * 2 + 2);
        messages.push(json!({
            "role": "system",
            "content": TweakiePrompt::system(false),
        }));
        messages.extend(Self::history_messages(&request.history));

        let text = if self.supports_images {
            TweakiePrompt::user_text(&request.question, &request.context)
        } else {
            TweakiePrompt::user_text_without_images(&request.question, &request.context)
        };
        let images = if self.supports_images {
            image_parts(&request.context)
        } else {
            Vec::new()
        };
        let content = if images.is_empty() {
            json!(text)
        } else {
            let mut parts = images;
            parts.push(json!({ "type": "text", "text": text }));
            Value::Array(parts)
        };
        messages.push(json!({ "role": "user", "content": content }));

        let mut headers = vec![("content-type", "application/json".into())];
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            headers.push(("authorization", format!("Bearer {key}")));
        }

        ApiRequest {
            url: openai_chat_endpoint(&self.base_url),
            headers,
            body: json!({
                "model": self.model,
                "stream": true,
                // The final chunk then carries the run's token usage. Standard in the Chat
                // Completions API; a compatible endpoint that predates it may ignore the field.
                "stream_options": { "include_usage": true },
                "messages": messages,
            }),
        }
    }

    /// Earlier turns as alternating text-only user/assistant messages.
    fn history_messages(history: &[ConversationTurn]) -> Vec<Value> {
        history
            .iter()
            .flat_map(|turn| {
                [
                    json!({
                        "role": "user",
                        "content": TweakiePrompt::user_text_with(
                            &turn.question,
                            &turn.context_description,
                        ),
                    }),
                    json!({ "role": "assistant", "content": turn.answer }),
                ]
            })
            .collect()
    }
}

/// Every image, each after a text part naming it: the previous turn's tail, the earlier screens,
/// the current screen, then this turn's return tail.
fn image_parts(context: &ContextPacket) -> Vec<Value> {
    let image = |jpeg: &[u8]| {
        let data = base64::engine::general_purpose::STANDARD.encode(jpeg);
        json!({
            "type": "image_url",
            "image_url": { "url": format!("data:image/jpeg;base64,{data}") },
        })
    };
    let mut parts = Vec::new();
    for (label, jpeg) in TweakiePrompt::labelled_images(context) {
        parts.push(json!({ "type": "text", "text": label }));
        parts.push(image(jpeg));
    }
    parts
}

impl AgentProvider for OpenAiProvider {
    fn display_name(&self) -> String {
        format!("OpenAI-compatible ({})", self.model)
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
                Some(sse::Event::Usage {
                    input_tokens,
                    output_tokens,
                }) => sink.usage(input_tokens, output_tokens),
                Some(sse::Event::Done) => return Ok(()),
                Some(sse::Event::Error(message)) => return Err(AgentError::Api(message)),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Parses chat-completions events: `choices[0].delta.content` carries the text.
pub(crate) mod sse {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    pub enum Event {
        Text(String),
        /// The run's cost, from the final chunk when `stream_options.include_usage` is set.
        Usage {
            input_tokens: u64,
            output_tokens: u64,
        },
        Done,
        Error(String),
        Other,
    }

    #[derive(Deserialize)]
    struct Payload {
        choices: Option<Vec<Choice>>,
        usage: Option<Usage>,
        error: Option<ApiError>,
    }

    #[derive(Deserialize)]
    struct Usage {
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
    }

    #[derive(Deserialize)]
    struct Choice {
        delta: Option<Delta>,
    }

    #[derive(Deserialize)]
    struct Delta {
        content: Option<String>,
    }

    #[derive(Deserialize)]
    struct ApiError {
        message: Option<String>,
    }

    pub fn parse(line: &str) -> Option<Event> {
        let data = line.strip_prefix("data:")?.trim();
        if data == "[DONE]" {
            return Some(Event::Done);
        }
        let payload: Payload = serde_json::from_str(data).ok()?;
        if let Some(message) = payload.error.and_then(|e| e.message) {
            return Some(Event::Error(message));
        }
        // The usage chunk has no choices, so it is read before them.
        if let Some(Usage {
            prompt_tokens: Some(input_tokens),
            completion_tokens: Some(output_tokens),
        }) = payload.usage
        {
            return Some(Event::Usage {
                input_tokens,
                output_tokens,
            });
        }
        let choice = payload.choices?.into_iter().next()?;
        match choice.delta.and_then(|d| d.content) {
            Some(text) if !text.is_empty() => Some(Event::Text(text)),
            _ => Some(Event::Other),
        }
    }

    /// Extracts `error.message` from a non-streaming JSON error body.
    pub fn error_message(body: &str) -> Option<String> {
        serde_json::from_str::<Payload>(body).ok()?.error?.message
    }
}

#[cfg(test)]
mod tests {
    use super::sse::{Event, parse};
    use super::*;

    fn packet() -> ContextPacket {
        ContextPacket {
            app_name: Some("Preview".into()),
            screenshot_jpeg: Some(vec![0xFF, 0xD8]),
            ..Default::default()
        }
    }

    fn provider() -> OpenAiProvider {
        OpenAiProvider {
            api_key: Some("sk-test".into()),
            base_url: "https://api.example.com/v1".into(),
            model: "deepseek-chat".into(),
            supports_images: true,
        }
    }

    fn request(provider: &OpenAiProvider) -> ApiRequest {
        provider.make_request(&AskRequest {
            question: "Where is this?".into(),
            context: packet(),
            history: vec![],
        })
    }

    #[test]
    fn request_shape_with_image() {
        let request = request(&provider());
        assert_eq!(request.url, "https://api.example.com/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer sk-test"));
        assert_eq!(request.body["model"], "deepseek-chat");
        assert_eq!(request.body["stream"], true);
        assert_eq!(request.body["stream_options"]["include_usage"], true);

        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        let content = messages[1]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "Current screen:");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/jpeg;base64,/9g="
        );
        let text = content[2]["text"].as_str().unwrap();
        assert!(text.ends_with("Where is this?"));
        assert!(text.contains("app: Preview"));
    }

    #[test]
    fn text_only_omits_the_screenshot() {
        let provider = OpenAiProvider {
            supports_images: false,
            ..provider()
        };
        let request = request(&provider);
        let messages = request.body["messages"].as_array().unwrap();
        let content = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(content.contains("Where is this?"));
        assert!(content.contains("app: Preview"));
        assert!(!request.body.to_string().contains("image_url"));
    }

    #[test]
    fn key_is_optional() {
        let provider = OpenAiProvider {
            api_key: None,
            ..provider()
        };
        let request = request(&provider);
        assert_eq!(request.header("authorization"), None);
    }

    #[test]
    fn sends_earlier_turns_in_order() {
        let turn = ConversationTurn::new("What is this?", "A map of Paris.", "app: Preview");
        let request = provider().make_request(&AskRequest {
            question: "And the river?".into(),
            context: packet(),
            history: vec![turn],
        });
        let messages = request.body["messages"].as_array().unwrap();
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str()).collect();
        assert_eq!(
            roles,
            [
                Some("system"),
                Some("user"),
                Some("assistant"),
                Some("user")
            ]
        );
        assert_eq!(messages[2]["content"], "A map of Paris.");
    }

    #[test]
    fn text_delta_and_done() {
        let line = r#"data: {"choices":[{"delta":{"content":"Hello"}}]}"#;
        assert_eq!(parse(line), Some(Event::Text("Hello".into())));
        assert_eq!(parse("data: [DONE]"), Some(Event::Done));
    }

    #[test]
    fn the_usage_chunk_has_no_choices_but_reports_the_cost() {
        let line = r#"data: {"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":34}}"#;
        assert_eq!(
            parse(line),
            Some(Event::Usage {
                input_tokens: 1200,
                output_tokens: 34,
            })
        );
    }

    #[test]
    fn a_usage_without_both_counts_is_ignored() {
        let line = r#"data: {"choices":[],"usage":{"total_tokens":9}}"#;
        assert_eq!(parse(line), None);
    }

    #[test]
    fn empty_and_non_text_deltas_are_ignored() {
        let line = r#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#;
        assert_eq!(parse(line), Some(Event::Other));
        assert_eq!(parse("event: ping"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn error_event_and_body() {
        let line = r#"data: {"error":{"message":"Overloaded"}}"#;
        assert_eq!(parse(line), Some(Event::Error("Overloaded".into())));
        assert_eq!(
            sse::error_message(r#"{"error":{"message":"invalid key"}}"#).as_deref(),
            Some("invalid key")
        );
        assert_eq!(sse::error_message("<html>"), None);
    }
}
