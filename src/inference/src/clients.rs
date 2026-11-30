//! One-shot structured calls to the model backend Settings already knows: Anthropic Messages and
//! OpenAI-compatible chat completions.
//!
//! A call forces a single tool, `answer`, whose input schema is [`Schema::json_schema`], and
//! parses the tool input into `T`. Forcing the tool is what makes the answer structured on both
//! protocols without a model-specific JSON mode; the returned value never goes through prose.
//!
//! The API key is passed in by the caller (from the OS secret store), kept only in memory, and
//! never logged. A local endpoint on loopback bypasses the system proxy.

use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine;
use common::Cancel;
use contracts::{Budget, Issue, IssueKind};
use serde_json::{Value, json};

/// Anthropic's API root, used when Settings has no base URL.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
/// The small model inference uses when Settings names none: structured calls are prompt-heavy and
/// cheap to judge, so the fastest Claude is the sensible default.
pub const ANTHROPIC_DEFAULT_MODEL: &str = "claude-haiku-4-5-20251001";
/// OpenAI's API root, used when Settings has no base URL.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

/// A network call always has an upper bound, so a stuck socket cannot hold a hunt forever. A
/// caller can shorten it with [`Budget::time`].
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// The forced tool: its input is the structured answer.
const ANSWER_TOOL: &str = "answer";

/// Which wire protocol the configured endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Anthropic,
    OpenAiCompatible,
}

/// How an Anthropic-protocol endpoint expects the key. Anthropic's API and relays that follow its
/// Messages API take `x-api-key`; Claude Code's gateway setup takes a Bearer token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicAuth {
    #[default]
    ApiKey,
    Bearer,
}

/// Everything the client needs to reach a model. The app builds it from Settings and the OS
/// secret store: the backend and model fields match the agent provider's Settings, and the key is
/// whichever secret the chosen API choice stores.
#[derive(Clone, PartialEq, Eq)]
pub struct InferenceConfig {
    pub backend: Backend,
    /// API root (`https://api.anthropic.com`, `https://host/v1`) or the full endpoint.
    pub base_url: Option<String>,
    /// Model id. Required for OpenAI-compatible endpoints; Anthropic falls back to
    /// [`ANTHROPIC_DEFAULT_MODEL`].
    pub model: Option<String>,
    /// API key; Anthropic requires one, an OpenAI-compatible local gateway may not.
    pub api_key: Option<String>,
    /// How an Anthropic endpoint wants the key. Ignored by an OpenAI-compatible endpoint, which
    /// always sends `Authorization: Bearer` when a key is set.
    pub auth: AnthropicAuth,
    /// Largest answer the model may return.
    pub max_tokens: u32,
}

impl Default for InferenceConfig {
    fn default() -> Self {
        Self {
            backend: Backend::Anthropic,
            base_url: None,
            model: None,
            api_key: None,
            auth: AnthropicAuth::ApiKey,
            max_tokens: DEFAULT_MAX_TOKENS,
        }
    }
}

impl fmt::Debug for InferenceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InferenceConfig")
            .field("backend", &self.backend)
            .field(
                "base_url",
                &self
                    .base_url
                    .as_deref()
                    .map(redacted_url)
                    .unwrap_or_else(|| "<unset>".into()),
            )
            .field("model", &self.model)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|_| "<set>").unwrap_or("<unset>"),
            )
            .field("auth", &self.auth)
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

