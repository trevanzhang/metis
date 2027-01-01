//! OpenAI Compatible provider configuration for yoagent 0.28.4.
//!
//! The API key is injected into memory only (never read implicitly from the
//! environment by this module, never logged). Each streaming request is
//! bounded by an explicit timeout and honours the run's cancellation token.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yoagent::StopReason;
use yoagent::provider::openai_compat::OpenAiCompatProvider;
use yoagent::provider::{
    ApiProtocol, ModelConfig, OpenAiCompat, ProviderError, StreamConfig, StreamEvent,
    StreamProvider,
};

use crate::secret::SecretString;

/// Environment variables that may carry model credentials. Stdio MCP child
/// processes never inherit these and the adapter's tracing never prints them.
pub const API_KEY_ENV_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "XAI_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "METIS_API_KEY",
];

pub fn api_key_variables() -> Vec<&'static str> {
    API_KEY_ENV_VARS.to_vec()
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderConfigError {
    #[error("base URL must not be empty")]
    EmptyBaseUrl,
    #[error("base URL must start with http:// or https://")]
    InvalidBaseUrl,
    #[error("model id must not be empty")]
    EmptyModel,
    #[error("API key must not be empty")]
    EmptyApiKey,
}

/// OpenAI Compatible provider settings.
///
/// The API key is stored in a [`SecretString`], so `Debug` output redacts it.
#[derive(Clone)]
pub struct ProviderConfig {
    base_url: String,
    model: String,
    api_key: SecretString,
    timeout: Duration,
    system_prompt: Option<String>,
    max_tokens: Option<u32>,
    compat: OpenAiCompat,
    image_input: bool,
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("base_url", &"<configured>")
            .field("model", &self.model)
            .field("api_key", &self.api_key)
            .field("timeout", &self.timeout)
            .field(
                "system_prompt",
                &self.system_prompt.as_ref().map(|_| "<configured>"),
            )
            .field("max_tokens", &self.max_tokens)
            .field("image_input", &self.image_input)
            .finish_non_exhaustive()
    }
}

impl ProviderConfig {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ProviderConfigError> {
        let base_url = base_url.into();
        let trimmed = base_url.trim();
        if trimmed.is_empty() {
            return Err(ProviderConfigError::EmptyBaseUrl);
        }
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
            return Err(ProviderConfigError::InvalidBaseUrl);
        }
        let model = model.into();
        if model.trim().is_empty() {
            return Err(ProviderConfigError::EmptyModel);
        }
        let api_key = SecretString::new(api_key);
        if api_key.expose().trim().is_empty() {
            return Err(ProviderConfigError::EmptyApiKey);
        }
        let normalized_base_url = trimmed.trim_end_matches('/').to_string();
        Ok(Self {
            base_url: normalized_base_url,
            model,
            api_key,
            timeout: Duration::from_secs(60),
            system_prompt: None,
            max_tokens: None,
            compat: OpenAiCompat::default(),
            image_input: true,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_compat(mut self, compat: OpenAiCompat) -> Self {
        self.compat = compat;
        self
    }

    /// Whether the model should receive real image content. When `false`,
    /// yoagent replaces image blocks with a short text note so text-only
    /// follow-ups never fail on historical images.
    pub fn with_image_input(mut self, image_input: bool) -> Self {
        self.image_input = image_input;
        self
    }

    pub fn image_input(&self) -> bool {
        self.image_input
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    pub fn max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    pub(crate) fn api_key_value(&self) -> &str {
        self.api_key.expose()
    }

    /// Convert into yoagent's model config. The provider name is fixed so
    /// logs/config never need to echo credentials or vendor URLs.
    pub fn to_model_config(&self) -> ModelConfig {
        let mut model_config = ModelConfig::openai_compat(
            self.base_url.clone(),
            self.model.clone(),
            "openai-compatible",
            self.compat.clone(),
        );
        if let Some(max_tokens) = self.max_tokens {
            model_config.max_tokens = max_tokens;
        }
        model_config.with_image_input(self.image_input)
    }
}

/// Wraps yoagent's OpenAI Compatible provider with a per-stream timeout and
/// explicit cancellation. yoagent 0.28.4's provider has no per-request timeout
/// setting (it relies on the HTTP client defaults), so the bound lives here.
pub struct TimeoutProvider {
    inner: OpenAiCompatProvider,
    timeout: Duration,
}

impl TimeoutProvider {
    pub fn new(provider: &ProviderConfig) -> Self {
        Self {
            inner: OpenAiCompatProvider,
            timeout: provider.timeout(),
        }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[async_trait]
impl StreamProvider for TimeoutProvider {
    fn protocol(&self) -> Option<ApiProtocol> {
        self.inner.protocol()
    }

    async fn stream(
        &self,
        config: StreamConfig,
        tx: mpsc::UnboundedSender<StreamEvent>,
        cancel: CancellationToken,
    ) -> Result<MessageResult, ProviderError> {
        let fut = self.inner.stream(config, tx, cancel.clone());
        tokio::pin!(fut);
        let cancel_wait = cancel.cancelled();
        tokio::pin!(cancel_wait);
        tokio::select! {
            biased;
            _ = &mut cancel_wait => Err(ProviderError::Cancelled),
            result = tokio::time::timeout(self.timeout, &mut fut) => match result {
                Ok(inner) => inner,
                Err(_) => Err(ProviderError::Other(format!(
                    "provider request timed out after {} ms",
                    self.timeout.as_millis()
                ))),
            },
        }
    }
}

// Local alias to keep the trait signature readable without importing
// `Message` at the top just for one return type.
type MessageResult = yoagent::Message;

/// Sanitized summary of a provider stop reason for events and logs.
pub fn stop_reason_name(reason: &StopReason) -> &'static str {
    crate::policy::stop_reason_label(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_api_key_and_base_url() {
        let cfg = ProviderConfig::new(
            "https://api.example.test/v1",
            "test-model",
            "sk-super-secret-sentinel",
        )
        .unwrap();
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("sk-super-secret-sentinel"));
        assert!(!rendered.contains("api.example.test"));
        assert!(rendered.contains("test-model"));
    }

    #[test]
    fn validation_rejects_empty_values() {
        assert_eq!(
            ProviderConfig::new("", "m", "k").unwrap_err(),
            ProviderConfigError::EmptyBaseUrl
        );
        assert_eq!(
            ProviderConfig::new("ftp://x", "m", "k").unwrap_err(),
            ProviderConfigError::InvalidBaseUrl
        );
        assert_eq!(
            ProviderConfig::new("http://127.0.0.1:1/v1", "", "k").unwrap_err(),
            ProviderConfigError::EmptyModel
        );
        assert_eq!(
            ProviderConfig::new("http://127.0.0.1:1/v1", "m", " ").unwrap_err(),
            ProviderConfigError::EmptyApiKey
        );
    }

    #[test]
    fn image_input_defaults_on_and_propagates_to_model_config() {
        let base = ProviderConfig::new("http://127.0.0.1:1/v1", "m", "k").unwrap();
        assert!(base.image_input());
        assert!(base.to_model_config().image_input);

        let text_only = base.with_image_input(false);
        assert!(!text_only.image_input());
        assert!(!text_only.to_model_config().image_input);
    }
}
