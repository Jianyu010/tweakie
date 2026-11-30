use std::sync::Arc;

use contracts::{Issue, IssueKind};
use serde::{Deserialize, Serialize};

use crate::api::{
    AgentProvider, AnthropicProvider, ClaudeCodeEndpoint, ClaudeCodeProvider, OpenAiProvider,
    ProxySettings,
};
use crate::model::{ModelConfig, env_value};

/// Which agent the user connected. The app persists it in its settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentChoice {
    ClaudeCode,
    /// Claude Code with a base URL and API key from Settings instead of its own login.
    ClaudeCodeApiKey,
    AnthropicApi,
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
}

impl AgentChoice {
    pub const ALL: [Self; 4] = [
        Self::ClaudeCode,
        Self::ClaudeCodeApiKey,
        Self::AnthropicApi,
        Self::OpenAiCompatible,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude subscription (via Claude Code)",
            Self::ClaudeCodeApiKey => "Claude Code with an API key",
            Self::AnthropicApi => "Anthropic API",
            Self::OpenAiCompatible => "OpenAI-compatible API",
        }
    }

    /// Claude Code when it's installed; otherwise an API that the environment already points at,
    /// else the Anthropic API.
    pub fn detect() -> Self {
        if ClaudeCodeProvider::locate().is_some() {
            Self::ClaudeCode
        } else if env_value("OPENAI_BASE_URL").is_some() || env_value("OPENAI_API_KEY").is_some() {
            Self::OpenAiCompatible
        } else {
            Self::AnthropicApi
        }
    }

    /// Secret-storage account this choice's API key is kept under. `None` for Claude Code, which
    /// uses its own login.
    pub fn secret_account(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => None,
            Self::ClaudeCodeApiKey => Some(ClaudeCodeEndpoint::SECRET_ACCOUNT),
            Self::AnthropicApi => Some(AnthropicProvider::SECRET_ACCOUNT),
            Self::OpenAiCompatible => Some(OpenAiProvider::SECRET_ACCOUNT),
        }
    }

    /// A ready provider for this choice, or the reason it is not configured. `stored_api_key` is
    /// what secret storage holds under [`Self::secret_account`]; `config` is the shared model
    /// settings (base URL, model id, image support). The reason names what to fix, so a page
    /// that only knows "no provider" can say more than "choose one".
    pub fn make_provider(
        self,
        stored_api_key: Option<String>,
        config: &ModelConfig,
        system_proxy: ProxySettings,
    ) -> Result<Arc<dyn AgentProvider>, Issue> {
        let missing_cli = || {
            Issue::new(
                IssueKind::Unsupported,
                "the Claude Code CLI was not found. Install it, or choose another agent in Settings.",
            )
        };
        match self {
            Self::ClaudeCode => {
                let executable = ClaudeCodeProvider::locate().ok_or_else(missing_cli)?;
                Ok(Arc::new(ClaudeCodeProvider {
                    executable,
                    system_proxy,
                    endpoint: None,
                }))
            }
            Self::ClaudeCodeApiKey => {
                let endpoint = Self::claude_code_endpoint(stored_api_key, config).ok_or_else(|| {
                    Issue::new(
                        IssueKind::Unsupported,
                        "this agent needs a saved Claude Code API key. Save one on the Model page.",
                    )
                })?;
                let executable = ClaudeCodeProvider::locate().ok_or_else(missing_cli)?;
                Ok(Arc::new(ClaudeCodeProvider {
                    executable,
                    system_proxy,
                    endpoint: Some(endpoint),
                }))
            }
            Self::AnthropicApi => AnthropicProvider::from_config(stored_api_key, config)
                .map(|p| Arc::new(p) as Arc<dyn AgentProvider>)
                .ok_or_else(|| {
                    Issue::new(
                        IssueKind::Unsupported,
                        "this agent needs an API key. Save one on the Model page, or set \
                         ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN before launching.",
                    )
                }),
            Self::OpenAiCompatible => OpenAiProvider::from_config(stored_api_key, config)
                .map(|p| Arc::new(p) as Arc<dyn AgentProvider>)
                .ok_or_else(|| {
                    Issue::new(
                        IssueKind::Unsupported,
                        "this agent needs a model id. Set one on the Model page.",
                    )
                }),
        }
    }

    /// The endpoint for [`Self::ClaudeCodeApiKey`]: the saved key is required (no environment
    /// fallback, the CLI would read that itself), the base URL and model are optional.
    pub fn claude_code_endpoint(
        stored_api_key: Option<String>,
        config: &ModelConfig,
    ) -> Option<ClaudeCodeEndpoint> {
        let api_key = stored_api_key.filter(|k| !k.trim().is_empty())?;
        Some(ClaudeCodeEndpoint {
            base_url: config.base_url().map(claude_code_base_url),
            api_key: api_key.trim().to_owned(),
            model: config.model().map(str::to_owned),
        })
    }
}

