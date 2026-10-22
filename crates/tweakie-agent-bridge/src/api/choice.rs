use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::api::{AgentProvider, AnthropicProvider, ClaudeCodeProvider, ProxySettings};

/// Which agent the user connected. The app persists it in its settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentChoice {
    ClaudeCode,
    AnthropicApi,
}

impl AgentChoice {
    pub const ALL: [Self; 2] = [Self::ClaudeCode, Self::AnthropicApi];

    pub fn title(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude subscription (via Claude Code)",
            Self::AnthropicApi => "Anthropic API key",
        }
    }

    /// Claude Code when it's installed, else the API.
    pub fn detect() -> Self {
        if ClaudeCodeProvider::locate().is_some() {
            Self::ClaudeCode
        } else {
            Self::AnthropicApi
        }
    }

    /// A ready provider for this choice, or `None` if it isn't configured. `stored_api_key` is
    /// what secret storage holds under [`AnthropicProvider::SECRET_ACCOUNT`].
    pub fn make_provider(
        self,
        stored_api_key: Option<String>,
        system_proxy: ProxySettings,
    ) -> Option<Arc<dyn AgentProvider>> {
        match self {
            Self::ClaudeCode => ClaudeCodeProvider::locate().map(|exe| {
                Arc::new(ClaudeCodeProvider {
                    executable: exe,
                    system_proxy,
                }) as Arc<dyn AgentProvider>
            }),
            Self::AnthropicApi => AnthropicProvider::from_credentials(stored_api_key)
                .map(|p| Arc::new(p) as Arc<dyn AgentProvider>),
        }
    }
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
            serde_json::to_string(&AgentChoice::AnthropicApi).unwrap(),
            r#""anthropic-api""#
        );
    }

    #[test]
    fn api_choice_with_key_is_configured() {
        let p = AgentChoice::AnthropicApi
            .make_provider(Some("sk-test".into()), ProxySettings::default())
            .unwrap();
        assert_eq!(p.display_name(), "Claude (claude-opus-5-5)");
    }
}
