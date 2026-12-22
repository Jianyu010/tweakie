//! Claude via the Messages API over raw HTTP + SSE. Port of `AnthropicProvider.swift`.
//!
//! The base URL and model are configurable so the same provider can talk to a relay that speaks
//! the Anthropic protocol. Non-official endpoints only get the standard Messages API fields:
//! Tweakie's `output_config`/`fallbacks` extensions and their beta header are sent to Anthropic
//! itself, where they are supported.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use contracts::{ActionSummary, ContextBundle, IssueKind, ToolCall, ToolCallId, ToolResult};
use futures_util::StreamExt;
use inference::api::{Backend, DEFAULT_MAX_TOKENS, Inference, InferenceConfig, StructuredAgent};
use media_manager::api::ConversationTurn;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{
    AgentError, AgentMessage, AgentProvider, AgentRound, AgentToolSpec, AskRequest, ToolSupport,
};
use crate::http::{ApiRequest, LineBuffer};
use crate::model::{ModelConfig, anthropic_endpoint, env_value};
use crate::prompt::TweakiePrompt;
use crate::stream::{AnswerStream, Sink};
use crate::tools::{parse_tool, tool_input};

use super::tool_text::{Ready, TOOL_MARKUP_MESSAGE, TextGuard};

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
        let mut messages = Self::messages(&request.history);
        messages.push(Self::user_turn(
            &request.question,
            &request.bundle,
            self.supports_images,
        ));
        self.api_request(messages, TweakiePrompt::system(false))
    }

    /// One round of the tool loop (#431). Every round re-sends the question and bundle because
    /// the Messages API is stateless; later rounds add the assistant tool calls and their
    /// results after that first user turn. Tools are declared only when the run offers them.
    pub(crate) fn make_round_request(&self, round: &AgentRound) -> ApiRequest {
        let bundle = round.bundle.as_deref().cloned().unwrap_or_default();
        let history = round.history.as_deref().map(Vec::as_slice).unwrap_or(&[]);
        let mut messages = Self::messages(history);
        messages.push(Self::user_turn(
            &round.question,
            &bundle,
            self.supports_images,
        ));
        Self::tool_turns(&mut messages, &round.messages, self.supports_images);
        // Runtime notices (remaining tool calls, or why no tools are declared) join the last
        // user turn — the question or a tool-result turn — so the two roles still alternate
        // (#579, #595 review F3).
        for notice in round.runtime_notices() {
            let block = json!({
                "type": "text",
                "text": format!("Runtime notice: {notice}"),
            });
            match messages.last_mut() {
                Some(last) if last.get("role").and_then(Value::as_str) == Some("user") => {
                    match last.get_mut("content") {
                        Some(Value::Array(blocks)) => blocks.push(block),
                        Some(content) => {
                            let text = content.as_str().unwrap_or_default().to_owned();
                            *content = json!([{ "type": "text", "text": text }, block]);
                        }
                        None => last["content"] = json!([block]),
                    }
                }
                _ => messages.push(json!({ "role": "user", "content": [block] })),
            }
        }
        let system = TweakiePrompt::system_with_guidance(false, round.guidance.as_deref());
        let mut request = self.api_request(messages, system);
        if !round.tools.is_empty() {
            request.body["tools"] = tools(&round.tools);
        }
        request
    }

    /// The question with its rendered context, images first under their fixed labels.
    fn user_turn(question: &str, bundle: &ContextBundle, images: bool) -> Value {
        let rendered = crate::render::render(bundle, images);
        let mut content = image_blocks(&rendered.images);
        content.push(json!({
            "type": "text",
            "text": TweakiePrompt::user_text(question, &rendered.text),
        }));
        json!({ "role": "user", "content": content })
    }

    /// The tool conversation so far: assistant text/tool_use blocks, then the user's fenced
    /// tool_result block. The result content goes through the same fence as an item, so an
    /// expanded page cannot close it or forge a tag (#431).
    fn tool_turns(messages: &mut Vec<Value>, turns: &[AgentMessage], images: bool) {
        for turn in turns {
            match turn {
                AgentMessage::AssistantText(text) => {
                    assistant_block(messages, json!({ "type": "text", "text": text }));
                }
                AgentMessage::AssistantToolCall(call) => {
                    assistant_block(
                        messages,
                        json!({
                            "type": "tool_use",
                            "id": call.id.0,
                            "name": call.tool.name(),
                            "input": tool_input(&call.tool),
                        }),
                    );
                }
                AgentMessage::ToolResult(result) => {
                    let rendered = crate::render::render(&result.bundle, images);
                    let mut content = vec![json!({ "type": "text", "text": rendered.text })];
                    // The model can only correct a failed call if it can read why: the result's
                    // own notes travel fenced, beside the (empty) bundle (#431).
                    if !result.issues.is_empty() {
                        let notes: Vec<String> = result
                            .issues
                            .iter()
                            .map(|issue| format!("- {}", crate::render::fence_safe(&issue.message)))
                            .collect();
                        content.push(json!({
                            "type": "text",
                            "text": format!("<tool_notes>\n{}\n</tool_notes>", notes.join("\n")),
                        }));
                    }
                    // An `act` result carries a ticket-free summary. Its arguments and target are
                    // never rendered: the model may know what ran and whether it was verified,
                    // not the page text it acted on or a confirmation ticket.
                    if let Some(action) = &result.action {
                        content.push(json!({
                            "type": "text",
                            "text": format!(
                                "<action>\n{}\n</action>",
                                crate::render::fence_safe(&action_text(action))
                            ),
                        }));
                    }
                    content.extend(image_blocks(&rendered.images));
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": result.id.0,
                        "content": content,
                        "is_error": is_error(result),
                    });
                    // The API requires all results answering one assistant turn in a single user
                    // message; parallel tool calls would otherwise become consecutive user
                    // messages and be rejected (#431 review F6).
                    match messages.last_mut() {
                        Some(last) if Self::is_tool_result_message(last) => {
                            if let Some(blocks) =
                                last.get_mut("content").and_then(Value::as_array_mut)
                            {
                                blocks.push(block);
                            }
                        }
                        _ => messages.push(json!({ "role": "user", "content": [block] })),
                    }
                }
            }
        }
    }

    /// Whether `message` is a user turn made only of `tool_result` blocks: the shape another
    /// result may be merged into (#431 review F6).
    fn is_tool_result_message(message: &Value) -> bool {
        message.get("role").and_then(Value::as_str) == Some("user")
            && message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    !blocks.is_empty()
                        && blocks.iter().all(|block| {
                            block.get("type").and_then(Value::as_str) == Some("tool_result")
                        })
                })
    }

    fn api_request(&self, messages: Vec<Value>, system: String) -> ApiRequest {
        let mut headers = vec![
            ("content-type", "application/json".into()),
            ("x-api-key", self.api_key.clone()),
            ("anthropic-version", "2023-06-01".into()),
        ];
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "stream": true,
            "system": system,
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

/// Append a block to the last assistant message, or open one: consecutive assistant outputs are
/// one turn in the Messages API.
fn assistant_block(messages: &mut Vec<Value>, block: Value) {
    if let Some(last) = messages.last_mut()
        && last["role"] == "assistant"
        && let Some(content) = last["content"].as_array_mut()
    {
        content.push(block);
        return;
    }
    messages.push(json!({ "role": "assistant", "content": [block] }));
}

/// The provider-facing declarations of the run's tools.
fn tools(specs: &[AgentToolSpec]) -> Value {
    Value::Array(
        specs
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.input_schema,
                })
            })
            .collect(),
    )
}

