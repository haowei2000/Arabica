//! Model-provider boundary and provider API adapters.
//!
//! This crate owns provider-neutral model turns and bidirectional API wire
//! mappings. It does not execute tools or own sessions, memory, or UI concerns.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arabica_model::{
    ContentBlock, FinishReason, MessageItem, ProviderResponseState, ProviderState, ReasoningItem,
    RuntimeItem, RuntimeRequest, RuntimeResponse, RuntimeRole, RuntimeUsage, ShortMemoryEntry,
    ShortMemoryItem, ToolCallItem, ToolChoice, ToolDefinition,
};
use arabica_protocol::{ContextEntry, DisclosureLevel, RunId, SessionId};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const TRANSIENT_SEND_ATTEMPTS: usize = 3;
const TRANSIENT_RETRY_BASE_DELAY_MS: u64 = 250;

fn build_http_client(timeout_secs: u64) -> Client {
    Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(60)))
        .pool_idle_timeout(Some(Duration::from_secs(90)))
        .build()
        .unwrap_or_else(|_| Client::new())
}

/// Explicit Chat Completions experiment settings. Unsupported endpoint
/// parameters must produce an error; callers must not silently remove them.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentControls {
    pub seed: Option<i64>,
    pub temperature: serde_json::Number,
    pub top_p: serde_json::Number,
    pub thinking_enabled: bool,
    pub max_tokens: u32,
}

