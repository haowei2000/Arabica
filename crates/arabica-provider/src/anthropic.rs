use super::*;

/// Configuration for Anthropic's Messages API.  The cache flag only marks the
/// immutable system/tool prefix; it never places task state in a cache block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnthropicProviderConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub max_tokens: Option<u32>,
    pub cache_static_prefix: bool,
    pub request_timeout_secs: u64,
    pub raw_exchange_dir: Option<PathBuf>,
}

impl AnthropicProviderConfig {
    pub fn new(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let config = Self {
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            max_tokens: None,
            cache_static_prefix: false,
            request_timeout_secs: 300,
            raw_exchange_dir: None,
        };
        if config.api_key.trim().is_empty()
            || config.base_url.trim().is_empty()
            || config.model.trim().is_empty()
        {
            return Err(ProviderError::new(
                "Anthropic API key, base URL, and model must not be empty",
            ));
        }
        Ok(config)
    }
    pub fn with_optional_max_tokens(mut self, value: Option<u32>) -> Self {
        self.max_tokens = value.map(|value| value.max(1));
        self
    }
    pub fn with_cache_static_prefix(mut self, enabled: bool) -> Self {
        self.cache_static_prefix = enabled;
        self
    }
    pub fn with_request_timeout_secs(mut self, seconds: u64) -> Self {
        self.request_timeout_secs = seconds.max(1);
        self
    }
    pub(super) fn with_optional_raw_exchange_dir(mut self, directory: Option<PathBuf>) -> Self {
        self.raw_exchange_dir = directory;
        self
    }
}

#[derive(Debug)]
pub struct AnthropicModelProvider {
    client: Client,
    pub(super) config: AnthropicProviderConfig,
    active_runs: HashSet<RunId>,
    raw_exchange_sequence: u64,
}

impl AnthropicModelProvider {
    pub fn new(config: AnthropicProviderConfig) -> Self {
        let client = build_http_client(config.request_timeout_secs);
        Self {
            client,
            config,
            active_runs: HashSet::new(),
            raw_exchange_sequence: 0,
        }
    }
    fn endpoint(&self) -> String {
        if self.config.base_url.ends_with("/v1") {
            format!("{}/messages", self.config.base_url)
        } else {
            format!("{}/v1/messages", self.config.base_url)
        }
    }

    pub async fn discover_models(&self) -> Result<Vec<DiscoveredModel>, ProviderError> {
        let endpoint = if self.config.base_url.ends_with("/v1") {
            format!("{}/models", self.config.base_url)
        } else {
            format!("{}/v1/models", self.config.base_url)
        };
        let response = self
            .client
            .get(&endpoint)
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .map_err(|error| {
                ProviderError::new(format!("Anthropic models request failed: {error}"))
            })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ProviderError::new(format!(
                "Anthropic endpoint rejected models request: HTTP {status} {body}"
            )));
        }
        let json: serde_json::Value = response.json().await.map_err(|error| {
            ProviderError::new(format!(
                "invalid JSON from Anthropic models endpoint: {error}"
            ))
        })?;
        parse_anthropic_models_response(&json)
    }
    fn capture(
        &mut self,
        run_id: &RunId,
        request: &[u8],
    ) -> Result<Option<PathBuf>, ProviderError> {
        let Some(root) = self.config.raw_exchange_dir.clone() else {
            return Ok(None);
        };
        self.raw_exchange_sequence = self.raw_exchange_sequence.saturating_add(1);
        let directory = root.join(format!(
            "{:04}-{}",
            self.raw_exchange_sequence,
            safe_path_component(&run_id.to_string())
        ));
        std::fs::create_dir_all(&root).map_err(raw_exchange_error)?;
        std::fs::create_dir(&directory).map_err(raw_exchange_error)?;
        std::fs::write(directory.join("request.raw.json"), request).map_err(raw_exchange_error)?;
        write_json_file(
            &directory.join("exchange.json"),
            &RawExchangeStart {
                sequence: self.raw_exchange_sequence,
                run_id: run_id.to_string(),
                started_at_unix_ms: unix_time_ms(),
                request_bytes: request.len(),
                authorization_header_recorded: false,
            },
        )?;
        Ok(Some(directory))
    }
    fn encode(&self, request: &RuntimeRequest) -> Result<Value, ProviderError> {
        anthropic_request(
            request,
            self.config.max_tokens.unwrap_or(8_192),
            self.config.cache_static_prefix,
        )
    }
}