/// A result is an error when it carries a real failure; a downgrade note is information, not a
/// failed call (#431).
fn is_error(result: &ToolResult) -> bool {
    result
        .issues
        .iter()
        .any(|issue| !matches!(issue.kind, IssueKind::Downgraded))
}

/// The one-line, ticket-free description of an action result. It names the verb, whether it
/// ran and was verified, what the user is being asked for, and which cheap effects it had; it
/// never names the target or args.
pub(crate) fn action_text(action: &ActionSummary) -> String {
    if !action.steps.is_empty() {
        return batch_text(action);
    }
    let mut line = if action.needs_authorization {
        format!(
            "action {}: needs the user's authorization; nothing ran",
            action.verb
        )
    } else if action.needs_confirmation {
        format!(
            "action {}: needs the user's confirmation; nothing ran",
            action.verb
        )
    } else if action.dispatched {
        format!(
            "action {}: ran via {}; dispatched, verified: {}",
            action.verb,
            action.rung.as_deref().unwrap_or("an engine"),
            if action.verified { "yes" } else { "no" }
        )
    } else {
        format!("action {}: did not run", action.verb)
    };
    line.push_str(&effects_text(action.effects));
    if let Some(snapshot) = &action.snapshot {
        line.push_str(&format!(
            "; the window was re-read as snapshot {} and earlier node references expired",
            snapshot.0
        ));
    }
    line
}

/// A batch's line: the card state or how far the steps got, then each step by verb and status.
/// A step's issue never carries its arguments, so the line is safe to hand back to the model.
fn batch_text(action: &ActionSummary) -> String {
    let total = action.steps.len();
    let mut line = if action.needs_authorization {
        format!("action batch of {total}: needs the user's authorization; nothing ran")
    } else if action.needs_confirmation {
        format!("action batch of {total}: needs the user's confirmation; nothing ran")
    } else {
        let done = action.steps.iter().filter(|step| step.done).count();
        // A batch refused before its first dispatch has no per-step issue at all, so the step
        // issues alone cannot tell "nothing ran" from "every step ran".
        if action.remaining == 0 && done == total {
            format!("action batch of {total}: all steps done")
        } else if done == 0 && action.remaining as usize >= total {
            format!("action batch of {total}: no step ran; the batch stopped before its first step")
        } else {
            format!(
                "action batch of {total}: {done} done, {} not run; the batch stopped at its first failure",
                action.remaining
            )
        }
    };
    for (index, step) in action.steps.iter().enumerate() {
        let status = if step.done {
            format!(
                "done, verified: {}",
                if step.verified { "yes" } else { "no" }
            )
        } else if let Some(issue) = &step.issue {
            format!("not done: {}", issue.message)
        } else {
            "not run".into()
        };
        line.push_str(&format!("; step {} `{}`: {status}", index + 1, step.verb));
    }
    line.push_str(&effects_text(action.effects));
    line
}