impl ExperimentControls {
    pub fn validate(&self) -> Result<(), ProviderError> {
        let t = self.temperature.as_f64().unwrap_or(f64::NAN);
        let p = self.top_p.as_f64().unwrap_or(f64::NAN);
        if !((0.0..=2.0).contains(&t) && 0.0 < p && p <= 1.0 && self.max_tokens > 0) {
            return Err(ProviderError::new("invalid experiment sampling controls"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelRunRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub input: String,
    pub images: Vec<arabica_model::ImageInput>,
    /// Session event history projected by Runtime. This is an ephemeral view,
    /// not a second source of truth.
    pub short_memory: Vec<ShortMemoryEntry>,
    /// Completed events from the active run, re-projected before each model
    /// step. Providers place these after the current user input.
    pub run_memory: Vec<ShortMemoryEntry>,
    /// Workspace-scoped durable context selected and disclosed by Runtime.
    pub long_memory: Vec<ContextEntry>,
    /// Provider-neutral tool definitions selected by Runtime for this turn.
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: ToolChoice,
    /// Reserved ephemeral items that are not history. CoreRuntime leaves this
    /// empty because canonical events are the only continuation source.
    pub continuation: Vec<RuntimeItem>,
    pub disclosure: DisclosureLevel,
    /// Standing instructions distinct from `continuation`'s turn-scoped
    /// control language: for example a discovered `AGENTS.md`. Rendered as
    /// one additional system message placed right after the base system
    /// prompt, before long-term memory.
    pub system_instructions: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelRunResult {
    pub final_output: Option<String>,
    /// Exact provider-neutral request compiled immediately before wire
    /// encoding. Runtime persists it beside the corresponding response.
    pub prepared_request: Option<RuntimeRequest>,
    /// Provider response decoded back into Structure's typed runtime model.
    pub response: Option<RuntimeResponse>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelProgress {
    Start,
    Message(String),
    Reasoning(String),
}

#[derive(Clone)]
pub struct ModelProgressSink(Arc<dyn Fn(ModelProgress) + Send + Sync>);

impl std::fmt::Debug for ModelProgressSink {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ModelProgressSink")
    }
}

impl ModelProgressSink {
    pub fn new(callback: impl Fn(ModelProgress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(callback))
    }

    pub fn emit(&self, progress: ModelProgress) {
        (self.0)(progress);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    message: String,
    prepared_request: Option<Box<RuntimeRequest>>,
}

impl ProviderError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            prepared_request: None,
        }
    }

    pub fn prepared_request(&self) -> Option<&RuntimeRequest> {
        self.prepared_request.as_deref()
    }

    fn with_prepared_request(mut self, request: RuntimeRequest) -> Self {
        self.prepared_request = Some(Box::new(request));
        self
    }
}

impl Display for ProviderError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}

impl Error for ProviderError {}

#[allow(async_fn_in_trait)]
pub trait ModelProvider {
    /// Stable non-secret model identifier for routing and audit metadata.
    /// Providers that cannot report a concrete identifier may return `None`.
    fn model_id(&self) -> Option<&str> {
        None
    }

    /// Stable, non-secret description of the configured model candidates.
    /// Implementations should omit credentials and endpoint values.
    fn model_registry_snapshot(&self) -> String {
        self.model_id().unwrap_or("unknown").to_owned()
    }

    fn supports_model_alias(&self, alias: &str) -> bool {
        self.model_id() == Some(alias)
    }

    async fn complete(&mut self, request: ModelRunRequest)
    -> Result<ModelRunResult, ProviderError>;

    /// Complete using a selected model alias. Single-model providers accept
    /// only their configured model identifier; model pools override this.
    async fn complete_with_model(
        &mut self,
        request: ModelRunRequest,
        model_alias: &str,
    ) -> Result<ModelRunResult, ProviderError> {
        if self.model_id() == Some(model_alias) {
            self.complete(request).await
        } else {
            Err(ProviderError::new(format!(
                "model provider does not contain selected model alias {model_alias:?}"
            )))
        }
    }

    async fn cancel(&mut self, run_id: &RunId) -> Result<bool, ProviderError>;
}

/// A named set of API providers for per-call model selection.
#[derive(Debug)]
pub struct BlendProvider {
    candidates: BTreeMap<String, ApiModelProvider>,
    default_alias: String,
    active_runs: HashMap<RunId, String>,
}

impl BlendProvider {
    /// Build a model pool whose aliases may use different API dialects,
    /// endpoints, credentials, and generation settings.
    pub fn from_configs(
        default_alias: impl Into<String>,
        candidates: impl IntoIterator<Item = (String, ApiProviderConfig)>,
    ) -> Result<Self, ProviderError> {
        let providers = candidates
            .into_iter()
            .map(|(alias, config)| ApiModelProvider::new(config).map(|provider| (alias, provider)))
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(default_alias, providers)
    }

    pub fn from_shared_config(
        base_config: ApiProviderConfig,
        default_alias: impl Into<String>,
        candidates: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, ProviderError> {
        let providers = candidates
            .into_iter()
            .map(|(alias, model_id)| {
                let mut config = base_config.clone();
                config.model = model_id;
                ApiModelProvider::new(config).map(|provider| (alias, provider))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(default_alias, providers)
    }

    pub fn new(
        default_alias: impl Into<String>,
        candidates: impl IntoIterator<Item = (String, ApiModelProvider)>,
    ) -> Result<Self, ProviderError> {
        let default_alias = default_alias.into();
        if default_alias.trim().is_empty() {
            return Err(ProviderError::new("Blend default alias must not be empty"));
        }
        let mut registry = BTreeMap::new();
        for (alias, provider) in candidates {
            if alias.trim().is_empty() {
                return Err(ProviderError::new("Blend model alias must not be empty"));
            }
            if registry.insert(alias.clone(), provider).is_some() {
                return Err(ProviderError::new(format!(
                    "duplicate Blend model alias {alias:?}"
                )));
            }
        }
        if registry.is_empty() {
            return Err(ProviderError::new("Blend requires at least one model"));
        }
        if !registry.contains_key(&default_alias) {
            return Err(ProviderError::new(format!(
                "Blend default alias {default_alias:?} is not registered"
            )));
        }
        Ok(Self {
            candidates: registry,
            default_alias,
            active_runs: HashMap::new(),
        })
    }

    pub fn aliases(&self) -> impl Iterator<Item = &str> {
        self.candidates.keys().map(String::as_str)
    }
}

impl ModelProvider for BlendProvider {
    fn model_id(&self) -> Option<&str> {
        self.candidates
            .get(&self.default_alias)
            .and_then(ModelProvider::model_id)
    }

    fn supports_model_alias(&self, alias: &str) -> bool {
        self.candidates.contains_key(alias)
    }

    fn model_registry_snapshot(&self) -> String {
        self.candidates
            .iter()
            .map(|(alias, provider)| {
                format!("{alias}={}", provider.model_id().unwrap_or("unknown"))
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        let alias = self.default_alias.clone();
        self.complete_with_model(request, &alias).await
    }

    async fn complete_with_model(
        &mut self,
        request: ModelRunRequest,
        model_alias: &str,
    ) -> Result<ModelRunResult, ProviderError> {
        let provider = self.candidates.get_mut(model_alias).ok_or_else(|| {
            ProviderError::new(format!("unknown Blend model alias {model_alias:?}"))
        })?;
        let run_id = request.run_id.clone();
        self.active_runs
            .insert(run_id.clone(), model_alias.to_owned());
        let result = provider.complete(request).await;
        self.active_runs.remove(&run_id);
        result
    }

    async fn cancel(&mut self, run_id: &RunId) -> Result<bool, ProviderError> {
        let Some(alias) = self.active_runs.remove(run_id) else {
            return Ok(false);
        };
        self.candidates
            .get_mut(&alias)
            .expect("active Blend aliases always name registered providers")
            .cancel(run_id)
            .await
    }
}

/// Provider API dialect selected at the model-provider boundary.
///
/// This identifies a wire contract, not a vendor. For example, DeepSeek and
/// many local gateways use [`ApiType::OpenAiChatCompletions`] even though the
/// provider is not OpenAI.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiType {
    OpenAiChatCompletions,
    OpenAiResponses,
    AnthropicMessages,
    GeminiGenerateContent,
    GeminiInteractions,
}

impl ApiType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "open_ai_chat_completions",
            Self::OpenAiResponses => "open_ai_responses",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GeminiGenerateContent => "gemini_generate_content",
            Self::GeminiInteractions => "gemini_interactions",
        }
    }
}

impl Display for ApiType {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(formatter)
    }
}

impl FromStr for ApiType {
    type Err = ProviderError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "open_ai_chat_completions" | "openai_chat_completions" | "chat_completions" => {
                Ok(Self::OpenAiChatCompletions)
            }
            "open_ai_responses" | "openai_responses" | "responses" => Ok(Self::OpenAiResponses),
            "anthropic_messages" => Ok(Self::AnthropicMessages),
            "gemini_generate_content" => Ok(Self::GeminiGenerateContent),
            "gemini_interactions" => Ok(Self::GeminiInteractions),
            _ => Err(ProviderError::new(format!(
                "unsupported API type {value:?}; expected one of: open_ai_chat_completions, open_ai_responses, anthropic_messages, gemini_generate_content, gemini_interactions"
            ))),
        }
    }
}