impl ModelProvider for AnthropicModelProvider {
    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        let run_id = request.run_id.clone();
        self.active_runs.insert(run_id.clone());
        let mut prepared = compile_runtime_request(&request, &self.config.model);
        prepared.generation.max_output_tokens = self.config.max_tokens;
        let result = async {
            let wire = self.encode(&prepared)?;
            let body = serde_json::to_vec(&wire).map_err(|error| {
                ProviderError::new(format!("Anthropic request serialization failed: {error}"))
            })?;
            let captured = self.capture(&run_id, &body)?;
            let response = self
                .client
                .post(self.endpoint())
                .header("x-api-key", &self.config.api_key)
                .header("anthropic-version", "2023-06-01")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(|error| {
                    ProviderError::new(format!("Anthropic request failed: {error}"))
                })?;
            let status = response.status();
            let bytes = response.bytes().await.map_err(|error| {
                ProviderError::new(format!("Anthropic response failed: {error}"))
            })?;
            if let Some(directory) = captured {
                std::fs::write(directory.join("response.raw"), &bytes)
                    .map_err(raw_exchange_error)?;
                write_json_file(
                    &directory.join("response.json"),
                    &RawExchangeResponse {
                        status: status.as_u16(),
                        received_at_unix_ms: unix_time_ms(),
                        response_bytes: bytes.len(),
                    },
                )?;
            }
            let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                ProviderError::new(format!("invalid Anthropic response: {error}"))
            })?;
            if !status.is_success() {
                return Err(ProviderError::new(format!(
                    "Anthropic endpoint rejected request: {}",
                    value
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                )));
            }
            let response = anthropic_response(value)?;
            let final_output = response
                .items
                .iter()
                .filter_map(|item| match item {
                    RuntimeItem::Message(message) if message.role == RuntimeRole::Assistant => {
                        Some(
                            message
                                .content
                                .iter()
                                .filter_map(|block| match block {
                                    ContentBlock::Text { text } => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<String>(),
                        )
                    }
                    _ => None,
                })
                .find(|text| !text.is_empty());
            Ok(ModelRunResult {
                final_output,
                prepared_request: Some(prepared.clone()),
                response: Some(response),
            })
        }
        .await;
        self.active_runs.remove(&run_id);
        result.map_err(|error| error.with_prepared_request(prepared))
    }
    async fn cancel(&mut self, run_id: &RunId) -> Result<bool, ProviderError> {
        Ok(self.active_runs.remove(run_id))
    }
}

impl AnthropicModelProvider {
    /// Streaming variant of [`ModelProvider::complete`]: the same request
    /// with `"stream": true`, decoded incrementally. Text and thinking
    /// deltas are emitted through `progress` as they arrive, and the
    /// accumulated blocks are assembled into exactly the response JSON
    /// [`anthropic_response`] decodes, so both paths share one decoder.
    pub async fn complete_with_progress(
        &mut self,
        request: ModelRunRequest,
        progress: &ModelProgressSink,
    ) -> Result<ModelRunResult, ProviderError> {
        let run_id = request.run_id.clone();
        self.active_runs.insert(run_id.clone());
        let mut prepared = compile_runtime_request(&request, &self.config.model);
        prepared.generation.max_output_tokens = self.config.max_tokens;
        let result = async {
            let mut wire = self.encode(&prepared)?;
            wire["stream"] = json!(true);
            let body = serde_json::to_vec(&wire).map_err(|error| {
                ProviderError::new(format!("Anthropic request serialization failed: {error}"))
            })?;
            let captured = self.capture(&run_id, &body)?;
            let mut response = self
                .client
                .post(self.endpoint())
                .header("x-api-key", &self.config.api_key)
                .header("anthropic-version", "2023-06-01")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(|error| {
                    ProviderError::new(format!("Anthropic request failed: {error}"))
                })?;
            let status = response.status();
            if !status.is_success() {
                let bytes = response.bytes().await.map_err(|error| {
                    ProviderError::new(format!("Anthropic response failed: {error}"))
                })?;
                let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                    ProviderError::new(format!("invalid Anthropic response: {error}"))
                })?;
                return Err(ProviderError::new(format!(
                    "Anthropic endpoint rejected request: {}",
                    value
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                )));
            }
            let mut state = AnthropicStreamState::default();
            let response_bytes = sse::read_events(&mut response, "Anthropic", None, |event| {
                parse_anthropic_stream_event(event, &mut state, progress)?;
                Ok(false)
            })
            .await?;
            let assembled = state.finish()?;
            if let Some(directory) = captured {
                let assembled_bytes = serde_json::to_vec(&assembled).map_err(|error| {
                    ProviderError::new(format!("Anthropic response serialization failed: {error}"))
                })?;
                std::fs::write(directory.join("response.raw"), &assembled_bytes)
                    .map_err(raw_exchange_error)?;
                write_json_file(
                    &directory.join("response.json"),
                    &RawExchangeResponse {
                        status: status.as_u16(),
                        received_at_unix_ms: unix_time_ms(),
                        response_bytes,
                    },
                )?;
            }
            let decoded = anthropic_response(assembled)?;
            let final_output = decoded
                .items
                .iter()
                .filter_map(|item| match item {
                    RuntimeItem::Message(message) if message.role == RuntimeRole::Assistant => {
                        Some(
                            message
                                .content
                                .iter()
                                .filter_map(|block| match block {
                                    ContentBlock::Text { text } => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<String>(),
                        )
                    }
                    _ => None,
                })
                .find(|text| !text.is_empty());
            Ok(ModelRunResult {
                final_output,
                prepared_request: Some(prepared.clone()),
                response: Some(decoded),
            })
        }
        .await;
        self.active_runs.remove(&run_id);
        result.map_err(|error| error.with_prepared_request(prepared))
    }
}

