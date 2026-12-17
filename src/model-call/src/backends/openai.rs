//! Any OpenAI-compatible chat-completions endpoint (OpenAI, DeepSeek, a local gateway, ...).
//!
//! The endpoint streams `chat/completions` SSE. The screenshot is sent as a base64 `image_url`
//! part when the configured model accepts images; text-only models get the same context without
//! it, so they still answer from the app, window title, URL, selection and cursor.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use contracts::{ContextBundle, ToolCall, ToolCallId};
use futures_util::StreamExt;
use inference::api::{Backend, DEFAULT_MAX_TOKENS, Inference, InferenceConfig, StructuredAgent};
use media_manager::api::ConversationTurn;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{
    AgentError, AgentMessage, AgentProvider, AgentRound, AgentToolSpec, AskRequest, ToolSupport,
};
use crate::http::{ApiRequest, LineBuffer};
use crate::model::{ModelConfig, env_value, openai_chat_endpoint};
use crate::prompt::TweakiePrompt;
use crate::stream::{AnswerStream, Sink};
use crate::tools::{function_name, parse_function, tool_input};

use super::anthropic::action_text;
use super::tool_text::{Ready, TOOL_MARKUP_MESSAGE, TextGuard, next_id};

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
        let messages = self.messages(&request.history, &request.question, &request.bundle);
        self.api_request(messages)
    }

    /// One round of the tool loop (#573). Every round re-sends the question and bundle because
    /// the endpoint is stateless; later rounds add the assistant `tool_calls` and their `tool`
    /// results after that first user turn. Tools are declared only when the run offers them.
    pub(crate) fn make_round_request(&self, round: &AgentRound) -> ApiRequest {
        let bundle = round.bundle.as_deref().cloned().unwrap_or_default();
        let history = round.history.as_deref().map(Vec::as_slice).unwrap_or(&[]);
        let mut messages = self.messages(history, &round.question, &bundle);
        self.tool_turns(&mut messages, &round.messages);
        // Runtime notices (remaining tool calls, or why no tools are declared) follow the tool
        // turns so they reach the model before it answers or calls again (#579).
        for notice in round.runtime_notices() {
            messages.push(json!({
                "role": "user",
                "content": format!("Runtime notice: {notice}"),
            }));
        }
        // Tool guidance rides the system message without changing the single-turn prompt.
        if let Some(guidance) = round
            .guidance
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            && let Some(system) = messages.first_mut().filter(|m| m["role"] == "system")
        {
            let base = system["content"].as_str().unwrap_or_default();
            system["content"] = json!(format!("{base}\n\n{guidance}"));
        }
        let mut request = self.api_request(messages);
        if !round.tools.is_empty() {
            request.body["tools"] = tools(&round.tools);
        }
        request
    }

    fn messages(
        &self,
        history: &[ConversationTurn],
        question: &str,
        bundle: &ContextBundle,
    ) -> Vec<Value> {
        let mut messages = Vec::with_capacity(history.len() * 2 + 2);
        messages.push(json!({
            "role": "system",
            "content": TweakiePrompt::system(false),
        }));
        messages.extend(Self::history_messages(history));

        let rendered = crate::render::render(bundle, self.supports_images);
        let text = TweakiePrompt::user_text(question, &rendered.text);
        let images = image_parts(&rendered.images);
        let content = if images.is_empty() {
            json!(text)
        } else {
            let mut parts = images;
            parts.push(json!({ "type": "text", "text": text }));
            Value::Array(parts)
        };
        messages.push(json!({ "role": "user", "content": content }));
        messages
    }

    fn api_request(&self, messages: Vec<Value>) -> ApiRequest {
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

    /// The tool conversation so far in Chat Completions shape: one assistant message carrying
    /// every `tool_calls` entry of a turn, then one `tool` message per result. A turn's result
    /// images follow as one user message once the turn ends, because a `tool` message is text-only
    /// and all results of a turn must stay contiguous (#573).
    fn tool_turns(&self, messages: &mut Vec<Value>, turns: &[AgentMessage]) {
        fn flush_images(messages: &mut Vec<Value>, images: &mut Vec<Value>) {
            if !images.is_empty() {
                messages.push(json!({
                    "role": "user",
                    "content": Value::Array(std::mem::take(images)),
                }));
            }
        }

        let mut images: Vec<Value> = Vec::new();
        for turn in turns {
            match turn {
                AgentMessage::AssistantText(text) => {
                    let merge = messages.last().is_some_and(|last| {
                        last["role"] == "assistant" && last.get("tool_calls").is_none()
                    });
                    if merge {
                        if let Some(last) = messages.last_mut() {
                            let current = last["content"].as_str().unwrap_or_default();
                            last["content"] = json!(format!("{current}{text}"));
                        }
                    } else {
                        flush_images(messages, &mut images);
                        messages.push(json!({ "role": "assistant", "content": text }));
                    }
                }
                AgentMessage::AssistantToolCall(call) => {
                    let call = json!({
                        "id": call.id.0,
                        "type": "function",
                        "function": {
                            "name": function_name(call.tool.name()),
                            "arguments": tool_input(&call.tool).to_string(),
                        },
                    });
                    let attach = messages
                        .last()
                        .is_some_and(|last| last["role"] == "assistant");
                    if attach {
                        if let Some(last) = messages.last_mut() {
                            match last.get_mut("tool_calls").and_then(Value::as_array_mut) {
                                Some(calls) => calls.push(call),
                                None => last["tool_calls"] = json!([call]),
                            }
                        }
                    } else {
                        flush_images(messages, &mut images);
                        messages.push(json!({
                            "role": "assistant",
                            "content": Value::Null,
                            "tool_calls": [call],
                        }));
                    }
                }
                AgentMessage::ToolResult(result) => {
                    let rendered = crate::render::render(&result.bundle, self.supports_images);
                    let mut text = rendered.text;
                    if !result.issues.is_empty() {
                        let notes: Vec<String> = result
                            .issues
                            .iter()
                            .map(|issue| format!("- {}", crate::render::fence_safe(&issue.message)))
                            .collect();
                        text.push_str(&format!(
                            "\n\n<tool_notes>\n{}\n</tool_notes>",
                            notes.join("\n")
                        ));
                    }
                    if let Some(action) = &result.action {
                        text.push_str(&format!(
                            "\n\n<action>\n{}\n</action>",
                            crate::render::fence_safe(&action_text(action))
                        ));
                    }
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": result.id.0,
                        "content": text,
                    }));
                    if !rendered.images.is_empty() {
                        images.push(
                            json!({ "type": "text", "text": "Images from the tool result:" }),
                        );
                        images.extend(image_parts(&rendered.images));
                    }
                }
            }
        }
        flush_images(messages, &mut images);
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