/// Metadata describing a model discovered from an upstream provider endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

impl DiscoveredModel {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display_name: None,
            created_at_unix: None,
            owned_by: None,
        }
    }

    /// Whether this model appears to be a conversational / coding / reasoning model,
    /// filtering out non-completion utility models (embeddings, tts, whisper, dall-e, moderation).
    pub fn is_chat_completion_candidate(&self) -> bool {
        is_chat_completion_candidate(&self.id)
    }
}

/// Filter heuristic for candidate conversational / completion models.
pub fn is_chat_completion_candidate(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    let excludes = [
        "embedding",
        "embed",
        "whisper",
        "tts-",
        "dall-e",
        "moderation",
        "transcription",
        "canary",
        "babbage",
        "davinci",
        "audio",
        "rerank",
        "imagen",
    ];
    !excludes.iter().any(|ex| lower.contains(ex))
}

/// Sort discovered models prioritizing chat completion candidates, followed by
/// newer creation timestamp and identifier order.
pub fn sort_discovered_models(models: &mut [DiscoveredModel]) {
    models.sort_by(|a, b| {
        let a_chat = a.is_chat_completion_candidate();
        let b_chat = b.is_chat_completion_candidate();
        match (a_chat, b_chat) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => match (b.created_at_unix, a.created_at_unix) {
                (Some(bt), Some(at)) if bt != at => bt.cmp(&at),
                _ => a.id.cmp(&b.id),
            },
        }
    });
}

/// Bidirectional codec for one provider API dialect.
///
/// A codec owns the entire request/response mapping, including messages,
/// request-level tool schemas, tool choice, tool calls, tool results, finish
/// reasons, usage, and eventually stream events.
pub trait ApiCodec {
    type WireRequest: Serialize;
    type WireResponse: DeserializeOwned;