pub(crate) struct Client {
    backend: Backend,
    url: String,
    api_key: Option<String>,
    auth: AnthropicAuth,
    model: String,
    max_tokens: u32,
    http: reqwest::blocking::Client,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("backend", &self.backend)
            .field("url", &redacted_url(&self.url))
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

impl Client {
    pub(crate) fn new(config: InferenceConfig) -> Result<Self, Issue> {
        let base_url = clean(config.base_url.as_deref());
        let model = clean(config.model.as_deref());
        let api_key = clean(config.api_key.as_deref());
        // A header value that is not valid HTTP (a newline from a multi-line paste, a control
        // byte, non-ASCII) would make `RequestBuilder::header` panic: refuse it here instead.
        if let Some(key) = api_key
            && reqwest::header::HeaderValue::from_str(key).is_err()
        {
            return Err(Issue::new(
                IssueKind::Failed,
                "inference: the API key is not a valid HTTP header value",
            ));
        }
        let (url, model) = match config.backend {
            Backend::Anthropic => {
                if api_key.is_none() {
                    return Err(Issue::new(
                        IssueKind::Failed,
                        "inference: an Anthropic API key is required",
                    ));
                }
                (
                    anthropic_endpoint(base_url.unwrap_or(ANTHROPIC_BASE_URL)),
                    model.unwrap_or(ANTHROPIC_DEFAULT_MODEL).to_owned(),
                )
            }
            Backend::OpenAiCompatible => {
                let model = model.ok_or_else(|| {
                    Issue::new(
                        IssueKind::Failed,
                        "inference: an OpenAI-compatible endpoint needs a model id",
                    )
                })?;
                (
                    openai_endpoint(base_url.unwrap_or(OPENAI_BASE_URL)),
                    model.to_owned(),
                )
            }
        };
        let mut builder = reqwest::blocking::Client::builder()
            .user_agent(format!("tweakie/{}", env!("CARGO_PKG_VERSION")))
            // One-shot API endpoints do not redirect. Following one could move the key, the
            // prompt and the screenshots to another host; a 3xx falls through to the HTTP error
            // path instead.
            .redirect(reqwest::redirect::Policy::none());
        // A local model server should never go through an HTTP proxy picked up from the
        // environment.
        if is_loopback(&url) {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|error| Issue::new(IssueKind::Failed, format!("inference: {error}")))?;
        Ok(Self {
            backend: config.backend,
            url,
            api_key: api_key.map(str::to_owned),
            auth: config.auth,
            model,
            max_tokens: config.max_tokens,
            http,
        })
    }