/// Tweakie's tool manifests as Chat Completions function declarations.
fn tools(specs: &[AgentToolSpec]) -> Value {
    Value::Array(
        specs
            .iter()
            .map(|spec| {
                json!({
                    "type": "function",
                    "function": {
                        "name": function_name(&spec.name),
                        "description": spec.description,
                        "parameters": spec.input_schema,
                    },
                })
            })
            .collect(),
    )
}

/// Every image, each after a text part naming it, in the bundle's order.
fn image_parts(images: &[(String, &[u8])]) -> Vec<Value> {
    let image = |jpeg: &[u8]| {
        let data = base64::engine::general_purpose::STANDARD.encode(jpeg);
        json!({
            "type": "image_url",
            "image_url": { "url": format!("data:image/jpeg;base64,{data}") },
        })
    };
    let mut parts = Vec::new();
    for (label, jpeg) in images {
        parts.push(json!({ "type": "text", "text": label }));
        parts.push(image(jpeg));
    }
    parts
}

impl AgentProvider for OpenAiProvider {
    fn display_name(&self) -> String {
        format!("OpenAI-compatible ({})", self.model)
    }

    fn supports_images(&self) -> bool {
        self.supports_images
    }

    /// The adapter declares tools, replays `tool_calls` and parses streamed deltas, so this
    /// endpoint takes the loop whenever the run offers it (#573).
    fn tool_support(&self) -> ToolSupport {
        ToolSupport::TweakieTools
    }

    fn ask(&self, request: AskRequest) -> AnswerStream {
        let api = self.make_request(&request);
        // A single-turn answer may legitimately quote tool markup as prose.
        AnswerStream::spawn(|sink| stream(api, sink, false))
    }

    fn ask_round(&self, round: AgentRound) -> AnswerStream {
        let guard_text = round.guards_tool_markup();
        let api = self.make_round_request(&round);
        AnswerStream::spawn(|sink| stream(api, sink, guard_text))
    }

    fn structured(&self) -> Result<Arc<dyn StructuredAgent>, contracts::Issue> {
        let inference = Inference::new(InferenceConfig {
            backend: Backend::OpenAiCompatible,
            base_url: Some(self.base_url.clone()),
            model: Some(self.model.clone()),
            api_key: self.api_key.clone(),
            max_tokens: DEFAULT_MAX_TOKENS,
            ..InferenceConfig::default()
        })?;
        Ok(Arc::new(inference))
    }
}

async fn send(client: &reqwest::Client, api: &ApiRequest) -> Result<reqwest::Response, AgentError> {
    let mut builder = client.post(api.url.as_str()).body(api.body.to_string());
    for (name, value) in &api.headers {
        builder = builder.header(*name, value);
    }
    builder
        .send()
        .await
        .map_err(|e| AgentError::Api(e.to_string()))
}

