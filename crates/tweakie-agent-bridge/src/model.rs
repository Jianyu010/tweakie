//! How to reach a model: base URL, model id, and whether it accepts screenshots.
//!
//! The API key is never part of this type. It lives in the OS secret store, keyed by
//! [`crate::AgentChoice::secret_account`].

use serde::{Deserialize, Serialize};

/// Settings for an API provider. Everything is optional so the same struct serves every kind of
/// endpoint; [`crate::AgentChoice::make_provider`] decides which fields a provider needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelConfig {
    /// Base URL of the API, e.g. `https://api.anthropic.com` or `https://host/v1`.
    pub base_url: Option<String>,
    /// Model id, e.g. `claude-opus-5-5` or `deepseek-chat`.
    pub model: Option<String>,
    /// Whether the model accepts a screenshot. When false the provider sends text only.
    pub supports_images: bool,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            model: None,
            supports_images: true,
        }
    }
}

impl ModelConfig {
    pub fn base_url(&self) -> Option<&str> {
        self.base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// An Anthropic Messages endpoint. Accepts a host, a `/v1` API root, or the full endpoint.
pub(crate) fn anthropic_endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        base.to_owned()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

/// An OpenAI-compatible chat-completions endpoint. The base URL is the API root, usually ending
/// in `/v1`; the full endpoint is accepted too.
pub(crate) fn openai_chat_endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_owned()
    } else {
        format!("{base}/chat/completions")
    }
}

/// The models endpoint on the same API root, for the Settings connection test.
pub(crate) fn openai_models_endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let root = base.strip_suffix("/chat/completions").unwrap_or(base);
    format!("{root}/models")
}

/// Anthropic's Models API on the same API root, for the Settings connection test.
pub(crate) fn anthropic_models_endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let root = base
        .strip_suffix("/v1/messages")
        .or_else(|| base.strip_suffix("/messages"))
        .or_else(|| base.strip_suffix("/v1"))
        .unwrap_or(base);
    format!("{root}/v1/models")
}

/// A non-empty environment variable, trimmed. Used as a development fallback when secret
/// storage has no key.
pub(crate) fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_accepts_host_root_and_full_url() {
        let full = "https://api.anthropic.com/v1/messages";
        for base in [
            "https://api.anthropic.com",
            "https://api.anthropic.com/",
            "https://api.anthropic.com/v1",
            full,
        ] {
            assert_eq!(anthropic_endpoint(base), full);
        }
    }

    #[test]
    fn openai_endpoints_follow_the_api_root() {
        assert_eq!(
            openai_chat_endpoint("https://api.example.com/v1"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat_endpoint("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            openai_models_endpoint("https://api.example.com/v1"),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            openai_models_endpoint("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1/models"
        );
    }

    #[test]
    fn anthropic_models_endpoint_follows_the_api_root() {
        let models = "https://api.anthropic.com/v1/models";
        for base in [
            "https://api.anthropic.com",
            "https://api.anthropic.com/v1",
            "https://api.anthropic.com/v1/messages",
        ] {
            assert_eq!(anthropic_models_endpoint(base), models);
        }
    }

    #[test]
    fn empty_settings_are_none() {
        let config = ModelConfig {
            base_url: Some("  ".into()),
            model: Some(String::new()),
            supports_images: false,
        };
        assert_eq!(config.base_url(), None);
        assert_eq!(config.model(), None);
    }

    #[test]
    fn images_are_on_by_default_and_old_json_still_loads() {
        assert!(ModelConfig::default().supports_images);
        let config: ModelConfig = serde_json::from_str(r#"{"baseUrl":"https://x/v1"}"#).unwrap();
        assert_eq!(config.base_url(), Some("https://x/v1"));
        assert!(config.supports_images);
    }
}