    /// The model id this client sends, for the usage record.
    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn infer_value(
        &self,
        system: &str,
        prompt: &str,
        images: &[Vec<u8>],
        schema: Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<Value, Issue> {
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "inference: cancelled"));
        }
        // A call always asks for at least one token; a zero budget allows no call at all.
        if budget.tokens == Some(0) {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "inference: no token budget",
            ));
        }
        let mut request = self.request(system, prompt, images, schema);
        // The answer is the whole output of the call: cap it by the token budget when the caller
        // set one, so a small budget cannot be overspent by a long structured answer.
        if let Some(tokens) = budget.tokens {
            let capped = tokens.min(u64::from(self.max_tokens.max(1))) as u32;
            request.body["max_tokens"] = json!(capped.max(1));
        }
        let timeout = budget.time.unwrap_or(DEFAULT_TIMEOUT);
        let mut builder = self.http.post(&request.url).timeout(timeout);
        for (name, value) in &request.headers {
            builder = builder.header(*name, value);
        }
        let response = builder
            .json(&request.body)
            .send()
            .map_err(transport_issue)?;
        // The call is blocking, so a cancel arriving mid-flight can only discard a finished
        // answer; the timeout bounds how long that can take.
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "inference: cancelled"));
        }
        let status = response.status();
        // Reading the body can fail on its own (a dropped connection, or the timeout expiring
        // after the headers): report that cause rather than an empty body.
        let body = response.text().map_err(transport_issue)?;
        if !status.is_success() {
            return Err(http_issue(
                status.as_u16(),
                &body,
                &self.url,
                self.api_key.as_deref(),
            ));
        }
        self.answer(&body)
    }

    fn request(&self, system: &str, prompt: &str, images: &[Vec<u8>], schema: Value) -> Request {
        match self.backend {
            Backend::Anthropic => self.anthropic_request(system, prompt, images, schema),
            Backend::OpenAiCompatible => self.openai_request(system, prompt, images, schema),
        }
    }

    fn anthropic_request(
        &self,
        system: &str,
        prompt: &str,
        images: &[Vec<u8>],
        schema: Value,
    ) -> Request {
        let mut content = Vec::with_capacity(images.len() + 1);
        for jpeg in images {
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": encode(jpeg),
                },
            }));
        }
        content.push(json!({ "type": "text", "text": prompt }));
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens.max(1),
            "messages": [{ "role": "user", "content": content }],
            "tools": [{
                "name": ANSWER_TOOL,
                "description": "Return the answer as structured data.",
                "input_schema": schema,
            }],
            "tool_choice": { "type": "tool", "name": ANSWER_TOOL },
        });
        // Anthropic carries the system prompt as a top-level field, not a message.
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        let mut headers = vec![
            ("content-type", "application/json".into()),
            ("anthropic-version", "2023-06-01".into()),
        ];
        match self.auth {
            AnthropicAuth::ApiKey => {
                headers.push(("x-api-key", self.api_key.clone().unwrap_or_default()))
            }
            AnthropicAuth::Bearer => headers.push((
                "authorization",
                format!("Bearer {}", self.api_key.clone().unwrap_or_default()),
            )),
        }
        Request {
            url: self.url.clone(),
            headers,
            body,
        }
    }

    fn openai_request(
        &self,
        system: &str,
        prompt: &str,
        images: &[Vec<u8>],
        schema: Value,
    ) -> Request {
        let mut content = Vec::with_capacity(images.len() + 1);
        for jpeg in images {
            content.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:image/jpeg;base64,{}", encode(jpeg)) },
            }));
        }
        content.push(json!({ "type": "text", "text": prompt }));
        let mut headers = vec![("content-type", "application/json".into())];
        if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
            headers.push(("authorization", format!("Bearer {key}")));
        }
        let mut messages = Vec::with_capacity(2);
        if !system.is_empty() {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.push(json!({ "role": "user", "content": content }));
        Request {
            url: self.url.clone(),
            headers,
            body: json!({
                "model": self.model,
                "max_tokens": self.max_tokens.max(1),
                "messages": messages,
                "tools": [{
                    "type": "function",
                    "function": {
                        "name": ANSWER_TOOL,
                        "description": "Return the answer as structured data.",
                        "parameters": schema,
                    },
                }],
                "tool_choice": {
                    "type": "function",
                    "function": { "name": ANSWER_TOOL },
                },
            }),
        }
    }

    /// The forced tool's input, from the protocol's response shape.
    fn answer(&self, body: &str) -> Result<Value, Issue> {
        let value: Value = serde_json::from_str(body).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("inference: the response was not JSON: {error}"),
            )
        })?;
        let answer = match self.backend {
            Backend::Anthropic => value
                .get("content")
                .and_then(Value::as_array)
                .and_then(|blocks| {
                    blocks.iter().find(|block| {
                        block.get("type").and_then(Value::as_str) == Some("tool_use")
                            && block.get("name").and_then(Value::as_str) == Some(ANSWER_TOOL)
                    })
                })
                .and_then(|block| block.get("input"))
                .cloned(),
            Backend::OpenAiCompatible => value
                .pointer("/choices/0/message/tool_calls")
                .and_then(Value::as_array)
                .and_then(|calls| {
                    calls.iter().find(|call| {
                        call.pointer("/function/name").and_then(Value::as_str) == Some(ANSWER_TOOL)
                    })
                })
                .and_then(|call| call.pointer("/function/arguments"))
                .and_then(|arguments| match arguments {
                    // The spec says a JSON string; some compatible gateways send the object.
                    Value::String(text) => Some(serde_json::from_str(text).map_err(|error| {
                        Issue::new(
                            IssueKind::Failed,
                            format!("inference: the answer was not JSON: {error}"),
                        )
                    })),
                    Value::Null => None,
                    value => Some(Ok(value.clone())),
                })
                .transpose()?,
        };
        answer.ok_or_else(|| {
            Issue::new(
                IssueKind::Failed,
                "inference: the model returned no structured answer",
            )
        })
    }
}

struct Request {
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Value,
}

fn encode(jpeg: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(jpeg)
}

fn clean(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// An Anthropic Messages endpoint. Accepts a host, a `/v1` API root, or the full endpoint. The
/// query is kept: a relay may put its version or key there.
fn anthropic_endpoint(base: &str) -> String {
    let base = base.trim();
    let Ok(mut url) = reqwest::Url::parse(base) else {
        // Not a URL the request could use anyway: keep the text as the caller wrote it.
        let base = base.trim_end_matches('/');
        return if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            append_path(base, "/v1/messages")
        };
    };
    let path = url.path().trim_end_matches('/');
    url.set_path(&if path.ends_with("/v1/messages") {
        path.to_owned()
    } else if path.ends_with("/v1") {
        format!("{path}/messages")
    } else {
        format!("{path}/v1/messages")
    });
    url.to_string()
}