/// Whether a failed response is the endpoint rejecting the usage request field. Any other 400
/// is the request itself and must not be retried.
fn rejects_stream_options(status: u16, body: &str) -> bool {
    status == 400 && body.contains("stream_options")
}

async fn stream(mut api: ApiRequest, sink: Sink, guard_text: bool) -> Result<(), AgentError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| AgentError::Api(e.to_string()))?;
    let mut response = send(&client, &api).await?;
    if response.status().as_u16() == 400 {
        let raw = response.text().await.unwrap_or_default();
        if !rejects_stream_options(400, &raw) {
            let message = sse::error_message(&raw).unwrap_or(raw);
            return Err(AgentError::Http {
                status: 400,
                message,
            });
        }
        // A strict endpoint rejects the usage request field. Ask again without it: only the
        // token metric is lost, never the answer.
        if let Some(fields) = api.body.as_object_mut() {
            fields.remove("stream_options");
        }
        response = send(&client, &api).await?;
    }
    let status = response.status().as_u16();
    if status != 200 {
        let raw = response.text().await.unwrap_or_default();
        let message = sse::error_message(&raw).unwrap_or(raw);
        return Err(AgentError::Http { status, message });
    }

    let mut bytes = response.bytes_stream();
    let mut lines = LineBuffer::default();
    // The usage is held until the stream ends: a chunk can carry it together with the answer's
    // last text, and a consumer reads it as "the answer is complete".
    let mut usage = None;
    let mut guard = TextGuard::default();
    let mut calls = ToolCalls::default();
    let mut native = false;
    'stream: while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|e| AgentError::Api(e.to_string()))?;
        for line in lines.push(&chunk) {
            let Some(event) = sse::parse(&line) else {
                continue;
            };
            if let Some(message) = event.error {
                return Err(AgentError::Api(message));
            }
            if let Some(text) = event.text {
                if !guard_text {
                    sink.text(text);
                } else if let Ready::Text(ready) = guard.push(&text)
                    && !ready.is_empty()
                {
                    sink.text(ready);
                }
            }
            // A closing round declares no tools, but an endpoint may still emit a native call.
            // Assembling it lets the closed run refuse it, instead of dropping the request and
            // ending with an empty answer (#579 review F1).
            if guard_text {
                for delta in &event.tool_calls {
                    calls.on_delta(delta);
                }
            }
            if let Some(cost) = event.usage {
                usage = Some(cost);
            }
            if event.done {
                break 'stream;
            }
        }
    }
    if guard_text && !guard.is_markup() {
        let tail = guard.finish();
        if !tail.is_empty() {
            sink.text(tail);
        }
    }
    if guard_text {
        for call in calls.finish() {
            native = true;
            sink.tool_call(call);
        }
    }
    // Even the closing round can answer with the markup it used when tools were open. It is
    // still a call, never answer text: the run refuses it because the tools are closed (#579).
    if guard_text && guard.is_markup() && !native {
        let Some(parsed) = guard.calls() else {
            return Err(AgentError::Protocol(TOOL_MARKUP_MESSAGE.into()));
        };
        if parsed.is_empty() {
            return Err(AgentError::Protocol(TOOL_MARKUP_MESSAGE.into()));
        }
        for call in parsed {
            sink.tool_call(call);
        }
    }
    if let Some((input_tokens, output_tokens)) = usage {
        sink.usage(input_tokens, output_tokens);
    }
    Ok(())
}

/// Streamed `tool_calls` deltas, assembled per call: the first chunk carries the index, id and
/// name, and arguments arrive as fragments across later chunks (#573). An endpoint that omits
/// the index is keyed by id instead, so parallel calls still stay apart.
#[derive(Default)]
struct ToolCalls {
    parts: Vec<PartialCall>,
}

#[derive(Default)]
struct PartialCall {
    index: Option<u64>,
    /// The call started without an index, so its creation order is its ordinal position.
    started_unindexed: bool,
    id: String,
    name: String,
    arguments: String,
}