fn effects_text(effects: contracts::ActionEffects) -> String {
    let changed: Vec<&str> = [
        ("focus", effects.focus_changed),
        ("cursor", effects.cursor_moved),
        ("clipboard", effects.clipboard_changed),
        ("windows", effects.windows_changed),
        ("text", effects.text_changed),
    ]
    .into_iter()
    .filter(|(_, changed)| *changed)
    .map(|(name, _)| name)
    .collect();
    if changed.is_empty() {
        "; no focus, cursor, clipboard, window or text change".into()
    } else {
        format!("; changed: {}", changed.join(", "))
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

    /// The adapter implements the Messages API tool protocol, so every endpoint it talks to gets
    /// the loop (#573). Whether the upstream model translates the call is a per-round outcome —
    /// a native `tool_use` block or a parsed text call — not a property of its model id (#546).
    fn tool_support(&self) -> ToolSupport {
        ToolSupport::TweakieTools
    }

    fn ask(&self, request: AskRequest) -> AnswerStream {
        let api = self.make_request(&request);
        // No tools are offered, so an answer may name the markup without it being a call.
        AnswerStream::spawn(|sink| stream(api, sink, false))
    }

    fn ask_round(&self, round: AgentRound) -> AnswerStream {
        let guard_text = round.guards_tool_markup();
        let api = self.make_round_request(&round);
        AnswerStream::spawn(|sink| stream(api, sink, guard_text))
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

async fn stream(api: ApiRequest, sink: Sink, guard_text: bool) -> Result<(), AgentError> {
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
    let mut pump = MessagePump {
        guard_text,
        ..MessagePump::default()
    };
    while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|e| AgentError::Api(e.to_string()))?;
        for line in lines.push(&chunk) {
            if let Some(event) = sse::parse(&line) {
                pump.on_event(event, &sink)?;
            }
        }
    }
    pump.finish(&sink)?;
    Ok(())
}

/// The per-message state of an SSE stream: guarded text, tool blocks and usage. Split from the
/// HTTP loop so a test can replay a whole message without a server (#546 review F1).
#[derive(Default)]
struct MessagePump {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    tools: ToolStream,
    guard: TextGuard,
    /// Whether text-shaped markup in this round is a call. A normal tool round and the closing
    /// round of the same run both are; a single-turn answer may legitimately quote the markup as
    /// prose (#546 review F3, #579).
    guard_text: bool,
    /// Whether a native `tool_use` block was answered. Markup beside it is not a second call.
    native: bool,
}

impl MessagePump {
    fn on_event(&mut self, event: sse::Event, sink: &Sink) -> Result<(), AgentError> {
        match event {
            sse::Event::Text(text) if !self.guard_text => sink.text(text),
            sse::Event::Text(text) => {
                if let Ready::Text(ready) = self.guard.push(&text)
                    && !ready.is_empty()
                {
                    sink.text(ready);
                }
            }
            sse::Event::ToolStart {
                index,
                id,
                name,
                input,
            } => {
                self.flush_text(sink);
                if let Some(call) = self.tools.on_start(index, id, name, input) {
                    self.native = true;
                    sink.tool_call(call);
                }
            }
            sse::Event::ToolJson { index, partial } => {
                self.tools.on_json(index, &partial);
            }
            sse::Event::ToolStop { index } => {
                self.flush_text(sink);
                if let Some(call) = self.tools.on_stop(index) {
                    self.native = true;
                    sink.tool_call(call);
                }
            }
            sse::Event::Start {
                input_tokens: reported,
            } => self.input_tokens = Some(reported),
            sse::Event::Delta {
                stop_reason,
                input_tokens: reported_input,
                output_tokens: reported_output,
            } => {
                // Some Anthropic-compatible relays report the prompt cost only here, with
                // zeros in `message_start`; when both say, the final event wins.
                if let Some(reported) = reported_input {
                    self.input_tokens = Some(reported);
                }
                if let Some(reported) = reported_output {
                    self.output_tokens = Some(reported);
                }
                if stop_reason.as_deref() == Some("refusal") {
                    return Err(AgentError::Refusal);
                }
            }
            sse::Event::Error(message) => return Err(AgentError::Api(message)),
            _ => {}
        }
        Ok(())
    }

    /// The text a tool call ends. It must reach the sink before the call: the agent run drops
    /// text once it is waiting on the tool, so a guarded tail flushed later would be lost
    /// (#546 review F1).
    fn flush_text(&mut self, sink: &Sink) {
        if !self.guard_text || self.guard.is_markup() {
            return;
        }
        let tail = self.guard.finish();
        if !tail.is_empty() {
            sink.text(tail);
        }
    }

    /// Text held back only to catch a marker split across deltas is still the answer's tail. A
    /// block whose stop (or the rest of the message) was lost is still a call the model made:
    /// answer it instead of dropping the request silently (#431 review F4).
    fn finish(&mut self, sink: &Sink) -> Result<(), AgentError> {
        self.flush_text(sink);
        if let Some(call) = self.tools.finish() {
            self.native = true;
            sink.tool_call(call);
        }
        if self.guard_text && self.guard.is_markup() && !self.native {
            let Some(calls) = self.guard.calls() else {
                return Err(AgentError::Protocol(TOOL_MARKUP_MESSAGE.into()));
            };
            if calls.is_empty() {
                return Err(AgentError::Protocol(TOOL_MARKUP_MESSAGE.into()));
            }
            for call in calls {
                sink.tool_call(call);
            }
        }
        if let (Some(input), Some(output)) = (self.input_tokens, self.output_tokens) {
            sink.usage(input, output);
        }
        Ok(())
    }
}

/// One `tool_use` content block being streamed in: the id and name arrive at the block start and
/// the arguments in `input_json_delta` fragments until the block stops (#431).
struct PartialTool {
    index: u64,
    id: String,
    name: String,
    /// Arguments already present at the start block, JSON text. Official Anthropic sends `{}`
    /// and streams the real arguments; a relay may send the whole input here with no deltas.
    start_input: String,
    json: String,
}

impl PartialTool {
    fn into_call(self) -> ToolCall {
        // Deltas win when present; otherwise the start block's input is the call's arguments
        // (#431 review F7). A non-blank delta buffer that does not parse must not discard valid
        // start-block arguments: a relay may send both, with junk in between (#431 review F8).
        let input = serde_json::from_str::<Value>(&self.json)
            .ok()
            .or_else(|| serde_json::from_str::<Value>(&self.start_input).ok())
            .unwrap_or(Value::Null);
        ToolCall {
            id: ToolCallId(self.id),
            tool: parse_tool(&self.name, &input),
        }
    }
}

/// The `tool_use` blocks of one streamed message, assembled from their SSE events (#431).
/// Only complete blocks yield a call; a text block's stop is ignored because its index does
/// not match the tool block being assembled.
#[derive(Default)]
struct ToolStream {
    current: Option<PartialTool>,
    /// Indices whose block already closed or was answered as stalled. A relay replaying a
    /// `content_block_start` after its stop must not create a phantom call (#431 review F5).
    done: HashSet<u64>,
}

impl ToolStream {
    /// Starts a `tool_use` block. A block already being assembled under a different index is
    /// missing its stop event (a relay reordering or dropping one): it is returned so the caller
    /// can still answer the call rather than lose it (#431 review F3). A start for a block that
    /// is already being assembled or has already closed is ignored, so a duplicate or replayed
    /// event cannot discard fragments or create a phantom call (#431 review F5).
    fn on_start(
        &mut self,
        index: u64,
        id: String,
        name: String,
        input: String,
    ) -> Option<ToolCall> {
        // A start for the block already being assembled is a duplicate; one for a block that
        // already closed is a relay replay. Neither may restart or recreate a call.
        if self
            .current
            .as_ref()
            .is_some_and(|tool| tool.index == index)
            || self.done.contains(&index)
        {
            return None;
        }
        let stalled = match self.current.take() {
            Some(tool) => {
                self.done.insert(tool.index);
                Some(tool.into_call())
            }
            None => None,
        };
        self.current = Some(PartialTool {
            index,
            id,
            name,
            start_input: input,
            json: String::new(),
        });
        stalled
    }

    fn on_json(&mut self, index: u64, partial: &str) {
        if let Some(tool) = self.current.as_mut().filter(|tool| tool.index == index) {
            tool.json.push_str(partial);
        }
    }

    /// Closes the block at `index`. A stop for another block (text, thinking) leaves the tool
    /// being assembled untouched; only the matching stop yields a call.
    fn on_stop(&mut self, index: u64) -> Option<ToolCall> {
        if self
            .current
            .as_ref()
            .is_some_and(|tool| tool.index == index)
        {
            self.done.insert(index);
            self.current.take().map(PartialTool::into_call)
        } else {
            None
        }
    }

    /// Ends the stream: a block still open (its stop or the rest of the message was lost) is
    /// still answered rather than silently dropped (#431 review F4).
    fn finish(&mut self) -> Option<ToolCall> {
        let tool = self.current.take()?;
        self.done.insert(tool.index);
        Some(tool.into_call())
    }
}

/// Parses Messages API server-sent events. Each `data:` line carries a complete JSON event,
/// so lines are handled independently (blank separator lines are ignored).
pub(crate) mod sse {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    pub enum Event {
        Text(String),
        /// `content_block_start` of a `tool_use` block: its id and name.
        ToolStart {
            index: u64,
            id: String,
            name: String,
            /// JSON text already present at the start block, empty when none was sent.
            input: String,
        },
        /// `content_block_delta` with `input_json_delta`: one fragment of the arguments.
        ToolJson {
            index: u64,
            partial: String,
        },
        /// `content_block_stop`: the block is complete and can be assembled.
        ToolStop {
            index: u64,
        },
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
        index: Option<u64>,
        message: Option<Message>,
        delta: Option<Delta>,
        content_block: Option<ContentBlock>,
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
        partial_json: Option<String>,
        stop_reason: Option<String>,
    }

    #[derive(Deserialize)]
    struct ContentBlock {
        #[serde(rename = "type")]
        kind: Option<String>,
        id: Option<String>,
        name: Option<String>,
        /// Some relays put the whole argument object on the start block, with no deltas.
        input: Option<Value>,
    }

    #[derive(Deserialize)]
    struct ApiError {
        message: String,
    }

    pub fn parse(line: &str) -> Option<Event> {
        let json = line.strip_prefix("data:")?.trim();
        let Payload {
            kind,
            index,
            message,
            delta,
            content_block,
            usage,
            error,
        } = serde_json::from_str(json).ok()?;
        Some(match kind?.as_str() {
            "content_block_start" => match content_block {
                Some(ContentBlock {
                    kind: Some(k),
                    id: Some(id),
                    name: Some(name),
                    input,
                }) if k == "tool_use" => Event::ToolStart {
                    index: index?,
                    id,
                    name,
                    input: input.map(|value| value.to_string()).unwrap_or_default(),
                },
                _ => Event::Other,
            },
            "content_block_delta" => match delta {
                Some(Delta {
                    kind: Some(k),
                    text: Some(text),
                    ..
                }) if k == "text_delta" => Event::Text(text),
                Some(Delta {
                    kind: Some(k),
                    partial_json: Some(partial),
                    ..
                }) if k == "input_json_delta" => Event::ToolJson {
                    index: index?,
                    partial,
                },
                _ => Event::Other,
            },
            "content_block_stop" => Event::ToolStop { index: index? },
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
    use crate::stream::AgentOutput;
    use contracts::ContextBundle;

    #[test]
    fn text_delta() {
        let line = r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#;
        assert_eq!(parse(line), Some(Event::Text("Hello".into())));
    }

    const DSML_EDIT: &str = concat!(
        "<｜｜DSML｜｜ calls>\n",
        "<｜｜DSML｜｜ invoke name=\"content.edit\">\n",
        "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
        "<｜｜DSML｜｜ parameter name=\"op\" string=\"true\">insert</｜｜DSML｜｜ parameter>\n",
        "<｜｜DSML｜｜ parameter name=\"position\" string=\"true\">after</｜｜DSML｜｜ parameter>\n",
        "<｜｜DSML｜｜ parameter name=\"value\" string=\"true\">x</｜｜DSML｜｜ parameter>\n",
        "<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n",
        "</｜｜DSML｜｜ invoke>\n",
        "</｜｜DSML｜｜ calls>"
    );

    /// The marker arrives in fragments, as text deltas do; the assembled call is delivered.
    #[tokio::test]
    async fn a_text_shaped_call_split_across_deltas_becomes_a_call() {
        let (sink, mut outputs) = Sink::test_pair();
        let mut pump = MessagePump {
            guard_text: true,
            ..MessagePump::default()
        };
        let chunks: Vec<String> = DSML_EDIT.chars().map(|c| c.to_string()).collect();
        for chunk in &chunks {
            pump.on_event(Event::Text(chunk.clone()), &sink)
                .expect("markup is held, not failed");
        }
        pump.finish(&sink).expect("the call parsed");
        drop(sink);
        let mut call = None;
        while let Ok(item) = outputs.try_recv() {
            if let AgentOutput::ToolCall(found) = item.expect("no error") {
                call = Some(found);
            }
        }
        let call = call.expect("the typed call");
        assert!(matches!(
            call.tool,
            contracts::TweakieTool::ContentEdit { .. }
        ));
        assert!(call.id.0.starts_with("toolu_text_"));
    }

    #[tokio::test]
    async fn incomplete_markup_stays_a_protocol_error() {
        let (sink, _outputs) = Sink::test_pair();
        let mut pump = MessagePump {
            guard_text: true,
            ..MessagePump::default()
        };
        pump.on_event(
            Event::Text("Let me edit. <｜｜DSML｜｜ calls> ...".into()),
            &sink,
        )
        .expect("markup is held");
        assert!(pump.finish(&sink).is_err(), "no call was written");
    }

    /// A round that writes a preamble and then calls a tool must deliver the text first: the
    /// agent run drops text once it is waiting on the tool (#546 review F1).
    #[tokio::test]
    async fn text_before_a_tool_call_reaches_the_sink_before_the_call() {
        for preamble in ["Let me read that. ", "Reading."] {
            let (sink, mut outputs) = Sink::test_pair();
            let mut pump = MessagePump {
                guard_text: true,
                ..MessagePump::default()
            };
            let lines = [
                format!(
                    r#"data: {{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{preamble}"}}}}"#
                ),
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"content.read","input":{}}}"#.into(),
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"ref\":\"r-1\"}"}}"#.into(),
                r#"data: {"type":"content_block_stop","index":1}"#.into(),
            ];
            for line in &lines {
                let event = parse(line).expect("a parsed event");
                pump.on_event(event, &sink).expect("no protocol error");
            }
            pump.finish(&sink).expect("no protocol error");
            drop(sink);

            let mut text = String::new();
            let mut called = false;
            while let Some(item) = outputs.recv().await {
                match item.expect("no error") {
                    AgentOutput::Text(chunk) => {
                        assert!(!called, "text arrived after the tool call");
                        text += &chunk;
                    }
                    AgentOutput::ToolCall(call) => {
                        called = true;
                        assert_eq!(call.id, ToolCallId("toolu_1".into()));
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert!(called, "the call is still delivered");
            assert_eq!(text, preamble);
        }
    }

    /// A single-turn answer has no tools to call, so markup it quotes is prose, not a call that
    /// must be refused with a step-by-step message (#546 review F3).
    #[test]
    fn a_single_turn_answer_may_quote_the_markup() {
        let (sink, mut outputs) = Sink::test_pair();
        let mut pump = MessagePump::default();
        let text = "<｜DSML｜ tool_calls> is how DeepSeek writes a call.";
        pump.on_event(Event::Text(text.into()), &sink)
            .expect("no tools were offered");
        pump.finish(&sink).expect("no protocol error");
        drop(sink);
        let mut answer = String::new();
        while let Ok(item) = outputs.try_recv() {
            match item.expect("no error") {
                AgentOutput::Text(chunk) => answer += &chunk,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(answer, text);
    }

    #[test]
    fn every_messages_api_endpoint_advertises_the_loop() {
        for (base_url, model) in [
            ("https://api.anthropic.com", "claude-sonnet-5"),
            ("https://relay.example/v1", "DeepSeek-V4.1-Flash-1017"),
        ] {
            let provider = AnthropicProvider {
                base_url: base_url.into(),
                model: model.into(),
                ..AnthropicProvider::new("k")
            };
            assert_eq!(
                provider.tool_support(),
                ToolSupport::TweakieTools,
                "{base_url} {model}"
            );
        }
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
    fn a_tool_use_block_streams_its_id_name_and_argument_fragments() {
        let start = r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"content.read","input":{}}}"#;
        assert_eq!(
            parse(start),
            Some(Event::ToolStart {
                index: 1,
                id: "toolu_1".into(),
                name: "content.read".into(),
                input: "{}".into(),
            })
        );
        let fragment = r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"handle\":"}}"#;
        assert_eq!(
            parse(fragment),
            Some(Event::ToolJson {
                index: 1,
                partial: "{\"handle\":".into(),
            })
        );
        let stop = r#"data: {"type":"content_block_stop","index":1}"#;
        assert_eq!(parse(stop), Some(Event::ToolStop { index: 1 }));
        // A text block reports its start and stop too; only the tool block is assembled.
        let text_start = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;
        assert_eq!(parse(text_start), Some(Event::Other));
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

    fn round(messages: Vec<AgentMessage>) -> AgentRound {
        AgentRound {
            round: 0,
            question: "Where is this?".into(),
            bundle: Some(Arc::new(packet())),
            history: Some(Arc::new(vec![])),
            messages: Arc::new(messages),
            tools: Arc::new(vec![read_spec()]),
            guidance: None,
            notice: None,
            tool_calls_remaining: None,
            target: contracts::TargetModel::default(),
        }
    }

    #[test]
    fn a_tool_round_declares_the_tools_and_still_sends_the_context() {
        let provider = AnthropicProvider::new("k");
        let request = provider.make_round_request(&round(vec![]));
        let tools = request.body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "content.read");
        assert_eq!(tools[0]["input_schema"]["required"][0], "ref");
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "the question turn");
        let text = messages[0]["content"].as_array().unwrap().last().unwrap()["text"]
            .as_str()
            .unwrap();
        assert!(text.ends_with("Where is this?"), "{text}");
        assert!(text.contains("app: Preview"));
    }

    #[test]
    fn the_second_round_carries_the_call_and_the_fenced_result() {
        use contracts::TweakieTool;
        let call = ToolCall {
            id: ToolCallId("toolu_1".into()),
            tool: TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-1".into())),
                cursor: None,
            },
        };
        let result = ToolResult {
            id: call.id.clone(),
            bundle: packet(),
            issues: vec![],
            cached: true,
            action: None,
        };
        let provider = AnthropicProvider::new("k");
        let request = provider.make_round_request(&round(vec![
            AgentMessage::AssistantText("Let me look.".into()),
            AgentMessage::AssistantToolCall(call),
            AgentMessage::ToolResult(result),
        ]));
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "question, assistant turn, tool result");
        let assistant = messages[1]["content"].as_array().unwrap();
        assert_eq!(assistant[0]["type"], "text");
        assert_eq!(assistant[0]["text"], "Let me look.");
        assert_eq!(assistant[1]["type"], "tool_use");
        assert_eq!(assistant[1]["id"], "toolu_1");
        assert_eq!(assistant[1]["name"], "content.read");
        assert_eq!(assistant[1]["input"]["ref"], "r-1");
        let tool_result = &messages[2]["content"][0];
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(tool_result["type"], "tool_result");
        assert_eq!(tool_result["tool_use_id"], "toolu_1");
        assert_eq!(tool_result["is_error"], false);
        let text = tool_result["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("<context trust=\"mixed\">"), "{text}");
        assert!(text.contains("app: Preview"));
        // The result's images travel under the same fixed label as an item's image.
        assert_eq!(tool_result["content"][1]["text"], "Image 1 (screenshot):");
        assert_eq!(tool_result["content"][2]["type"], "image");
    }

    #[test]
    fn a_closing_round_appends_the_notice_to_the_last_tool_result_turn() {
        use contracts::TweakieTool;
        let call = ToolCall {
            id: ToolCallId("toolu_3".into()),
            tool: TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-1".into())),
                cursor: None,
            },
        };
        let result = ToolResult {
            id: call.id.clone(),
            bundle: packet(),
            issues: vec![],
            cached: false,
            action: None,
        };
        let mut round = round(vec![
            AgentMessage::AssistantToolCall(call),
            AgentMessage::ToolResult(result),
        ]);
        round.tools = Arc::new(Vec::new());
        round.notice = Some("The tool budget is spent. Answer with what you have.".into());
        let request = AnthropicProvider::new("k").make_round_request(&round);

        assert!(request.body.get("tools").is_none(), "no tools are declared");
        assert!(
            round.guards_tool_markup(),
            "the closing round still guards markup"
        );
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "the notice joins the tool-result turn");
        let last = messages[2]["content"].as_array().unwrap();
        let notice = last.last().expect("the notice block");
        assert_eq!(notice["type"], "text");
        assert!(
            notice["text"]
                .as_str()
                .unwrap()
                .contains("The tool budget is spent."),
            "{notice}"
        );
    }

    #[test]
    fn a_closing_round_without_a_tool_result_joins_the_question_turn() {
        let mut round = round(vec![]);
        round.tools = Arc::new(Vec::new());
        round.notice = Some("The time limit is reached. Answer with what you have.".into());
        let request = AnthropicProvider::new("k").make_round_request(&round);

        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "the notice joins the question turn");
        let content = messages[0]["content"].as_array().unwrap();
        let notice = content.last().expect("the notice block");
        assert_eq!(notice["type"], "text");
        assert!(
            notice["text"]
                .as_str()
                .unwrap()
                .contains("The time limit is reached."),
            "{notice}"
        );
        let question = content[content.len() - 2]["text"].as_str().unwrap();
        assert!(question.ends_with("Where is this?"), "{question}");
    }

    #[test]
    fn two_notices_join_one_user_turn() {
        let mut round = round(vec![]);
        round.tools = Arc::new(Vec::new());
        round.notice = Some("The tool budget is spent. Answer with what you have.".into());
        round.tool_calls_remaining = Some(0);
        let request = AnthropicProvider::new("k").make_round_request(&round);

        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "both notices join the question turn");
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, [Some("user")]);
        let content = messages[0]["content"].as_array().unwrap();
        assert_eq!(
            content[content.len() - 2]["text"],
            "Runtime notice: Tool calls remaining in this run: 0."
        );
        assert_eq!(
            content[content.len() - 1]["text"],
            "Runtime notice: The tool budget is spent. Answer with what you have."
        );
    }

    #[test]
    fn a_tool_round_appends_guidance_to_the_system_prompt_and_the_remaining_count_to_the_turn() {
        use contracts::TweakieTool;
        let call = ToolCall {
            id: ToolCallId("toolu_4".into()),
            tool: TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-1".into())),
                cursor: None,
            },
        };
        let result = ToolResult {
            id: call.id.clone(),
            bundle: packet(),
            issues: vec![],
            cached: false,
            action: None,
        };
        let mut round = round(vec![
            AgentMessage::AssistantToolCall(call),
            AgentMessage::ToolResult(result),
        ]);
        round.guidance = Some("GUIDANCE-TEXT".into());
        round.tool_calls_remaining = Some(4);
        let request = AnthropicProvider::new("k").make_round_request(&round);

        let system = request.body["system"].as_str().unwrap();
        assert!(
            system.ends_with("\n\nGUIDANCE-TEXT"),
            "the guidance follows the base prompt: {system}"
        );
        assert!(system.starts_with(&TweakiePrompt::system(false)));
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "the notice joins the tool-result turn");
        let last = messages[2]["content"].as_array().unwrap();
        let notice = last.last().expect("the remaining-call notice");
        assert_eq!(notice["type"], "text");
        assert_eq!(
            notice["text"],
            "Runtime notice: Tool calls remaining in this run: 4."
        );
    }

    #[test]
    fn the_first_round_gets_guidance_without_a_remaining_count_notice() {
        let mut round = round(vec![]);
        round.guidance = Some("GUIDANCE-TEXT".into());
        round.tool_calls_remaining = None;
        let request = AnthropicProvider::new("k").make_round_request(&round);
        let system = request.body["system"].as_str().unwrap();
        assert!(system.ends_with("\n\nGUIDANCE-TEXT"), "{system}");
        let messages = request.body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "only the question turn");
        assert!(
            !messages[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Runtime notice"))),
            "no notice without a tool result"
        );
    }

    #[test]
    fn a_failed_result_is_marked_as_an_error_but_a_downgrade_is_not() {
        use contracts::TweakieTool;
        let call = ToolCall {
            id: ToolCallId("toolu_2".into()),
            tool: TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-gone".into())),
                cursor: None,
            },
        };
        let failed = ToolResult::failed(
            call.id.clone(),
            contracts::Issue::new(IssueKind::Expired, "h-gone is no longer cached"),
        );
        let downgraded = ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle::default(),
            issues: vec![contracts::Issue::new(
                IssueKind::Downgraded,
                "a higher tier was unavailable",
            )],
            cached: true,
            action: None,
        };
        let provider = AnthropicProvider::new("k");
        for (result, expected, needle) in [
            (failed, true, "h-gone is no longer cached"),
            (downgraded, false, "a higher tier was unavailable"),
        ] {
            let request = provider.make_round_request(&round(vec![
                AgentMessage::AssistantToolCall(call.clone()),
                AgentMessage::ToolResult(result),
            ]));
            let messages = request.body["messages"].as_array().unwrap();
            let tool_result = &messages[2]["content"][0];
            assert_eq!(tool_result["is_error"], expected);
            // The model reads why the call failed (or was downgraded) in fenced notes.
            let notes = tool_result["content"][1]["text"].as_str().unwrap();
            assert!(notes.starts_with("<tool_notes>"), "{notes}");
            assert!(notes.contains(needle), "{notes}");
        }
    }

    #[test]
    fn an_action_result_renders_its_summary_but_never_the_ticket_or_arguments() {
        use contracts::{ActionRequest, ActionTarget, TweakieTool};
        let call = ToolCall {
            id: ToolCallId("toolu_act".into()),
            tool: TweakieTool::DesktopAct {
                request: ActionRequest {
                    verb: "delete".into(),
                    target: Some(ActionTarget::Node(contracts::NodeRef {
                        snapshot: contracts::SnapshotId("s-1".into()),
                        node: contracts::NodeId("uia-rt:9.9".into()),
                    })),
                    args: serde_json::json!({ "item": "a secret page body" }),
                },
                mode: contracts::ActMode::Inline,
            },
        };
        let result = ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle::default(),
            issues: Vec::new(),
            cached: false,
            action: Some(ActionSummary {
                verb: "delete".into(),
                rung: None,
                dispatched: false,
                verified: false,
                effects: contracts::ActionEffects::default(),
                needs_confirmation: true,
                needs_authorization: false,
                snapshot: None,
                steps: Vec::new(),
                remaining: 0,
            }),
        };
        let provider = AnthropicProvider::new("k");
        let request = provider.make_round_request(&round(vec![
            AgentMessage::AssistantToolCall(call),
            AgentMessage::ToolResult(result),
        ]));
        let messages = request.body["messages"].as_array().unwrap();
        let tool_result = &messages[2]["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        let blocks = tool_result["content"].as_array().unwrap();
        let text = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("needs the user's confirmation"), "{text}");
        assert!(!text.contains("t-secret"), "{text}");
        assert!(!text.contains("a secret page body"), "{text}");
        assert!(!text.contains("uia-rt:9.9"), "{text}");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn an_authorization_summary_tells_the_model_the_user_is_asked() {
        // The panel shows an authorization card, so the model must not read the result as a
        // plain failure or suggest a workaround.
        let text = action_text(&ActionSummary {
            verb: "invoke".into(),
            rung: None,
            dispatched: false,
            verified: false,
            effects: contracts::ActionEffects::default(),
            needs_confirmation: false,
            needs_authorization: true,
            snapshot: None,
            steps: Vec::new(),
            remaining: 0,
        });
        assert!(text.contains("needs the user's authorization"), "{text}");
        assert!(text.contains("nothing ran"), "{text}");
    }

    #[test]
    fn a_batch_refused_before_its_first_step_does_not_read_as_done() {
        // A refusal before any dispatch leaves no per-step report: every step is not-done with
        // no issue, which is indistinguishable from success unless the text checks `remaining`.
        let step = || contracts::ActionStepSummary {
            verb: "toggle".into(),
            done: false,
            dispatched: false,
            verified: false,
            effects: contracts::ActionEffects::default(),
            issue: None,
        };
        let text = action_text(&ActionSummary {
            verb: "batch".into(),
            rung: None,
            dispatched: false,
            verified: false,
            effects: contracts::ActionEffects::default(),
            needs_confirmation: false,
            needs_authorization: false,
            snapshot: None,
            steps: vec![step(), step()],
            remaining: 2,
        });
        assert!(text.contains("no step ran"), "{text}");
        assert!(!text.contains("all steps done"), "{text}");
    }

    #[test]
    fn two_tool_results_answer_one_assistant_turn_in_one_user_message() {
        // Parallel calls share one assistant turn, so their results share one user message;
        // consecutive user messages would be rejected by the API (#431 review F6).
        let result = |id: &str| {
            AgentMessage::ToolResult(ToolResult {
                id: ToolCallId(id.into()),
                bundle: ContextBundle::default(),
                issues: Vec::new(),
                cached: true,
                action: None,
            })
        };
        let mut messages = Vec::new();
        AnthropicProvider::tool_turns(&mut messages, &[result("call-a"), result("call-b")], false);
        assert_eq!(messages.len(), 1, "one user turn, not two");
        let blocks = messages[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["tool_use_id"], "call-a");
        assert_eq!(blocks[1]["tool_use_id"], "call-b");
    }

    #[test]
    fn arguments_sent_on_the_start_block_are_used_when_no_deltas_arrive() {
        use contracts::TweakieTool;
        // A relay may put the whole input on content_block_start and send no deltas (#431
        // review F7).
        let start = r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_x","name":"content.read","input":{"ref":"r-2"}}}"#;
        let Some(Event::ToolStart {
            index,
            id,
            name,
            input,
        }) = parse(start)
        else {
            panic!("a tool start event");
        };
        assert_eq!(input, r#"{"ref":"r-2"}"#);
        let mut tools = ToolStream::default();
        assert!(tools.on_start(index, id, name, input).is_none());
        let call = tools.on_stop(index).expect("the call from the start block");
        assert_eq!(
            call.tool,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-2".into())),
                cursor: None
            }
        );
    }

    #[test]
    fn unparseable_deltas_fall_back_to_the_start_block_arguments() {
        use contracts::TweakieTool;
        // A relay may send both a complete input on the start block and non-empty deltas that do
        // not concatenate to valid JSON; the start block still holds the real arguments (#431
        // review F8).
        let mut tools = ToolStream::default();
        assert!(
            tools
                .on_start(
                    1,
                    "toolu_x".into(),
                    "content.read".into(),
                    r#"{"ref":"r-3"}"#.into(),
                )
                .is_none()
        );
        tools.on_json(1, "\"junk");
        let call = tools.on_stop(1).expect("the call from the start block");
        assert_eq!(
            call.tool,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-3".into())),
                cursor: None
            }
        );
    }

    #[test]
    fn a_scripted_stream_assembles_two_rounds_and_a_malformed_call() {
        use contracts::TweakieTool;
        let mut tools = ToolStream::default();
        // Round 1: the text block stops first (no call), then a well-formed expand arrives in
        // two argument fragments.
        assert!(tools.on_stop(0).is_none(), "a text block is not a call");
        assert!(
            tools
                .on_start(1, "toolu_1".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        tools.on_json(1, r#"{"ref":"#);
        // A stop for another block (a text block behind the relay) must not drop the pending
        // tool call (#431 review F3).
        assert!(tools.on_stop(0).is_none());
        tools.on_json(1, r#""r-1"}"#);
        let call = tools.on_stop(1).expect("the assembled call");
        assert_eq!(call.id, ToolCallId("toolu_1".into()));
        assert_eq!(
            call.tool,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-1".into())),
                cursor: None
            }
        );
        assert!(tools.on_stop(1).is_none(), "a block is assembled once");

        // Round 2 is a new message, so it gets a fresh assembler: block indices restart at 0.
        let mut tools = ToolStream::default();
        // An unknown name and broken argument JSON each become Unknown; they are reported to
        // the model, never executed.
        assert!(
            tools
                .on_start(1, "toolu_2".into(), "web.search".into(), String::new(),)
                .is_none()
        );
        tools.on_json(1, r#"{"q":"x"}"#);
        let unknown = tools.on_stop(1).expect("the unknown call");
        assert_eq!(unknown.id, ToolCallId("toolu_2".into()));
        assert!(
            matches!(unknown.tool, TweakieTool::Unknown { ref name, .. } if name == "web.search")
        );

        assert!(
            tools
                .on_start(2, "toolu_3".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        tools.on_json(2, "{not json");
        let broken = tools.on_stop(2).expect("the malformed call");
        assert!(matches!(
            broken.tool,
            TweakieTool::Unknown { ref name, .. } if name == "content.read"
        ));
    }

    #[test]
    fn a_start_whose_predecessor_never_stopped_still_yields_both_calls() {
        // A relay that drops a content_block_stop must not cost Tweakie the call: the pending
        // block is returned when the next one starts (#431 review F3).
        let mut tools = ToolStream::default();
        assert!(
            tools
                .on_start(1, "toolu_a".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        tools.on_json(1, r#"{"ref":"r-1"}"#);
        let stalled = tools
            .on_start(2, "toolu_b".into(), "web.search".into(), String::new())
            .expect("the block that never stopped is still answered");
        assert_eq!(stalled.id, ToolCallId("toolu_a".into()));
        tools.on_json(2, r#"{"q":"y"}"#);
        let next = tools.on_stop(2).expect("the second call");
        assert_eq!(next.id, ToolCallId("toolu_b".into()));
        assert!(tools.on_stop(2).is_none());
    }

    #[test]
    fn a_duplicated_start_keeps_the_fragments_already_read() {
        use contracts::TweakieTool;
        let mut tools = ToolStream::default();
        assert!(
            tools
                .on_start(1, "toolu_a".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        tools.on_json(1, r#"{"ref":"r-1"}"#);
        // A duplicated content_block_start for the same block is ignored, not restarted.
        assert!(
            tools
                .on_start(1, "toolu_a".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        let call = tools.on_stop(1).expect("the assembled call");
        assert_eq!(
            call.tool,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: Some(contracts::ContentRef("r-1".into())),
                cursor: None
            }
        );
    }

    #[test]
    fn a_start_after_its_stop_is_a_replay_and_creates_no_call() {
        // A relay replaying a content_block_start after its stop must not create an empty
        // phantom call, and must not make the next real block look stalled (#431 review F5).
        let mut tools = ToolStream::default();
        assert!(
            tools
                .on_start(1, "toolu_a".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        tools.on_json(1, r#"{"ref":"r-1"}"#);
        let first = tools.on_stop(1).expect("the real call");
        assert_eq!(first.id, ToolCallId("toolu_a".into()));

        assert!(
            tools
                .on_start(1, "toolu_a".into(), "content.read".into(), String::new(),)
                .is_none(),
            "a replayed start is ignored"
        );
        assert!(
            tools.on_stop(1).is_none(),
            "the same call is not emitted twice"
        );
        // The next real block is not mistaken for the phantom's successor.
        assert!(
            tools
                .on_start(2, "toolu_b".into(), "web.search".into(), String::new(),)
                .is_none()
        );
        assert!(tools.on_stop(2).is_some());
    }

    #[test]
    fn a_stream_that_ends_before_the_final_stop_still_yields_the_call() {
        // The message's last content_block_stop was dropped (or the stream was truncated):
        // the call the model made must not be lost (#431 review F4).
        let mut tools = ToolStream::default();
        assert!(
            tools
                .on_start(1, "toolu_a".into(), "content.read".into(), String::new(),)
                .is_none()
        );
        tools.on_json(1, r#"{"ref":"r-1"}"#);
        let call = tools
            .finish()
            .expect("the unfinished block is still a call");
        assert_eq!(call.id, ToolCallId("toolu_a".into()));
        assert!(matches!(
            call.tool,
            contracts::TweakieTool::ContentRead { .. }
        ));
        assert!(tools.finish().is_none(), "the stream is flushed once");
        assert!(tools.on_stop(1).is_none(), "a late stop adds nothing");
    }

    #[test]
    fn the_messages_api_backend_offers_tweakie_tools() {
        assert_eq!(
            AnthropicProvider::new("k").tool_support(),
            ToolSupport::TweakieTools
        );
    }

    /// Manual evidence for #431: a real two-round tool loop against the configured endpoint.
    /// Ignored by default so CI never makes a network call; run it by hand with
    /// `cargo test -p model-call live_two_round_tool_use -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "live network round-trip; manual evidence for #431, never run in CI"]
    async fn live_two_round_tool_use() {
        use contracts::Issue;
        let base_url = env_value("ANTHROPIC_BASE_URL").expect("ANTHROPIC_BASE_URL");
        let api_key = env_value("ANTHROPIC_AUTH_TOKEN")
            .or_else(|| env_value("ANTHROPIC_API_KEY"))
            .expect("an Anthropic token");
        let provider = AnthropicProvider {
            base_url,
            model: env_value("ANTHROPIC_MODEL").unwrap_or_else(|| DEFAULT_MODEL.into()),
            supports_images: false,
            ..AnthropicProvider::new(api_key)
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
                AgentOutput::Text(chunk) => text += &chunk,
                AgentOutput::ToolCall(call_item) => call = Some(call_item),
                _ => {}
            }
        }
        let call = call.expect("round 0 asks for content.read");
        println!("round 0 text: {text:?}\nround 0 call: {call:?}");

        let result = ToolResult::failed(
            call.id.clone(),
            Issue::new(IssueKind::Expired, "r-live is not in this workspace"),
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
            if let AgentOutput::Text(chunk) = item.expect("round 1 item") {
                answer += &chunk;
            }
        }
        println!("round 1 answer: {answer:?}");
        assert!(
            !answer.trim().is_empty(),
            "round 1 answers after the result"
        );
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