pub(super) fn anthropic_request(
    request: &RuntimeRequest,
    max_tokens: u32,
    cache_static_prefix: bool,
) -> Result<Value, ProviderError> {
    let mut system = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for item in &request.items {
        match item {
        RuntimeItem::Message(message) if matches!(message.role, RuntimeRole::System | RuntimeRole::Developer) => { let mut block = json!({"type":"text", "text": text_content(&message.content, ApiType::AnthropicMessages)?}); if cache_static_prefix { block["cache_control"] = json!({"type":"ephemeral"}); } system.push(block); }
        RuntimeItem::Message(message) => messages.push(json!({"role": if message.role == RuntimeRole::Assistant { "assistant" } else { "user" }, "content": message_content(&message.content, ApiType::AnthropicMessages)?})),
        RuntimeItem::ToolCall(call) => messages.push(json!({"role":"assistant", "content":[{"type":"tool_use", "id":call.call_id, "name":call.name, "input":call.arguments}]})),
        RuntimeItem::ToolResult(result) => messages.push(json!({"role":"user", "content":[{"type":"tool_result", "tool_use_id":result.call_id, "content":text_content(&result.content, ApiType::AnthropicMessages)?}]})),
        RuntimeItem::Reasoning(_) => {}
    }
    }
    let tools: Vec<Value> = request.tools.iter().map(|tool| { let mut value = json!({"name":tool.name, "description":tool.description, "input_schema":tool.input_schema}); if cache_static_prefix { value["cache_control"] = json!({"type":"ephemeral"}); } value }).collect();
    let mut value = json!({"model":request.model,"max_tokens":max_tokens,"system":system,"messages":messages,"tools":tools});
    match &request.tool_choice {
        ToolChoice::Auto => {}
        ToolChoice::None => value["tool_choice"] = json!({"type":"none"}),
        ToolChoice::Required => value["tool_choice"] = json!({"type":"any"}),
        ToolChoice::Specific { name } => value["tool_choice"] = json!({"type":"tool", "name":name}),
    }
    Ok(value)
}