/// An OpenAI-compatible chat-completions endpoint. Accepts an API root or the full endpoint,
/// with or without a query (Azure-style endpoints keep their `api-version` there).
fn openai_endpoint(base: &str) -> String {
    let base = base.trim();
    let Ok(mut url) = reqwest::Url::parse(base) else {
        return append_path(base, "/chat/completions");
    };
    let path = url.path().trim_end_matches('/');
    url.set_path(&if path.ends_with("/chat/completions") {
        path.to_owned()
    } else {
        format!("{path}/chat/completions")
    });
    url.to_string()
}

/// `base` with `suffix` appended to it when it does not already end with it, for text that is
/// not a URL; the request reports the invalid URL.
fn append_path(base: &str, suffix: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with(suffix) {
        base.to_owned()
    } else {
        format!("{base}{suffix}")
    }
}

fn is_loopback(url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    else {
        return false;
    };
    // `host_str` keeps the brackets of an IPv6 literal, and `IpAddr` does not parse them.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// `scheme://host[:port]`, without user info, path or query.
fn target(url: &str) -> String {
    let Ok(url) = reqwest::Url::parse(url) else {
        return "<invalid>".into();
    };
    let mut out = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        out.push_str(&format!(":{port}"));
    }
    out
}

/// `url` without its user info and query. A relay may keep a key in either, and an `Issue` or a
/// `Debug` line can reach a log or the panel.
fn redacted_url(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return "<invalid>".into();
    };
    let mut out = target(url);
    out.push_str(parsed.path());
    out
}

fn transport_issue(error: reqwest::Error) -> Issue {
    // Whether the caller set a time or the default bound fired, a timeout is a budget, not a
    // broken model.
    let timeout = error.is_timeout();
    // reqwest's Display appends the request URL, which may carry a key in its query or user
    // info; the message may reach a log or the panel.
    let error = error.without_url();
    if timeout {
        Issue::new(IssueKind::OverBudget, "inference: the time budget ran out")
    } else {
        Issue::new(IssueKind::Failed, format!("inference: {error}"))
    }
}

fn http_issue(status: u16, body: &str, url: &str, api_key: Option<&str>) -> Issue {
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.to_owned());
    // An error page may echo the key back ("invalid key sk-..."), or the request URL with its
    // query or userinfo: the panel and the logs get this message, so strip them first.
    let message = redact(&message, url, api_key);
    // Cap it whether it came from a JSON message or a page.
    let message: String = message.chars().take(200).collect();
    Issue::new(
        IssueKind::Failed,
        format!("inference: HTTP {status}: {message}"),
    )
}

/// `message` with the configured key and the endpoint's own secrets replaced. The whole request
/// URL goes first, userinfo, path and query included (any of them may carry the key); the host
/// stays for context. Long secrets go next, so one secret that contains another is removed whole
/// rather than left as a fragment.
fn redact(message: &str, url: &str, api_key: Option<&str>) -> String {
    let mut message = message.to_owned();
    if let Ok(parsed) = reqwest::Url::parse(url) {
        message = message.replace(parsed.as_str(), &target(url));
    }
    let mut secrets = url_secrets(url);
    secrets.extend(api_key.map(str::to_owned));
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in secrets {
        message = message.replace(&secret, "<redacted>");
    }
    message
}