    fn api_type(&self) -> ApiType;
    fn encode(&self, request: &RuntimeRequest) -> Result<Self::WireRequest, ProviderError>;
    fn decode(&self, response: Self::WireResponse) -> Result<RuntimeResponse, ProviderError>;
}

/// Common configuration used to construct a concrete API adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiProviderConfig {
    pub api_type: ApiType,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub max_tokens: Option<u32>,
    pub thinking_enabled: bool,
    pub reasoning_effort: Option<String>,
    /// Enables Anthropic's ephemeral cache marker on the immutable system
    /// prefix and tool definitions. Dynamic history is never cache-marked.
    pub anthropic_cache_static_prefix: bool,
    pub request_timeout_secs: u64,
    /// Optional private artifact directory for exact wire request/response
    /// bodies. Authorization headers are never written.
    pub raw_exchange_dir: Option<PathBuf>,
    /// Protected Sign in with ChatGPT profile used by an OpenAI Responses
    /// provider. When present, the access token is refreshed from this file.
    pub chatgpt_credentials: Option<PathBuf>,
}

impl ApiProviderConfig {
    pub fn new(
        api_type: ApiType,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            api_type,
            api_key: api_key.into(),
            base_url: base_url.into(),
            model: model.into(),
            max_tokens: None,
            thinking_enabled: false,
            reasoning_effort: None,
            anthropic_cache_static_prefix: false,
            request_timeout_secs: 300,
            raw_exchange_dir: None,
            chatgpt_credentials: None,
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens.max(1));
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

    pub fn with_anthropic_cache_static_prefix(mut self, enabled: bool) -> Self {
        self.anthropic_cache_static_prefix = enabled;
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

    pub fn with_chatgpt_credentials(mut self, path: impl Into<PathBuf>) -> Self {
        self.chatgpt_credentials = Some(path.into());
        self
    }

    /// Discover available models from the configured upstream provider endpoint.
    pub async fn discover_models(&self) -> Result<Vec<DiscoveredModel>, ProviderError> {
        let provider = ApiModelProvider::new(self.clone())?;
        provider.discover_models().await
    }
}

/// Unified enum dispatch over concrete provider API adapters.
///
/// Adding an API dialect requires a new typed adapter variant here. Runtime
/// and Session Management continue to exchange the same [`ModelRunRequest`]
/// and [`ModelRunResult`] values and never branch on providers.
#[derive(Debug)]
pub enum ApiModelProvider {
    OpenAiChatCompletions(OpenAiModelProvider),
    OpenAiResponses(OpenAiResponsesModelProvider),
    AnthropicMessages(AnthropicModelProvider),
    GeminiGenerateContent(GeminiGenerateContentModelProvider),
}

impl ApiModelProvider {
    pub async fn complete_with_progress(
        &mut self,
        request: ModelRunRequest,
        progress: &ModelProgressSink,
    ) -> Result<ModelRunResult, ProviderError> {
        progress.emit(ModelProgress::Start);
        match self {
            Self::OpenAiChatCompletions(adapter) => {
                adapter.complete_with_progress(request, progress).await
            }
            Self::AnthropicMessages(adapter) => {
                adapter.complete_with_progress(request, progress).await
            }
            Self::GeminiGenerateContent(adapter) => {
                adapter.complete_with_progress(request, progress).await
            }
            _ => self.complete(request).await,
        }
    }

    pub fn new(config: ApiProviderConfig) -> Result<Self, ProviderError> {
        match config.api_type {
            ApiType::OpenAiChatCompletions => Ok(Self::OpenAiChatCompletions(
                OpenAiModelProvider::new(OpenAiProviderConfig::from_api(config)?),
            )),
            ApiType::OpenAiResponses => Ok(Self::OpenAiResponses(
                OpenAiResponsesModelProvider::new(OpenAiProviderConfig::from_api(config)?),
            )),
            ApiType::AnthropicMessages => Ok(Self::AnthropicMessages(AnthropicModelProvider::new(
                AnthropicProviderConfig::new(config.api_key, config.base_url, config.model)?
                    .with_optional_max_tokens(config.max_tokens)
                    .with_cache_static_prefix(config.anthropic_cache_static_prefix)
                    .with_request_timeout_secs(config.request_timeout_secs)
                    .with_optional_raw_exchange_dir(config.raw_exchange_dir),
            ))),
            ApiType::GeminiGenerateContent => Ok(Self::GeminiGenerateContent(
                GeminiGenerateContentModelProvider::new(
                    GeminiProviderConfig::new(config.api_key, config.base_url, config.model)?
                        .with_optional_max_tokens(config.max_tokens)
                        .with_request_timeout_secs(config.request_timeout_secs)
                        .with_optional_raw_exchange_dir(config.raw_exchange_dir),
                ),
            )),
            api_type => Err(ProviderError::new(format!(
                "API adapter {api_type} is declared but not implemented"
            ))),
        }
    }