/// The API root Claude Code expects in `ANTHROPIC_BASE_URL`: the CLI appends `/v1/messages`
/// itself, so a trailing slash, `/v1` or full Messages endpoint (as other choices accept, and the
/// shared Base URL field may still hold) is cut back to the root.
fn claude_code_base_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix("/messages").unwrap_or(url);
    url.strip_suffix("/v1").unwrap_or(url).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_like_the_swift_raw_values() {
        assert_eq!(
            serde_json::to_string(&AgentChoice::ClaudeCode).unwrap(),
            r#""claude-code""#
        );
        assert_eq!(
            serde_json::to_string(&AgentChoice::ClaudeCodeApiKey).unwrap(),
            r#""claude-code-api-key""#
        );
        assert_eq!(
            serde_json::to_string(&AgentChoice::AnthropicApi).unwrap(),
            r#""anthropic-api""#
        );
        assert_eq!(
            serde_json::to_string(&AgentChoice::OpenAiCompatible).unwrap(),
            r#""openai-compatible""#
        );
    }

    #[test]
    fn api_choice_with_key_is_configured() {
        let p = AgentChoice::AnthropicApi
            .make_provider(
                Some("sk-test".into()),
                &ModelConfig::default(),
                ProxySettings::default(),
            )
            .unwrap();
        assert_eq!(p.display_name(), "Claude (claude-opus-5-5)");
    }

    #[test]
    fn openai_choice_needs_base_url_and_model() {
        let config = ModelConfig {
            base_url: Some("https://api.example.com/v1".into()),
            model: Some("deepseek-chat".into()),
            supports_images: false,
        };
        let p = AgentChoice::OpenAiCompatible
            .make_provider(Some("sk-test".into()), &config, ProxySettings::default())
            .unwrap();
        assert_eq!(p.display_name(), "OpenAI-compatible (deepseek-chat)");
        assert_eq!(
            AgentChoice::OpenAiCompatible.secret_account(),
            Some("openai-api-key")
        );
        assert_eq!(AgentChoice::ClaudeCode.secret_account(), None);
    }

    #[test]
    fn claude_code_api_key_choice_needs_a_saved_key() {
        let config = ModelConfig {
            base_url: Some(" https://gw.example/api ".into()),
            model: Some("glm-5".into()),
            supports_images: true,
        };
        assert_eq!(AgentChoice::claude_code_endpoint(None, &config), None);
        assert_eq!(
            AgentChoice::claude_code_endpoint(Some("  ".into()), &config),
            None
        );
        let endpoint = AgentChoice::claude_code_endpoint(Some(" sk ".into()), &config).unwrap();
        assert_eq!(endpoint.base_url.as_deref(), Some("https://gw.example/api"));
        assert_eq!(endpoint.api_key, "sk");
        assert_eq!(endpoint.model.as_deref(), Some("glm-5"));
        assert_eq!(
            AgentChoice::ClaudeCodeApiKey.secret_account(),
            Some("claude-code-api-key")
        );
    }

    #[test]
    fn claude_code_base_url_is_the_api_root() {
        for url in [
            "https://gw.example/api",
            "https://gw.example/api/",
            "https://gw.example/api/v1",
            "https://gw.example/api/v1/",
            "https://gw.example/api/v1/messages",
        ] {
            assert_eq!(claude_code_base_url(url), "https://gw.example/api", "{url}");
        }
    }

    #[test]
    fn openai_choice_is_unconfigured_without_a_model() {
        let config = ModelConfig {
            base_url: Some("https://api.example.com/v1".into()),
            model: None,
            ..ModelConfig::default()
        };
        let Err(issue) = AgentChoice::OpenAiCompatible.make_provider(
            Some("k".into()),
            &config,
            ProxySettings::default(),
        ) else {
            panic!("a model is required");
        };
        assert!(issue.message.contains("model id"), "{}", issue.message);
    }

    /// The Proactive page reads this reason when no provider could be built, so it must name the
    /// field to fix rather than only "choose an agent".
    #[test]
    fn a_missing_key_is_reported_as_a_reason() {
        let Err(issue) = AgentChoice::ClaudeCodeApiKey.make_provider(
            None,
            &ModelConfig::default(),
            ProxySettings::default(),
        ) else {
            panic!("a saved key is required");
        };
        assert!(issue.message.contains("API key"), "{}", issue.message);
    }
}