fn anthropic_response(value: Value) -> Result<RuntimeResponse, ProviderError> {
    let mut items = Vec::new();
    for block in value
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => items.push(RuntimeItem::Message(MessageItem::text(
                RuntimeRole::Assistant,
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ))),
            Some("tool_use") => items.push(RuntimeItem::ToolCall(ToolCallItem {
                id: None,
                call_id: block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                name: block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
                provider_state: None,
            })),
            _ => {}
        }
    }
    let usage = value.get("usage");
    Ok(RuntimeResponse {
        items,
        finish_reason: match value.get("stop_reason").and_then(Value::as_str) {
            Some("end_turn") => Some(FinishReason::Stop),
            Some("max_tokens") => Some(FinishReason::Length),
            Some("tool_use") => Some(FinishReason::ToolCalls),
            Some(other) => Some(FinishReason::Provider {
                value: other.to_owned(),
            }),
            None => None,
        },
        usage: RuntimeUsage {
            input_tokens: usage
                .and_then(|v| v.get("input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: usage
                .and_then(|v| v.get("output_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached_input_tokens: usage
                .and_then(|v| v.get("cache_read_input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_creation_input_tokens: usage
                .and_then(|v| v.get("cache_creation_input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            reasoning_output_tokens: 0,
        },
        provider_state: None,
    })
}

/// Accumulates one Anthropic SSE stream into the non-streaming response
/// JSON shape [`anthropic_response`] decodes: content blocks are rebuilt
/// from `content_block_start` + `content_block_delta` events, usage and
/// stop reason from `message_start`/`message_delta`.
#[derive(Default)]
pub(super) struct AnthropicStreamState {
    blocks: Vec<Value>,
    stop_reason: Option<String>,
    usage: Value,
    saw_message_stop: bool,
}

impl AnthropicStreamState {
    pub(super) fn finish(self) -> Result<Value, ProviderError> {
        if !self.saw_message_stop {
            return Err(ProviderError::new(
                "Anthropic stream ended before message_stop",
            ));
        }
        let mut blocks = self.blocks;
        for block in &mut blocks {
            // tool_use blocks arrive as accumulated JSON fragments.
            if block.get("type").and_then(Value::as_str) == Some("tool_use")
                && let Some(partial) = block.get("__partial_json").and_then(Value::as_str)
            {
                let input: Value = if partial.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(partial).map_err(|error| {
                        ProviderError::new(format!("invalid Anthropic tool_use input: {error}"))
                    })?
                };
                block["input"] = input;
            }
            block
                .as_object_mut()
                .expect("streamed blocks are objects")
                .remove("__partial_json");
        }
        Ok(json!({
            "content": blocks,
            "stop_reason": self.stop_reason,
            "usage": self.usage,
        }))
    }
}

/// Feeds one SSE event into the stream state, emitting progress for text
/// and thinking deltas. Returns when the event ends the stream
/// (`message_stop`), mirroring [`parse_chat_stream_event`]'s contract.
pub(super) fn parse_anthropic_stream_event(
    event: &[u8],
    state: &mut AnthropicStreamState,
    progress: &ModelProgressSink,
) -> Result<(), ProviderError> {
    let event = std::str::from_utf8(event)
        .map_err(|error| ProviderError::new(format!("Anthropic stream is not UTF-8: {error}")))?;
    let data = event
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return Ok(());
    }
    let value: Value = serde_json::from_str(&data)
        .map_err(|error| ProviderError::new(format!("invalid Anthropic stream event: {error}")))?;
    match value.get("type").and_then(Value::as_str) {
        Some("message_start") => {
            state.usage = value
                .pointer("/message/usage")
                .cloned()
                .filter(|usage| usage.is_object())
                .unwrap_or_else(|| json!({}));
        }
        Some("content_block_start") => {
            let index = value
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| ProviderError::new("Anthropic stream block has no index"))?
                as usize;
            let block = value
                .get("content_block")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            state.grow_to(index)?;
            state.blocks[index] = block;
        }
        Some("content_block_delta") => {
            let index = value
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| ProviderError::new("Anthropic stream delta has no index"))?
                as usize;
            let delta = value.get("delta").cloned().unwrap_or_else(|| json!({}));
            state.grow_to(index)?;
            let block = &mut state.blocks[index];
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    let text = delta
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    block["text"] = json!(format!(
                        "{}{text}",
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ));
                    if !text.is_empty() {
                        progress.emit(ModelProgress::Message(text.to_owned()));
                    }
                }
                Some("thinking_delta") => {
                    let text = delta
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    block["thinking"] = json!(format!(
                        "{}{text}",
                        block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ));
                    if !text.is_empty() {
                        progress.emit(ModelProgress::Reasoning(text.to_owned()));
                    }
                }
                Some("input_json_delta") => {
                    let partial = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    block["__partial_json"] = json!(format!(
                        "{}{partial}",
                        block
                            .get("__partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ));
                }
                _ => {}
            }
        }
        Some("message_delta") => {
            if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                state.stop_reason = Some(reason.to_owned());
            }
            if let Some(output) = value.pointer("/usage/output_tokens") {
                state.usage["output_tokens"] = output.clone();
            }
        }
        Some("message_stop") => {
            state.saw_message_stop = true;
        }
        Some("error") => {
            return Err(ProviderError::new(format!(
                "Anthropic stream failed: {}",
                value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            )));
        }
        // ping and unknown event types carry no content.
        _ => {}
    }
    Ok(())
}

impl AnthropicStreamState {
    fn grow_to(&mut self, index: usize) -> Result<(), ProviderError> {
        if index >= self.blocks.len() {
            if index > self.blocks.len() {
                return Err(ProviderError::new(
                    "Anthropic stream blocks arrived out of order",
                ));
            }
            self.blocks.push(json!({}));
        }
        Ok(())
    }
}

fn parse_anthropic_models_response(
    json: &serde_json::Value,
) -> Result<Vec<DiscoveredModel>, ProviderError> {
    let items = json
        .get("data")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| ProviderError::new("Anthropic models response missing 'data' array"))?;
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        if let Some(id) = item.get("id").and_then(serde_json::Value::as_str) {
            result.push(DiscoveredModel {
                id: id.to_owned(),
                display_name: item
                    .get("display_name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                created_at_unix: None,
                owned_by: Some("anthropic".to_owned()),
            });
        }
    }
    sort_discovered_models(&mut result);
    Ok(result)
}