impl ToolCalls {
    fn on_delta(&mut self, delta: &sse::ToolCallDelta) {
        let id = delta.id.as_deref().filter(|id| !id.is_empty());
        // Prefer the id: it stays the same when an endpoint sends the index only on a later
        // fragment, so one call is never split in two.
        let slot = if let Some(id) = id {
            self.parts
                .iter()
                .position(|part| part.id == id)
                .or_else(|| {
                    delta
                        .index
                        .and_then(|index| self.parts.iter().position(|p| p.index == Some(index)))
                })
        } else {
            match delta.index {
                Some(index) => self.parts.iter().position(|p| p.index == Some(index)),
                // A fragment with no index and no id continues the call most recently started.
                None => self.parts.len().checked_sub(1),
            }
        };
        // A call whose first fragment had no index is adopted by the index-bearing fragment at
        // its creation ordinal. The ordinal counts every call that started without an index,
        // including ones already adopted, so later orphans stay aligned.
        let adopt = if slot.is_none() && delta.index.is_some() && id.is_none() {
            self.parts
                .iter()
                .enumerate()
                .filter(|(_, part)| part.started_unindexed)
                .nth(delta.index.unwrap_or_default() as usize)
                .map(|(at, _)| at)
                .filter(|&at| self.parts[at].index.is_none())
        } else {
            None
        };
        let slot = slot.or(adopt).unwrap_or_else(|| {
            self.parts.push(PartialCall {
                index: delta.index,
                started_unindexed: delta.index.is_none(),
                ..PartialCall::default()
            });
            self.parts.len() - 1
        });
        let call = &mut self.parts[slot];
        if let Some(index) = delta.index {
            call.index = Some(index);
        }
        if let Some(id) = id {
            call.id = id.to_owned();
        }
        if let Some(name) = delta.name.as_deref().filter(|name| !name.is_empty()) {
            call.name = name.to_owned();
        }
        if let Some(arguments) = &delta.arguments {
            call.arguments.push_str(arguments);
        }
    }

    /// Complete calls in the order the endpoint started them. An endpoint that omits the id
    /// gets a generated one.
    fn finish(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.parts)
            .into_iter()
            .map(|part| {
                let input = serde_json::from_str(&part.arguments).unwrap_or(Value::Null);
                let id = if part.id.is_empty() {
                    next_id("toolu_openai")
                } else {
                    ToolCallId(part.id)
                };
                ToolCall {
                    id,
                    tool: parse_function(&part.name, &input),
                }
            })
            .collect()
    }
}

/// One parsed chat-completions line: the text of `choices[0].delta.content`, a `tool_calls`
/// delta, and/or the run's usage, or the stream's end.
pub(crate) mod sse {
    use super::*;

    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct Event {
        pub text: Option<String>,
        pub tool_calls: Vec<ToolCallDelta>,
        pub usage: Option<(u64, u64)>,
        pub done: bool,
        pub error: Option<String>,
    }