    pub const fn api_type(&self) -> ApiType {
        match self {
            Self::OpenAiChatCompletions(_) => ApiType::OpenAiChatCompletions,
            Self::OpenAiResponses(_) => ApiType::OpenAiResponses,
            Self::AnthropicMessages(_) => ApiType::AnthropicMessages,
            Self::GeminiGenerateContent(_) => ApiType::GeminiGenerateContent,
        }
    }

    pub async fn discover_models(&self) -> Result<Vec<DiscoveredModel>, ProviderError> {
        match self {
            Self::OpenAiChatCompletions(adapter) => adapter.discover_models().await,
            Self::OpenAiResponses(adapter) => adapter.discover_models().await,
            Self::AnthropicMessages(adapter) => adapter.discover_models().await,
            Self::GeminiGenerateContent(adapter) => adapter.discover_models().await,
        }
    }
}

impl ModelProvider for ApiModelProvider {
    fn model_id(&self) -> Option<&str> {
        Some(match self {
            Self::OpenAiChatCompletions(adapter) => &adapter.config().model,
            Self::OpenAiResponses(adapter) => &adapter.config.model,
            Self::AnthropicMessages(adapter) => &adapter.config.model,
            Self::GeminiGenerateContent(adapter) => &adapter.config.model,
        })
    }

    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        match self {
            Self::OpenAiChatCompletions(adapter) => adapter.complete(request).await,
            Self::OpenAiResponses(adapter) => adapter.complete(request).await,
            Self::AnthropicMessages(adapter) => adapter.complete(request).await,
            Self::GeminiGenerateContent(adapter) => adapter.complete(request).await,
        }
    }

    async fn cancel(&mut self, run_id: &RunId) -> Result<bool, ProviderError> {
        match self {
            Self::OpenAiChatCompletions(adapter) => adapter.cancel(run_id).await,
            Self::OpenAiResponses(adapter) => adapter.cancel(run_id).await,
            Self::AnthropicMessages(adapter) => adapter.cancel(run_id).await,
            Self::GeminiGenerateContent(adapter) => adapter.cancel(run_id).await,
        }
    }
}

mod openai;
pub use openai::{
    ChatGptCredentials, OpenAiChatCodec, OpenAiChatRequest, OpenAiChatResponse,
    OpenAiModelProvider, OpenAiProviderConfig, OpenAiResponsesCodec, OpenAiResponsesModelProvider,
    OpenAiResponsesRequest, default_chatgpt_models, lock_chatgpt_credentials,
};
mod request;
pub use request::compile_runtime_request;
mod anthropic;
mod gemini;
mod sse;
pub use anthropic::{AnthropicModelProvider, AnthropicProviderConfig};
#[cfg(test)]
use anthropic::{AnthropicStreamState, anthropic_request, parse_anthropic_stream_event};
pub use gemini::{GeminiGenerateContentModelProvider, GeminiProviderConfig};
#[cfg(test)]
use gemini::{
    GeminiStreamState, gemini_generate_content_request, gemini_generate_content_response,
    parse_gemini_stream_event,
};

#[derive(Serialize)]
struct RawExchangeStart {
    sequence: u64,
    run_id: String,
    started_at_unix_ms: u64,
    request_bytes: usize,
    authorization_header_recorded: bool,
}

#[derive(Serialize)]
struct RawExchangeResponse {
    status: u16,
    received_at_unix_ms: u64,
    response_bytes: usize,
}

