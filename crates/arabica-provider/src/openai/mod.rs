use super::*;

mod chat;
mod credentials;
mod responses;
pub use chat::{OpenAiChatCodec, OpenAiChatRequest, OpenAiChatResponse, OpenAiModelProvider};
pub use credentials::{ChatGptCredentials, lock_chatgpt_credentials};
pub use responses::{OpenAiResponsesCodec, OpenAiResponsesModelProvider, OpenAiResponsesRequest};

/// Configuration for an OpenAI-compatible Chat Completions endpoint.
///
/// Credentials are supplied by the composition host. The adapter never reads
/// process environment variables itself, which keeps configuration ownership
/// outside the model-provider boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenAiProviderConfig {
    pub experiment_controls: Option<Box<ExperimentControls>>,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub max_tokens: Option<u32>,
    pub thinking_enabled: bool,
    pub reasoning_effort: Option<String>,
    pub request_timeout_secs: u64,
    /// Optional private artifact directory for exact wire request/response
    /// bodies. Authorization headers are never written.
    pub raw_exchange_dir: Option<PathBuf>,
    chatgpt_credentials: Option<PathBuf>,
}

impl OpenAiProviderConfig {
    pub fn new(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let config = Self {
            experiment_controls: None,
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            max_tokens: None,
            thinking_enabled: false,
            reasoning_effort: None,
            request_timeout_secs: 300,
            raw_exchange_dir: None,
            chatgpt_credentials: None,
        };
        if config.api_key.trim().is_empty() {
            return Err(ProviderError::new("OpenAI API key must not be empty"));
        }
        if config.base_url.trim().is_empty() {
            return Err(ProviderError::new("OpenAI base URL must not be empty"));
        }
        if config.model.trim().is_empty() {
            return Err(ProviderError::new("OpenAI model must not be empty"));
        }
        Ok(config)
    }

    pub fn with_optional_max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens.map(|value| value.max(1));
        self
    }

    pub fn with_thinking(mut self, enabled: bool) -> Self {
        self.thinking_enabled = enabled;
        self
    }

    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self.thinking_enabled = true;
        self
    }

    pub fn with_request_timeout_secs(mut self, seconds: u64) -> Self {
        self.request_timeout_secs = seconds.max(1);
        self
    }

    pub fn with_raw_exchange_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.raw_exchange_dir = Some(directory.into());
        self
    }

    pub(super) fn from_api(config: ApiProviderConfig) -> Result<Self, ProviderError> {
        let mut provider = Self::new(config.api_key, config.base_url, config.model)?
            .with_optional_max_tokens(config.max_tokens)
            .with_thinking(config.thinking_enabled)
            .with_request_timeout_secs(config.request_timeout_secs);
        provider.raw_exchange_dir = config.raw_exchange_dir;
        if config.api_type == ApiType::OpenAiResponses {
            provider.reasoning_effort = config.reasoning_effort;
            provider.chatgpt_credentials = config.chatgpt_credentials;
        }
        Ok(provider)
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiErrorEnvelope {
    error: OpenAiErrorBody,
}

#[derive(Debug, Deserialize)]
struct OpenAiErrorBody {
    message: String,
}

fn openai_error_message(body: &str) -> Option<String> {
    serde_json::from_str::<OpenAiErrorEnvelope>(body)
        .ok()
        .map(|envelope| envelope.error.message)
}

pub fn default_chatgpt_models() -> Vec<DiscoveredModel> {
    vec![
        DiscoveredModel {
            id: "gpt-6.1-sol".to_owned(),
            display_name: Some("GPT-6.1 Sol (ChatGPT)".to_owned()),
            created_at_unix: None,
            owned_by: Some("openai".to_owned()),
        },
        DiscoveredModel {
            id: "gpt-4o".to_owned(),
            display_name: Some("GPT-4o".to_owned()),
            created_at_unix: None,
            owned_by: Some("openai".to_owned()),
        },
        DiscoveredModel {
            id: "gpt-4o-mini".to_owned(),
            display_name: Some("GPT-4o mini".to_owned()),
            created_at_unix: None,
            owned_by: Some("openai".to_owned()),
        },
        DiscoveredModel {
            id: "o1".to_owned(),
            display_name: Some("o1".to_owned()),
            created_at_unix: None,
            owned_by: Some("openai".to_owned()),
        },
        DiscoveredModel {
            id: "o3-mini".to_owned(),
            display_name: Some("o3-mini".to_owned()),
            created_at_unix: None,
            owned_by: Some("openai".to_owned()),
        },
    ]
}

fn parse_openai_models_response(
    json: &serde_json::Value,
) -> Result<Vec<DiscoveredModel>, ProviderError> {
    let items = json
        .get("data")
        .or_else(|| json.get("models"))
        .or_else(|| json.get("categories"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            ProviderError::new("OpenAI models response missing 'data' or 'models' array")
        })?;
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .get("id")
            .or_else(|| item.get("slug"))
            .or_else(|| item.get("model"))
            .and_then(serde_json::Value::as_str);
        if let Some(id) = id {
            let display_name = item
                .get("display_name")
                .or_else(|| item.get("title"))
                .or_else(|| item.get("name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            result.push(DiscoveredModel {
                id: id.to_owned(),
                display_name,
                created_at_unix: item.get("created").and_then(serde_json::Value::as_i64),
                owned_by: item
                    .get("owned_by")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            });
        }
    }
    sort_discovered_models(&mut result);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_responses_receives_chatgpt_credentials_and_reasoning_effort() {
        let config = |api| {
            ApiProviderConfig::new(api, "test", "https://example.invalid", "test")
                .with_reasoning_effort("high")
                .with_chatgpt_credentials("test.json")
        };
        let chat = OpenAiProviderConfig::from_api(config(ApiType::OpenAiChatCompletions)).unwrap();
        assert!(chat.chatgpt_credentials.is_none());
        assert!(chat.reasoning_effort.is_none());
        let responses = OpenAiProviderConfig::from_api(config(ApiType::OpenAiResponses)).unwrap();
        assert_eq!(
            responses.chatgpt_credentials.as_deref(),
            Some(Path::new("test.json"))
        );
        assert_eq!(responses.reasoning_effort.as_deref(), Some("high"));
    }
}