    /// One entry of `delta.tool_calls`: `index` groups fragments of the same call.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct ToolCallDelta {
        pub index: Option<u64>,
        pub id: Option<String>,
        pub name: Option<String>,
        pub arguments: Option<String>,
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
        tool_calls: Option<Vec<RawToolCall>>,
    }

    #[derive(Deserialize)]
    struct RawToolCall {
        index: Option<u64>,
        id: Option<String>,
        function: Option<RawFunction>,
    }

    #[derive(Deserialize)]
    struct RawFunction {
        name: Option<String>,
        arguments: Option<String>,
    }

    #[derive(Deserialize)]
    struct ApiError {
        message: Option<String>,
    }

    pub fn parse(line: &str) -> Option<Event> {
        let data = line.strip_prefix("data:")?.trim();
        if data == "[DONE]" {
            return Some(Event {
                done: true,
                ..Event::default()
            });
        }
        let payload: Payload = serde_json::from_str(data).ok()?;
        if let Some(message) = payload.error.and_then(|e| e.message) {
            return Some(Event {
                error: Some(message),
                ..Event::default()
            });
        }
        // Text, calls and usage are read from the same line: some servers attach the usage to
        // the chunk that carries the last text instead of sending a choices-less chunk after it.
        let delta = payload
            .choices
            .and_then(|choices| choices.into_iter().next())
            .and_then(|choice| choice.delta);
        let text = delta
            .as_ref()
            .and_then(|delta| delta.content.clone())
            .filter(|text| !text.is_empty());
        let tool_calls: Vec<ToolCallDelta> = delta
            .and_then(|delta| delta.tool_calls)
            .unwrap_or_default()
            .into_iter()
            .map(|call| ToolCallDelta {
                index: call.index,
                id: call.id,
                name: call.function.as_ref().and_then(|f| f.name.clone()),
                arguments: call.function.and_then(|f| f.arguments),
            })
            .collect();
        let usage = match payload.usage {
            Some(Usage {
                prompt_tokens: Some(input_tokens),
                completion_tokens: Some(output_tokens),
            }) => Some((input_tokens, output_tokens)),
            _ => None,
        };
        if text.is_none() && usage.is_none() && tool_calls.is_empty() {
            return None;
        }
        Some(Event {
            text,
            tool_calls,
            usage,
            ..Event::default()
        })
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
    use crate::tools::parse_tool;
    use contracts::ContextBundle;

    fn packet() -> ContextBundle {
        use crate::render::fixtures;
        fixtures::bundle(vec![
            fixtures::window("Preview"),
            fixtures::image("Current screen", &[0xFF, 0xD8]),
        ])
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
            bundle: packet(),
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
        assert_eq!(content[0]["text"], "Image 1 (screenshot):");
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
    fn a_bubble_turn_sends_its_observation_without_a_user_question() {
        let turn = ConversationTurn::new("", "This test looks flaky.", "app: Preview");
        let request = provider().make_request(&AskRequest {
            question: "Why?".into(),
            bundle: packet(),
            history: vec![turn],
        });
        let messages = request.body["messages"].as_array().unwrap();
        let history: Vec<_> = messages.iter().skip(1).collect();
        assert_eq!(history[0]["role"], "user");
        assert_eq!(history[0]["content"], "<context>\napp: Preview\n</context>");
        assert_eq!(history[1]["role"], "assistant");
        assert_eq!(history[1]["content"], "This test looks flaky.");
    }

    #[test]
    fn sends_earlier_turns_in_order() {
        let turn = ConversationTurn::new("What is this?", "A map of Paris.", "app: Preview");
        let request = provider().make_request(&AskRequest {
            question: "And the river?".into(),
            bundle: packet(),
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
        assert_eq!(
            parse(line),
            Some(Event {
                text: Some("Hello".into()),
                ..Event::default()
            })
        );
        assert_eq!(
            parse("data: [DONE]"),
            Some(Event {
                done: true,
                ..Event::default()
            })
        );
    }

    #[test]
    fn the_usage_chunk_has_no_choices_but_reports_the_cost() {
        let line = r#"data: {"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":34}}"#;
        assert_eq!(
            parse(line),
            Some(Event {
                usage: Some((1200, 34)),
                ..Event::default()
            })
        );
    }

    #[test]
    fn one_chunk_can_carry_the_last_text_and_the_usage() {
        let line = r#"data: {"choices":[{"delta":{"content":"Bye"}}],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#;
        assert_eq!(
            parse(line),
            Some(Event {
                text: Some("Bye".into()),
                usage: Some((12, 3)),
                ..Event::default()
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
        assert_eq!(parse(line), None);
        assert_eq!(parse("event: ping"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn only_a_400_naming_the_usage_field_is_retried_without_it() {
        assert!(rejects_stream_options(
            400,
            r#"{"error":{"message":"Unknown parameter: stream_options"}}"#
        ));
        assert!(!rejects_stream_options(400, "invalid image"));
        assert!(!rejects_stream_options(422, "stream_options"));
    }

    #[test]
    fn structured_uses_the_asks_connection() {
        let agent = provider().structured().expect("a one-shot endpoint");
        assert_eq!(agent.model().as_deref(), Some("deepseek-chat"));

        let keyless = OpenAiProvider {
            api_key: None,
            ..provider()
        };
        assert!(keyless.structured().is_ok(), "a local gateway needs no key");
    }

    #[test]
    fn error_event_and_body() {
        let line = r#"data: {"error":{"message":"Overloaded"}}"#;
        assert_eq!(
            parse(line),
            Some(Event {
                error: Some("Overloaded".into()),
                ..Event::default()
            })
        );
        assert_eq!(
            sse::error_message(r#"{"error":{"message":"invalid key"}}"#).as_deref(),
            Some("invalid key")
        );
        assert_eq!(sse::error_message("<html>"), None);
    }

    fn read_spec() -> AgentToolSpec {
        AgentToolSpec {
            name: "content.read".into(),
            description: "Return the full cached item behind a handle.".into(),
            input_schema: json!({
                "type": "object",
                "properties": { "ref": { "type": "string" } },
                "required": ["ref"],
            }),
            side_effect: contracts::SideEffect::ReadsUserState,
        }
    }

    #[test]
    fn the_openai_backend_offers_tweakie_tools() {
        assert_eq!(provider().tool_support(), ToolSupport::TweakieTools);
    }

    #[test]
    fn a_round_declares_tools_and_replays_tool_calls_and_results() {
        let call = ToolCall {
            id: ToolCallId("call_1".into()),
            tool: parse_tool("content.read", &json!({ "ref": "r-1" })),
        };
        let round = AgentRound {
            round: 1,
            question: "Where is this?".into(),
            bundle: Some(Arc::new(packet())),
            history: Some(Arc::new(Vec::new())),
            messages: Arc::new(vec![
                AgentMessage::AssistantToolCall(call.clone()),
                AgentMessage::ToolResult(contracts::ToolResult {
                    id: call.id.clone(),
                    bundle: packet(),
                    issues: vec![],
                    cached: false,
                    action: None,
                }),
            ]),
            tools: Arc::new(vec![read_spec()]),
            guidance: None,
            notice: None,
            tool_calls_remaining: None,
            target: contracts::TargetModel::default(),
        };
        let request = provider().make_round_request(&round);

        assert_eq!(request.body["tools"][0]["type"], "function");
        // Chat Completions names may not contain a dot.
        assert_eq!(request.body["tools"][0]["function"]["name"], "content_read");
        assert_eq!(
            request.body["tools"][0]["function"]["parameters"]["required"][0],
            "ref"
        );

        let messages = request.body["messages"].as_array().unwrap();
        let assistant = messages
            .iter()
            .find(|message| message["role"] == "assistant")
            .expect("the assistant call");
        assert_eq!(assistant["content"], Value::Null);
        assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["name"],
            "content_read"
        );
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            r#"{"ref":"r-1"}"#
        );

        let tool = messages
            .iter()
            .find(|message| message["role"] == "tool")
            .expect("the result");
        assert_eq!(tool["tool_call_id"], "call_1");
        assert!(tool["content"].as_str().unwrap().contains("app: Preview"));

        // A result's image follows as a user message, after the text-only tool message.
        let tail = messages
            .iter()
            .skip_while(|message| message["role"] != "tool")
            .nth(1)
            .expect("the image message");
        assert_eq!(tail["role"], "user");
        assert_eq!(tail["content"][2]["type"], "image_url");
    }

    #[test]
    fn a_closing_round_carries_the_notice_and_declares_no_tools() {
        let mut round = round_with(vec![]);
        round.tools = Arc::new(Vec::new());
        round.notice = Some("The tool budget is spent. Answer with what you have.".into());
        let request = provider().make_round_request(&round);

        assert!(request.body.get("tools").is_none(), "no tools are declared");
        assert!(
            round.guards_tool_markup(),
            "the closing round still guards markup"
        );
        let messages = request.body["messages"].as_array().unwrap();
        let last = messages.last().expect("the notice message");
        assert_eq!(last["role"], "user");
        assert!(
            last["content"]
                .as_str()
                .unwrap()
                .contains("The tool budget is spent."),
            "{}",
            last["content"]
        );
    }

    #[test]
    fn a_tool_round_appends_guidance_to_the_system_message_and_the_remaining_count_to_the_turn() {
        let call = ToolCall {
            id: ToolCallId("call_1".into()),
            tool: parse_tool("content.read", &json!({ "ref": "r-1" })),
        };
        let mut round = round_with(vec![
            AgentMessage::AssistantToolCall(call.clone()),
            AgentMessage::ToolResult(contracts::ToolResult {
                id: call.id.clone(),
                bundle: packet(),
                issues: vec![],
                cached: false,
                action: None,
            }),
        ]);
        round.guidance = Some("GUIDANCE-TEXT".into());
        round.tool_calls_remaining = Some(4);
        let request = provider().make_round_request(&round);

        let messages = request.body["messages"].as_array().unwrap();
        let system = messages[0]["content"].as_str().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert!(
            system.ends_with("\n\nGUIDANCE-TEXT"),
            "the guidance follows the base prompt: {system}"
        );
        let notice = messages.last().expect("the remaining-call notice");
        assert_eq!(notice["role"], "user");
        assert_eq!(
            notice["content"],
            "Runtime notice: Tool calls remaining in this run: 4."
        );
    }

    #[test]
    fn the_first_round_gets_guidance_without_a_remaining_count_notice() {
        let mut round = round_with(vec![]);
        round.guidance = Some("GUIDANCE-TEXT".into());
        round.tool_calls_remaining = None;
        let request = provider().make_round_request(&round);
        let messages = request.body["messages"].as_array().unwrap();
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.ends_with("\n\nGUIDANCE-TEXT"), "{system}");
        assert_eq!(messages.len(), 2, "the system message and the question");
        assert_eq!(messages[1]["role"], "user");
        let question = messages[1]["content"].to_string();
        assert!(
            !question.contains("Runtime notice"),
            "no notice without a tool result: {question}"
        );
    }

    fn round_with(messages: Vec<AgentMessage>) -> AgentRound {
        AgentRound {
            round: 1,
            question: "Where is this?".into(),
            bundle: Some(Arc::new(packet())),
            history: Some(Arc::new(Vec::new())),
            messages: Arc::new(messages),
            tools: Arc::new(vec![read_spec()]),
            guidance: None,
            notice: None,
            tool_calls_remaining: None,
            target: contracts::TargetModel::default(),
        }
    }

    #[test]
    fn parallel_calls_share_one_assistant_message_and_images_follow_every_tool_message() {
        let call = |id: &str, reference: &str| ToolCall {
            id: ToolCallId(id.into()),
            tool: parse_tool("content.read", &json!({ "ref": reference })),
        };
        let result = |call: &ToolCall| contracts::ToolResult {
            id: call.id.clone(),
            bundle: packet(),
            issues: vec![],
            cached: false,
            action: None,
        };
        let first = call("call_1", "r-1");
        let second = call("call_2", "r-2");
        let request = provider().make_round_request(&round_with(vec![
            AgentMessage::AssistantToolCall(first.clone()),
            AgentMessage::AssistantToolCall(second.clone()),
            AgentMessage::ToolResult(result(&first)),
            AgentMessage::ToolResult(result(&second)),
        ]));

        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages[2]["role"], "assistant");
        let calls = messages[2]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["id"], "call_2");
        // Both results stay contiguous; the image message follows the last one.
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[4]["role"], "tool");
        assert_eq!(messages[5]["role"], "user");
        assert_eq!(messages[5]["content"][2]["type"], "image_url");
    }

    #[test]
    fn images_follow_the_turn_they_belong_to() {
        let call = |id: &str, reference: &str| ToolCall {
            id: ToolCallId(id.into()),
            tool: parse_tool("content.read", &json!({ "ref": reference })),
        };
        let result = |call: &ToolCall| contracts::ToolResult {
            id: call.id.clone(),
            bundle: packet(),
            issues: vec![],
            cached: false,
            action: None,
        };
        let first = call("call_1", "r-1");
        let second = call("call_2", "r-2");
        let request = provider().make_round_request(&round_with(vec![
            AgentMessage::AssistantToolCall(first.clone()),
            AgentMessage::ToolResult(result(&first)),
            AgentMessage::AssistantToolCall(second.clone()),
            AgentMessage::ToolResult(result(&second)),
        ]));

        let messages = request.body["messages"].as_array().unwrap();
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str()).collect();
        assert_eq!(
            roles,
            [
                Some("system"),
                Some("user"),
                Some("assistant"),
                Some("tool"),
                Some("user"),
                Some("assistant"),
                Some("tool"),
                Some("user"),
            ]
        );
    }

    #[test]
    fn streamed_tool_call_deltas_are_assembled() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"r-1\"}"}}]}}]}"#,
        ];
        let mut calls = ToolCalls::default();
        for line in lines {
            let event = parse(line).expect("a tool delta");
            assert_eq!(event.tool_calls.len(), 1);
            for delta in &event.tool_calls {
                calls.on_delta(delta);
            }
        }
        let calls = calls.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, ToolCallId("call_9".into()));
        assert!(matches!(
            calls[0].tool,
            contracts::TweakieTool::ContentRead { .. }
        ));
    }

    #[test]
    fn deltas_without_an_index_are_keyed_by_id() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"content.read","arguments":"{\"ref\":\"r-1\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_b","function":{"name":"content.read","arguments":"{\"ref\":\"r-2\"}"}}]}}]}"#,
        ];
        let mut calls = ToolCalls::default();
        for line in lines {
            let event = parse(line).expect("a tool delta");
            for delta in &event.tool_calls {
                calls.on_delta(delta);
            }
        }
        let calls = calls.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id.0, "call_a");
        assert_eq!(calls[1].id.0, "call_b");
    }

    #[test]
    fn an_index_arriving_later_joins_the_call_started_without_one() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"r-1\"}"}}]}}]}"#,
        ];
        let mut calls = ToolCalls::default();
        for line in lines {
            let event = parse(line).expect("a tool delta");
            for delta in &event.tool_calls {
                calls.on_delta(delta);
            }
        }
        let calls = calls.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id.0, "call_a");
        assert!(matches!(
            calls[0].tool,
            contracts::TweakieTool::ContentRead { .. }
        ));
    }

    #[test]
    fn a_function_name_spelling_is_parsed_back_to_the_catalog_tool() {
        let line = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"content_read","arguments":"{\"ref\":\"r-1\"}"}}]}}]}"#;
        let mut calls = ToolCalls::default();
        let event = parse(line).expect("a tool delta");
        for delta in &event.tool_calls {
            calls.on_delta(delta);
        }
        assert!(matches!(
            calls.finish()[0].tool,
            contracts::TweakieTool::ContentRead { .. }
        ));
    }

    #[test]
    fn an_index_arriving_later_joins_a_call_with_neither_index_nor_id() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"r-1\"}"}}]}}]}"#,
        ];
        let mut calls = ToolCalls::default();
        for line in lines {
            let event = parse(line).expect("a tool delta");
            for delta in &event.tool_calls {
                calls.on_delta(delta);
            }
        }
        let calls = calls.finish();
        assert_eq!(calls.len(), 1);
        assert!(matches!(
            calls[0].tool,
            contracts::TweakieTool::ContentRead { .. }
        ));
    }

    #[test]
    fn two_parallel_calls_started_without_an_index_are_joined_by_their_late_indexes() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_b","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"\"r-2\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"r-1\"}"}}]}}]}"#,
        ];
        let mut calls = ToolCalls::default();
        for line in lines {
            let event = parse(line).expect("a tool delta");
            for delta in &event.tool_calls {
                calls.on_delta(delta);
            }
        }
        let calls = calls.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id.0, "call_a");
        assert_eq!(calls[1].id.0, "call_b");
        assert!(matches!(
            &calls[0].tool,
            contracts::TweakieTool::ContentRead {
                reference: Some(reference),
                ..
            } if reference.0 == "r-1"
        ));
        assert!(matches!(
            &calls[1].tool,
            contracts::TweakieTool::ContentRead {
                reference: Some(reference),
                ..
            } if reference.0 == "r-2"
        ));
    }

    #[test]
    fn three_parallel_calls_started_without_an_index_keep_their_arguments() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_b","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_c","function":{"name":"content.read","arguments":"{\"ref\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":2,"function":{"arguments":"\"r-3\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"r-1\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"\"r-2\"}"}}]}}]}"#,
        ];
        let mut calls = ToolCalls::default();
        for line in lines {
            let event = parse(line).expect("a tool delta");
            for delta in &event.tool_calls {
                calls.on_delta(delta);
            }
        }
        let calls = calls.finish();
        assert_eq!(calls.len(), 3);
        for (call, (id, reference)) in
            calls
                .iter()
                .zip([("call_a", "r-1"), ("call_b", "r-2"), ("call_c", "r-3")])
        {
            assert_eq!(call.id.0, id);
            assert!(matches!(
                &call.tool,
                contracts::TweakieTool::ContentRead {
                    reference: Some(found),
                    ..
                } if found.0 == reference
            ));
        }
    }

    #[test]
    fn a_call_without_an_id_gets_one() {
        let line = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"desktop.windows","arguments":"{}"}}]}}]}"#;
        let mut calls = ToolCalls::default();
        let event = parse(line).expect("a tool delta");
        for delta in &event.tool_calls {
            calls.on_delta(delta);
        }
        let calls = calls.finish();
        assert!(calls[0].id.0.starts_with("toolu_openai_"));
        assert!(matches!(
            calls[0].tool,
            contracts::TweakieTool::DesktopWindows
        ));
    }

    /// Manual evidence for #573: a real two-round tool loop over Chat Completions. Ignored by
    /// default so CI never makes a network call; run it by hand with
    /// `cargo test -p model-call live_openai_two_round_tool_use -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "live network round-trip; manual evidence for #573, never run in CI"]
    async fn live_openai_two_round_tool_use() {
        let base_url = env_value("OPENAI_BASE_URL").expect("OPENAI_BASE_URL");
        let api_key = env_value("OPENAI_API_KEY").expect("OPENAI_API_KEY");
        let provider = OpenAiProvider {
            api_key: Some(api_key),
            base_url,
            model: env_value("OPENAI_MODEL").expect("OPENAI_MODEL"),
            supports_images: false,
        };

        let ask = AgentRound {
            round: 0,
            question: "Call content.read once with ref \"r-live\" and then, in one short \
                       sentence, say what the tool returned."
                .into(),
            bundle: Some(Arc::new(packet())),
            history: Some(Arc::new(vec![])),
            messages: Arc::new(vec![]),
            tools: Arc::new(vec![read_spec()]),
            guidance: None,
            notice: None,
            tool_calls_remaining: None,
            target: contracts::TargetModel::default(),
        };
        let mut stream = provider.ask_round(ask.clone());
        let mut text = String::new();
        let mut call = None;
        while let Some(item) = stream.next().await {
            match item.expect("round 0 item") {
                crate::stream::AgentOutput::Text(chunk) => text += &chunk,
                crate::stream::AgentOutput::ToolCall(found) => call = Some(found),
                _ => {}
            }
        }
        let call = call.expect("round 0 asks for content.read");
        println!("round 0 text: {text:?}\nround 0 call: {call:?}");

        let result = contracts::ToolResult::failed(
            call.id.clone(),
            contracts::Issue::new(
                contracts::IssueKind::Expired,
                "r-live is not in this workspace",
            ),
        );
        let ask = AgentRound {
            round: 1,
            messages: Arc::new(vec![
                AgentMessage::AssistantToolCall(call),
                AgentMessage::ToolResult(result),
            ]),
            ..ask
        };
        let mut stream = provider.ask_round(ask);
        let mut answer = String::new();
        while let Some(item) = stream.next().await {
            if let crate::stream::AgentOutput::Text(chunk) = item.expect("round 1 item") {
                answer += &chunk;
            }
        }
        println!("round 1 answer: {answer:?}");
        assert!(
            !answer.trim().is_empty(),
            "round 1 answers after the result"
        );
    }
}
