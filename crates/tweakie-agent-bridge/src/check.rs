//! Read-only connection checks for the Settings “Test connection” button.
//!
//! Both API providers expose a models listing (`GET /models` on OpenAI-compatible roots,
//! `GET /v1/models` on Anthropic roots). Checking it proves the URL, TLS and key work without
//! sending a question or spending tokens. The check does not save anything.

use std::time::Duration;

use serde_json::Value;

use crate::api::{AgentChoice, AnthropicProvider, ClaudeCodeEndpoint, OpenAiProvider};
use crate::backends::anthropic::DEFAULT_BASE_URL;
use crate::backends::anthropic::sse as anthropic_sse;
use crate::backends::openai::sse as openai_sse;
use crate::model::{ModelConfig, anthropic_models_endpoint, openai_models_endpoint};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Test the API provider selected by `choice` with the given (possibly unsaved) settings.
/// `stored_key` may be an entered key or one read from secret storage; the providers still fall
/// back to their development environment variables when it is `None`.
pub async fn test_connection(
    choice: AgentChoice,
    config: &ModelConfig,
    stored_key: Option<String>,
) -> Result<String, String> {
    match choice {
        AgentChoice::ClaudeCode => Err(
            "Claude Code uses its own login. Use “Re-check login” instead of testing an API."
                .into(),
        ),
        AgentChoice::ClaudeCodeApiKey => {
            let endpoint = AgentChoice::claude_code_endpoint(stored_key, config)
                .ok_or_else(|| "Add an API key before testing.".to_owned())?;
            test_claude_code_endpoint(&endpoint).await
        }
        AgentChoice::AnthropicApi => {
            let provider = AnthropicProvider::from_config(stored_key, config)
                .ok_or_else(|| "Add an Anthropic API key before testing.".to_owned())?;
            test_anthropic(&provider).await
        }
        AgentChoice::OpenAiCompatible => {
            let provider = OpenAiProvider::from_config(stored_key, config)
                .ok_or_else(|| "Enter the model id before testing.".to_owned())?;
            test_openai(&provider).await
        }
    }
}

async fn test_anthropic(provider: &AnthropicProvider) -> Result<String, String> {
    let client = client()?;
    let response = client
        .get(anthropic_models_endpoint(&provider.base_url))
        .header("x-api-key", provider.api_key.as_str())
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .map_err(|e| format!("Could not reach the endpoint: {e}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status != 200 {
        return Err(http_message(status, &body, anthropic_sse::error_message));
    }
    Ok(model_list_note(&body, &provider.model, "Anthropic API"))
}

/// Lists models with the same key header the CLI will send (`x-api-key` for Anthropic's API, a
/// bearer token for a gateway), so a pass means the CLI's requests will be accepted too.
async fn test_claude_code_endpoint(endpoint: &ClaudeCodeEndpoint) -> Result<String, String> {
    let client = client()?;
    let base = endpoint.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
    let request = client
        .get(anthropic_models_endpoint(base))
        .header("anthropic-version", "2023-06-01");
    let request = if endpoint.is_official() {
        request.header("x-api-key", endpoint.api_key.as_str())
    } else {
        request.bearer_auth(&endpoint.api_key)
    };
    let response = request
        .send()
        .await
        .map_err(|e| format!("Could not reach the endpoint: {e}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    // Anthropic's own API serves the model list, so a 404 there means a wrong path or a proxy
    // answering, not a gateway without the endpoint.
    if !endpoint.is_official()
        && let Some(note) = no_model_list(status)
    {
        return Ok(note);
    }
    if status != 200 {
        return Err(http_message(status, &body, anthropic_sse::error_message));
    }
    // Without a model the CLI picks its own default, so there is no id to look for.
    Ok(match endpoint.model.as_deref() {
        Some(model) => model_list_note(&body, model, "endpoint"),
        None => "Connected to the endpoint.".into(),
    })
}

/// Many Anthropic-compatible gateways serve only `/v1/messages` and answer the models probe
/// with 404, 405 or 501. The endpoint was reached, but the key was not checked, so say so instead
/// of failing.
fn no_model_list(status: u16) -> Option<String> {
    matches!(status, 404 | 405 | 501).then(|| {
        format!(
            "Reached the endpoint, but it has no model list (HTTP {status}), so the key was not \
             checked. Ask a question to confirm it works."
        )
    })
}

async fn test_openai(provider: &OpenAiProvider) -> Result<String, String> {
    let client = client()?;
    let mut request = client.get(openai_models_endpoint(&provider.base_url));
    if let Some(key) = provider.api_key.as_deref().filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("Could not reach the endpoint: {e}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status != 200 {
        return Err(http_message(status, &body, openai_sse::error_message));
    }
    Ok(model_list_note(
        &body,
        &provider.model,
        "OpenAI-compatible endpoint",
    ))
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| format!("Could not create an HTTP client: {e}"))
}

fn http_message(status: u16, body: &str, parse_error: fn(&str) -> Option<String>) -> String {
    let message = parse_error(body).unwrap_or_else(|| body.trim().to_owned());
    if message.is_empty() {
        format!("The endpoint answered HTTP {status}.")
    } else {
        format!("HTTP {status}: {message}")
    }
}

/// A successful listing is "connected"; when the listing includes ids, say whether the
/// configured model is among them. Some compatible gateways do not implement `/models`, so a
/// missing model is a warning, not a hard failure.
fn model_list_note(body: &str, model: &str, label: &str) -> String {
    let ids: Vec<String> = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value["data"].as_array().cloned())
        .map(|models| {
            models
                .iter()
                .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        format!("Connected to the {label}.")
    } else if ids.iter().any(|id| id == model) {
        format!("Connected — {model} is available.")
    } else {
        format!("Connected to the {label}, but it does not list {model}. Check the model id.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gateway_without_a_model_list_is_reached_not_failed() {
        for status in [404, 405, 501] {
            assert!(
                no_model_list(status).unwrap().contains("no model list"),
                "{status}"
            );
        }
        for status in [200, 401, 403, 500] {
            assert_eq!(no_model_list(status), None, "{status}");
        }
    }

    #[test]
    fn reports_the_configured_model() {
        let body = r#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#;
        assert_eq!(
            model_list_note(body, "model-b", "Test API"),
            "Connected — model-b is available."
        );
        assert!(model_list_note(body, "model-c", "Test API").contains("does not list model-c"));
    }

    #[test]
    fn a_listing_without_ids_still_connects() {
        assert_eq!(
            model_list_note("<html>ok</html>", "model-a", "Test API"),
            "Connected to the Test API."
        );
    }

    #[test]
    fn error_bodies_keep_the_api_message() {
        assert_eq!(
            http_message(
                401,
                r#"{"error":{"message":"invalid key"}}"#,
                openai_sse::error_message
            ),
            "HTTP 401: invalid key"
        );
        assert_eq!(
            http_message(502, "", openai_sse::error_message),
            "The endpoint answered HTTP 502."
        );
    }
}