#[derive(Serialize)]
struct RawExchangeError {
    stage: &'static str,
    message: String,
}

fn write_json_file(path: &Path, value: &impl Serialize) -> Result<(), ProviderError> {
    let encoded = serde_json::to_vec_pretty(value).map_err(|error| {
        ProviderError::new(format!(
            "raw Provider metadata serialization failed: {error}"
        ))
    })?;
    std::fs::write(path, encoded).map_err(raw_exchange_error)
}

fn raw_exchange_error(error: std::io::Error) -> ProviderError {
    ProviderError::new(format!("raw Provider exchange capture failed: {error}"))
}

fn safe_path_component(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    if sanitized.is_empty() {
        "run".to_owned()
    } else {
        sanitized
    }
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Preserve the text-only wire shape while encoding image messages as parts.
fn message_content(blocks: &[ContentBlock], api_type: ApiType) -> Result<Value, ProviderError> {
    if blocks
        .iter()
        .all(|block| matches!(block, ContentBlock::Text { .. }))
    {
        return text_content(blocks, api_type).map(Value::String);
    }
    content_parts(blocks, api_type).map(Value::Array)
}

fn content_parts(blocks: &[ContentBlock], api_type: ApiType) -> Result<Vec<Value>, ProviderError> {
    blocks.iter().map(|block| {
        match block {
            ContentBlock::Text { text } => Ok(match api_type {
                ApiType::OpenAiResponses => json!({"type":"input_text", "text":text}),
                ApiType::GeminiGenerateContent => json!({"text":text}),
                _ => json!({"type":"text", "text":text}),
            }),
            ContentBlock::InlineData { media_type, data_base64 } => {
                let image = arabica_model::ImageInput { media_type: media_type.clone(), data_base64: data_base64.clone() };
                image.validate().map_err(ProviderError::new)?;
                let url = format!("data:{media_type};base64,{data_base64}");
                match api_type {
                    ApiType::OpenAiChatCompletions => Ok(json!({"type":"image_url", "image_url":{"url":url}})),
                    ApiType::OpenAiResponses => Ok(json!({"type":"input_image", "image_url":url})),
                    ApiType::AnthropicMessages => Ok(json!({"type":"image", "source":{"type":"base64", "media_type":media_type, "data":data_base64}})),
                    ApiType::GeminiGenerateContent if media_type == "image/gif" => Err(ProviderError::new("Gemini image input does not support GIF; convert it to PNG, JPEG, or WebP")),
                    ApiType::GeminiGenerateContent => Ok(json!({"inlineData":{"mimeType":media_type, "data":data_base64}})),
                    _ => Err(ProviderError::new(format!("{api_type} cannot encode images"))),
                }
            }
            _ => Err(ProviderError::new(format!("{api_type} cannot losslessly encode this content block"))),
        }
    }).collect()
}

fn text_content(blocks: &[ContentBlock], api_type: ApiType) -> Result<String, ProviderError> {
    let mut text = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text: value } => text.push_str(value),
            _ => {
                return Err(ProviderError::new(format!(
                    "{api_type} cannot yet losslessly encode non-text content blocks"
                )));
            }
        }
    }
    Ok(text)
}

fn reject_foreign_state(
    state: Option<&arabica_model::ProviderState>,
    api_type: ApiType,
) -> Result<(), ProviderError> {
    if state.is_some() {
        return Err(ProviderError::new(format!(
            "{api_type} cannot losslessly encode provider continuation state"
        )));
    }
    Ok(())
}

/// Deterministic model provider used by smoke tests and protocol demonstrations.
#[derive(Debug, Default)]
pub struct EchoModel {
    active_runs: HashSet<RunId>,
}

impl ModelProvider for EchoModel {
    fn model_id(&self) -> Option<&str> {
        Some("echo")
    }

    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        self.active_runs.insert(request.run_id.clone());
        let output = request.input;
        self.active_runs.remove(&request.run_id);
        Ok(ModelRunResult {
            final_output: Some(output),
            prepared_request: None,
            response: None,
        })
    }

    async fn cancel(&mut self, run_id: &RunId) -> Result<bool, ProviderError> {
        Ok(self.active_runs.remove(run_id))
    }
}

#[cfg(test)]
mod tests;