/// Secrets an endpoint URL may carry: a token in the userinfo, or a value in its query (a relay
/// may put its key there). A value shorter than four characters is left alone: it is too likely
/// to be a version or a flag, and replacing it would only mangle the message.
fn url_secrets(url: &str) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(url) else {
        return Vec::new();
    };
    let mut secrets = Vec::new();
    for secret in [url.username(), url.password().unwrap_or_default()] {
        if secret.chars().count() >= 4 {
            secrets.push(secret.to_owned());
        }
    }
    // Both forms of a query value count: the decoded one, and the serialized one an echoed URL
    // would show (`%2F`, `+`).
    for (_, value) in url.query_pairs() {
        if value.chars().count() >= 4 {
            secrets.push(value.into_owned());
        }
    }
    if let Some(query) = url.query() {
        for pair in query.split('&') {
            if let Some((_, value)) = pair.split_once('=')
                && value.chars().count() >= 4
            {
                secrets.push(value.to_owned());
            }
        }
    }
    secrets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(backend: Backend) -> InferenceConfig {
        InferenceConfig {
            backend,
            base_url: Some("https://api.example.com/v1".into()),
            model: Some("mock-model".into()),
            api_key: Some("sk-test".into()),
            max_tokens: 512,
            ..InferenceConfig::default()
        }
    }

    #[test]
    fn anthropic_request_forces_the_answer_tool() {
        let client = Client::new(config(Backend::Anthropic)).expect("client");
        let request = client.request(
            "",
            "describe this",
            &[vec![0xFF, 0xD8]],
            json!({ "type": "object" }),
        );
        assert_eq!(request.url, "https://api.example.com/v1/messages");
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| *name == "x-api-key")
                .map(|(_, value)| value.as_str()),
            Some("sk-test")
        );
        assert_eq!(request.body["model"], "mock-model");
        assert_eq!(request.body["max_tokens"], 512);
        assert_eq!(request.body["tools"][0]["name"], ANSWER_TOOL);
        assert_eq!(
            request.body["tools"][0]["input_schema"],
            json!({ "type": "object" })
        );
        assert_eq!(request.body["tool_choice"]["name"], ANSWER_TOOL);
        let content = request.body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "image");
        assert!(content[0]["source"]["data"].as_str().unwrap().len() > 3);
        assert_eq!(content[1]["type"], "text");
    }

    #[test]
    fn a_bearer_endpoint_gets_an_authorization_header() {
        // Claude Code's gateway convention: the same key, in the header the CLI would use.
        let client = Client::new(InferenceConfig {
            auth: AnthropicAuth::Bearer,
            ..config(Backend::Anthropic)
        })
        .expect("client");
        let request = client.request("", "q", &[], json!({ "type": "object" }));
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| *name == "authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bearer sk-test")
        );
        assert!(!request.headers.iter().any(|(name, _)| *name == "x-api-key"));
    }

    #[test]
    fn openai_request_forces_the_answer_function() {
        let client = Client::new(config(Backend::OpenAiCompatible)).expect("client");
        let request = client.request("", "describe this", &[], json!({ "type": "object" }));
        assert_eq!(request.url, "https://api.example.com/v1/chat/completions");
        assert_eq!(request.body["tools"][0]["type"], "function");
        assert_eq!(
            request.body["tools"][0]["function"]["parameters"],
            json!({ "type": "object" })
        );
        assert_eq!(request.body["tool_choice"]["function"]["name"], ANSWER_TOOL);
    }

    #[test]
    fn parses_the_anthropic_tool_input() {
        let client = Client::new(config(Backend::Anthropic)).expect("client");
        let body = r#"{
            "content": [
                { "type": "text", "text": "thinking" },
                { "type": "tool_use", "name": "answer", "input": { "value": 7 } }
            ]
        }"#;
        assert_eq!(client.answer(body).unwrap(), json!({ "value": 7 }));
    }

    #[test]
    fn parses_the_openai_function_arguments() {
        let client = Client::new(config(Backend::OpenAiCompatible)).expect("client");
        let body = r#"{
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "type": "function",
                        "function": { "name": "answer", "arguments": "{\"value\":7}" }
                    }]
                }
            }]
        }"#;
        assert_eq!(client.answer(body).unwrap(), json!({ "value": 7 }));
    }

    #[test]
    fn parses_openai_function_arguments_sent_as_an_object() {
        let client = Client::new(config(Backend::OpenAiCompatible)).expect("client");
        let body = r#"{
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "type": "function",
                        "function": { "name": "answer", "arguments": { "value": 7 } }
                    }]
                }
            }]
        }"#;
        assert_eq!(client.answer(body).unwrap(), json!({ "value": 7 }));
    }

    #[test]
    fn a_response_without_the_forced_tool_is_an_issue() {
        let client = Client::new(config(Backend::OpenAiCompatible)).expect("client");
        let issue = client
            .answer(r#"{"choices":[{"message":{"content":"hello"}}]}"#)
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("no structured answer"), "{issue}");
    }

    #[test]
    fn a_bad_answer_is_an_issue() {
        let client = Client::new(config(Backend::OpenAiCompatible)).expect("client");
        let issue = client
            .answer(
                r#"{"choices":[{"message":{"tool_calls":[{"function":{"name":"answer","arguments":"{oops"}}]}}]}"#,
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("was not JSON"), "{issue}");
    }

    #[test]
    fn http_errors_use_the_api_message() {
        let issue = http_issue(401, r#"{"error":{"message":"invalid key"}}"#, "", None);
        assert_eq!(issue.kind, IssueKind::Failed);
        assert_eq!(issue.message, "inference: HTTP 401: invalid key");
    }

    #[test]
    fn an_http_error_does_not_echo_the_key_or_the_url_secret() {
        let issue = http_issue(
            401,
            r#"{"error":{"message":"invalid key sk-secret for https://relay.example/v1/messages?key=relay-secret"}}"#,
            "https://relay.example/v1/messages?key=relay-secret",
            Some("sk-secret"),
        );
        assert!(!issue.message.contains("sk-secret"), "{issue}");
        assert!(!issue.message.contains("relay-secret"), "{issue}");
        assert!(issue.message.contains("<redacted>"), "{issue}");
    }

    #[test]
    fn an_http_error_hides_userinfo_and_encoded_query_secrets() {
        let url = "https://token-secret@relay.example/v1/messages?key=sk%2Fsecret";
        let body = format!(
            r#"{{"error":{{"message":"bad {url} (key sk%2Fsecret, sk/secret, token-secret)"}}}}"#
        );
        let issue = http_issue(403, &body, url, None);
        for secret in ["token-secret", "sk%2Fsecret", "sk/secret"] {
            assert!(!issue.message.contains(secret), "{issue}");
        }
    }

    #[test]
    fn a_long_http_message_is_shortened() {
        let body = format!(r#"{{"error":{{"message":"{}"}}}}"#, "x".repeat(500));
        let issue = http_issue(500, &body, "", None);
        assert_eq!(
            issue.message.chars().count(),
            "inference: HTTP 500: ".len() + 200
        );
    }

    #[test]
    fn a_user_configured_http_endpoint_is_used_as_given() {
        // #415: the scheme is not a gate. A remote plaintext endpoint is used like any other;
        // the connection Settings shows is the connection the one-shot call uses.
        let remote = InferenceConfig {
            base_url: Some("http://api.example.com/v1".into()),
            ..config(Backend::Anthropic)
        };
        assert!(Client::new(remote).is_ok());

        let no_key = InferenceConfig {
            base_url: Some("http://api.example.com/v1?key=relay-secret".into()),
            api_key: None,
            ..config(Backend::OpenAiCompatible)
        };
        assert!(Client::new(no_key).is_ok());

        let local = InferenceConfig {
            base_url: Some("http://127.0.0.1:8080/v1".into()),
            ..config(Backend::OpenAiCompatible)
        };
        assert!(Client::new(local).is_ok());
    }

    #[test]
    fn a_key_that_is_not_a_header_value_is_an_issue() {
        let config = InferenceConfig {
            api_key: Some("sk-test\ninjected=1".into()),
            ..config(Backend::Anthropic)
        };
        let issue = Client::new(config).expect_err("refused");
        assert!(issue.message.contains("valid HTTP header value"), "{issue}");
    }

    #[test]
    fn a_redirect_is_not_followed() {
        // A loopback endpoint that answers with a redirect to another host: the call must stop at
        // the 3xx rather than carry the key and the prompt there.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = listener.local_addr().expect("the port");
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            // Read the whole request, head and body, before answering: closing while the body
            // is still in flight can give the client a transport error instead of the 302.
            let mut data = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                match std::io::Read::read(&mut stream, &mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(read) => data.extend_from_slice(&buffer[..read]),
                }
                if let Some(index) = data.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let length = String::from_utf8_lossy(&data[..header_end])
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while data.len() < header_end + length {
                match std::io::Read::read(&mut stream, &mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => data.extend_from_slice(&buffer[..read]),
                }
            }
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 302 Found\r\n\
                  Location: http://203.0.113.1/v1/chat/completions\r\n\
                  Content-Length: 0\r\n\r\n",
            );
        });
        let client = Client::new(InferenceConfig {
            backend: Backend::OpenAiCompatible,
            base_url: Some(format!("http://{addr}/v1")),
            model: Some("mock-model".into()),
            api_key: Some("sk-test".into()),
            max_tokens: 16,
            ..InferenceConfig::default()
        })
        .expect("client");
        let issue = client
            .infer_value(
                "",
                "q",
                &[],
                json!({ "type": "object" }),
                Budget::default(),
                &Cancel::default(),
            )
            .expect_err("a redirect is not followed");
        assert!(issue.message.contains("HTTP 302"), "{issue}");
    }

    #[test]
    fn an_empty_token_budget_makes_no_call() {
        let client = Client::new(config(Backend::Anthropic)).expect("client");
        let budget = Budget {
            tokens: Some(0),
            ..Budget::default()
        };
        let issue = client
            .infer_value(
                "",
                "q",
                &[],
                json!({ "type": "object" }),
                budget,
                &Cancel::default(),
            )
            .expect_err("no budget");
        assert_eq!(issue.kind, IssueKind::OverBudget);
        assert!(issue.message.contains("no token budget"), "{issue}");
    }

    #[test]
    fn endpoints_accept_a_root_or_the_full_url() {
        assert_eq!(
            anthropic_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_endpoint("https://relay/v1/messages"),
            "https://relay/v1/messages"
        );
        assert_eq!(
            openai_endpoint("https://host/v1"),
            "https://host/v1/chat/completions"
        );
        assert_eq!(
            openai_endpoint("https://host/v1/chat/completions"),
            "https://host/v1/chat/completions"
        );
    }

    #[test]
    fn endpoints_keep_a_query_string() {
        let azure = "https://res.openai.azure.com/openai/deployments/d/chat/completions\
                     ?api-version=2024-02-01";
        assert_eq!(openai_endpoint(azure), azure);
        assert_eq!(
            openai_endpoint("https://host/v1?api-version=2"),
            "https://host/v1/chat/completions?api-version=2"
        );
        assert_eq!(
            anthropic_endpoint("https://relay/v1/messages?beta=x"),
            "https://relay/v1/messages?beta=x"
        );
        assert_eq!(
            anthropic_endpoint("https://relay/v1?beta=x"),
            "https://relay/v1/messages?beta=x"
        );
    }

    #[test]
    fn loopback_endpoints_bypass_the_proxy() {
        assert!(is_loopback("http://127.0.0.1:8080/v1/chat/completions"));
        assert!(is_loopback("http://localhost:8080/v1/chat/completions"));
        assert!(is_loopback("http://[::1]:11434/v1/chat/completions"));
        assert!(!is_loopback("https://api.example.com/v1/chat/completions"));
    }

    #[test]
    fn the_api_key_is_never_in_the_debug_output() {
        let config = config(Backend::Anthropic);
        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-test"), "{debug}");
        assert!(debug.contains("<set>"), "{debug}");
    }

    #[test]
    fn a_key_in_the_url_is_not_in_debug_or_errors() {
        assert_eq!(
            redacted_url("https://user:pass@relay.example:8443/v1?key=sk-secret"),
            "https://relay.example:8443/v1"
        );
        let config = InferenceConfig {
            base_url: Some("https://user:pass@relay.example/v1?key=sk-secret".into()),
            ..config(Backend::Anthropic)
        };
        let debug = format!("{config:?}");
        assert!(
            !debug.contains("sk-secret") && !debug.contains("pass"),
            "{debug}"
        );
        let client = Client::new(config).expect("client");
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("sk-secret") && !debug.contains("pass"),
            "{debug}"
        );
        assert!(
            debug.contains("https://relay.example/v1/messages"),
            "{debug}"
        );

        // A transport error without racing another test for a released port: this listener
        // accepts the call and closes it without a response.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = listener.local_addr().expect("the port");
        std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let client = Client::new(InferenceConfig {
            backend: Backend::OpenAiCompatible,
            base_url: Some(format!("http://{addr}/v1?key=sk-secret")),
            model: Some("mock-model".into()),
            api_key: None,
            max_tokens: 16,
            ..InferenceConfig::default()
        })
        .expect("client");
        let issue = client
            .infer_value(
                "",
                "q",
                &[],
                json!({ "type": "object" }),
                Budget::default(),
                &Cancel::default(),
            )
            .expect_err("nothing listens there");
        assert!(!issue.message.contains("sk-secret"), "{issue}");
        assert!(!issue.message.contains("key="), "{issue}");
    }
}
