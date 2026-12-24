use super::*;
mod stream;
use stream::{OpenAiChatStreamState, parse_chat_stream_event};

/// OpenAI-compatible adapter for Structure's provider-neutral ModelRunRequest.
///
/// Short memory keeps its original conversation roles. Long memory is mapped
/// to a clearly delimited, data-only system context so retrieved content does
/// not silently become an instruction. The current input remains the final
/// user message.
#[derive(Debug)]
pub struct OpenAiModelProvider {
    client: Client,
    config: OpenAiProviderConfig,
    active_runs: HashSet<RunId>,
    raw_exchange_sequence: u64,
}

impl OpenAiModelProvider {
    pub async fn complete_with_progress(
        &mut self,
        request: ModelRunRequest,
        progress: &ModelProgressSink,
    ) -> Result<ModelRunResult, ProviderError> {
        let run_id = request.run_id.clone();
        self.active_runs.insert(run_id.clone());
        let mut prepared_request = compile_runtime_request(&request, &self.config.model);
        prepared_request.generation.max_output_tokens = self.config.max_tokens;
        prepared_request.generation.thinking_enabled = self.config.thinking_enabled;
        let mut stream_unsupported = false;
        let result = async {
            let mut wire = self.map_prepared_request(&prepared_request)?;
            wire.stream = true;
            let request_body = serde_json::to_vec(&wire).map_err(|error| {
                ProviderError::new(format!("OpenAI request serialization failed: {error}"))
            })?;
            let raw_exchange = self.begin_raw_exchange(&run_id, &request_body)?;
            let mut response = self
                .client
                .post(self.endpoint())
                .bearer_auth(&self.config.api_key)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(request_body)
                .send()
                .await
                .map_err(|error| ProviderError::new(format!("OpenAI request failed: {error}")))?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.map_err(|error| {
                    ProviderError::new(format!("OpenAI response failed: {error}"))
                })?;
                let detail =
                    openai_error_message(&body).unwrap_or_else(|| format!("HTTP {status}"));
                stream_unsupported = (status == reqwest::StatusCode::BAD_REQUEST
                    || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY)
                    && detail.to_ascii_lowercase().contains("stream");
                return Err(ProviderError::new(format!(
                    "OpenAI endpoint rejected request: {detail}"
                )));
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let mut raw = Vec::new();
            let wire_response = if content_type.contains("text/event-stream") {
                let mut state = OpenAiChatStreamState::default();
                let capture = raw_exchange.as_ref().map(|_| &mut raw);
                sse::read_events(&mut response, "OpenAI", capture, |event| {
                    parse_chat_stream_event(event, &mut state, progress)
                })
                .await?;
                state.finish()?
            } else {
                raw.extend_from_slice(&response.bytes().await.map_err(|error| {
                    ProviderError::new(format!("OpenAI response failed: {error}"))
                })?);
                serde_json::from_slice(&raw).map_err(|error| {
                    ProviderError::new(format!("invalid OpenAI response: {error}"))
                })?
            };
            if let Some(directory) = &raw_exchange {
                std::fs::write(directory.join("response.raw"), &raw).map_err(raw_exchange_error)?;
                write_json_file(
                    &directory.join("response.json"),
                    &RawExchangeResponse {
                        status: status.as_u16(),
                        received_at_unix_ms: unix_time_ms(),
                        response_bytes: raw.len(),
                    },
                )?;
            }
            let decoded = OpenAiChatCodec.decode(wire_response)?;
            let content = decoded
                .items
                .iter()
                .filter_map(|item| match item {
                    RuntimeItem::Message(message) if message.role == RuntimeRole::Assistant => {
                        Some(text_content(
                            &message.content,
                            ApiType::OpenAiChatCompletions,
                        ))
                    }
                    _ => None,
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("");
            Ok(ModelRunResult {
                final_output: (!content.is_empty()).then_some(content),
                prepared_request: Some(prepared_request.clone()),
                response: Some(decoded),
            })
        }
        .await;
        self.active_runs.remove(&run_id);
        if stream_unsupported {
            return self.complete(request).await;
        }
        result.map_err(|error: ProviderError| error.with_prepared_request(prepared_request))
    }

    /// Exact bytes that complete() will send, excluding authorization headers.
    pub fn experiment_request_bytes(
        &self,
        request: &ModelRunRequest,
    ) -> Result<Vec<u8>, ProviderError> {
        let mut prepared = compile_runtime_request(request, &self.config.model);
        prepared.generation.max_output_tokens = self.config.max_tokens;
        prepared.generation.thinking_enabled = self.config.thinking_enabled;
        serde_json::to_vec(&self.map_prepared_request(&prepared)?)
            .map_err(|e| ProviderError::new(e.to_string()))
    }
    pub fn new(config: OpenAiProviderConfig) -> Self {
        let client = build_http_client(config.request_timeout_secs);
        Self::with_client(config, client)
    }

    pub fn with_client(config: OpenAiProviderConfig, client: Client) -> Self {
        Self {
            client,
            config,
            active_runs: HashSet::new(),
            raw_exchange_sequence: 0,
        }
    }

    pub fn config(&self) -> &OpenAiProviderConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.config.base_url)
    }

    pub async fn discover_models(&self) -> Result<Vec<DiscoveredModel>, ProviderError> {
        let endpoint = format!("{}/models", self.config.base_url);
        let response = self
            .client
            .get(&endpoint)
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|error| {
                ProviderError::new(format!("OpenAI models request failed: {error}"))
            })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let detail = openai_error_message(&body).unwrap_or_else(|| format!("HTTP {status}"));
            return Err(ProviderError::new(format!(
                "OpenAI endpoint rejected models request: {detail}"
            )));
        }
        let json: serde_json::Value = response.json().await.map_err(|error| {
            ProviderError::new(format!("invalid JSON from models endpoint: {error}"))
        })?;
        parse_openai_models_response(&json)
    }

    #[cfg(test)]
    fn map_request(&self, request: &ModelRunRequest) -> Result<OpenAiChatRequest, ProviderError> {
        let mut prepared = compile_runtime_request(request, &self.config.model);
        prepared.generation.max_output_tokens = self.config.max_tokens;
        prepared.generation.thinking_enabled = self.config.thinking_enabled;
        self.map_prepared_request(&prepared)
    }

    fn map_prepared_request(
        &self,
        request: &RuntimeRequest,
    ) -> Result<OpenAiChatRequest, ProviderError> {
        let mut wire = OpenAiChatCodec.encode(request)?;
        wire.max_tokens = self.config.max_tokens;
        wire.thinking = self
            .config
            .thinking_enabled
            .then_some(OpenAiThinking { kind: "enabled" });
        if let Some(controls) = &self.config.experiment_controls {
            controls.validate()?;
            wire.seed = controls.seed;
            wire.temperature = Some(controls.temperature.clone());
            wire.top_p = Some(controls.top_p.clone());
            wire.max_tokens = Some(controls.max_tokens);
            wire.thinking = Some(OpenAiThinking {
                kind: if controls.thinking_enabled {
                    "enabled"
                } else {
                    "disabled"
                },
            });
        }
        Ok(wire)
    }

    fn begin_raw_exchange(
        &mut self,
        run_id: &RunId,
        request_body: &[u8],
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
        std::fs::write(directory.join("request.raw.json"), request_body)
            .map_err(raw_exchange_error)?;
        write_json_file(
            &directory.join("exchange.json"),
            &RawExchangeStart {
                sequence: self.raw_exchange_sequence,
                run_id: run_id.to_string(),
                started_at_unix_ms: unix_time_ms(),
                request_bytes: request_body.len(),
                authorization_header_recorded: false,
            },
        )?;
        Ok(Some(directory))
    }
}

impl ModelProvider for OpenAiModelProvider {
    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        let run_id = request.run_id.clone();
        self.active_runs.insert(run_id.clone());
        let mut prepared_request = compile_runtime_request(&request, &self.config.model);
        prepared_request.generation.max_output_tokens = self.config.max_tokens;
        prepared_request.generation.thinking_enabled = self.config.thinking_enabled;
        let result = async {
            let wire_request = self.map_prepared_request(&prepared_request)?;
            let request_body = serde_json::to_vec(&wire_request).map_err(|error| {
                ProviderError::new(format!("OpenAI request serialization failed: {error}"))
            })?;
            let raw_exchange = self.begin_raw_exchange(&run_id, &request_body)?;
            let mut transient_errors = Vec::new();
            let mut response = None;
            let attempts = if self.config.experiment_controls.is_some() {
                1
            } else {
                TRANSIENT_SEND_ATTEMPTS
            };
            for attempt in 1..=attempts {
                match self
                    .client
                    .post(self.endpoint())
                    .bearer_auth(&self.config.api_key)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(request_body.clone())
                    .send()
                    .await
                {
                    Ok(value) => {
                        response = Some(value);
                        break;
                    }
                    Err(error)
                        if attempt < attempts && (error.is_connect() || error.is_timeout()) =>
                    {
                        transient_errors.push(RawExchangeError {
                            stage: "send_retry",
                            message: error.to_string(),
                        });
                        tokio::time::sleep(Duration::from_millis(
                            TRANSIENT_RETRY_BASE_DELAY_MS.saturating_mul(attempt as u64),
                        ))
                        .await;
                    }
                    Err(error) => {
                        if let Some(directory) = &raw_exchange {
                            if !transient_errors.is_empty() {
                                write_json_file(
                                    &directory.join("retries.json"),
                                    &transient_errors,
                                )?;
                            }
                            write_json_file(
                                &directory.join("error.json"),
                                &RawExchangeError {
                                    stage: "send",
                                    message: error.to_string(),
                                },
                            )?;
                        }
                        return Err(ProviderError::new(format!(
                            "OpenAI request failed: {error}"
                        )));
                    }
                }
            }
            if let Some(directory) = &raw_exchange
                && !transient_errors.is_empty()
            {
                write_json_file(&directory.join("retries.json"), &transient_errors)?;
            }
            let response = match response {
                Some(response) => response,
                None => {
                    if let Some(directory) = &raw_exchange {
                        write_json_file(
                            &directory.join("error.json"),
                            &RawExchangeError {
                                stage: "send",
                                message: "transient retry loop ended without a response".to_owned(),
                            },
                        )?;
                    }
                    return Err(ProviderError::new(
                        "OpenAI request failed after transient retries",
                    ));
                }
            };
            let status = response.status();
            let body = match response.bytes().await {
                Ok(body) => body,
                Err(error) => {
                    if let Some(directory) = &raw_exchange {
                        write_json_file(
                            &directory.join("error.json"),
                            &RawExchangeError {
                                stage: "receive",
                                message: error.to_string(),
                            },
                        )?;
                    }
                    return Err(ProviderError::new(format!(
                        "OpenAI response failed: {error}"
                    )));
                }
            };
            if let Some(directory) = &raw_exchange {
                std::fs::write(directory.join("response.raw"), &body)
                    .map_err(raw_exchange_error)?;
                write_json_file(
                    &directory.join("response.json"),
                    &RawExchangeResponse {
                        status: status.as_u16(),
                        received_at_unix_ms: unix_time_ms(),
                        response_bytes: body.len(),
                    },
                )?;
            }
            let body = std::str::from_utf8(&body).map_err(|error| {
                ProviderError::new(format!("OpenAI response was not UTF-8 JSON: {error}"))
            })?;
            if !status.is_success() {
                let detail = openai_error_message(body).unwrap_or_else(|| format!("HTTP {status}"));
                return Err(ProviderError::new(format!(
                    "OpenAI endpoint rejected request: {detail}"
                )));
            }
            let response: OpenAiChatResponse = serde_json::from_str(body)
                .map_err(|error| ProviderError::new(format!("invalid OpenAI response: {error}")))?;
            let response = OpenAiChatCodec.decode(response)?;
            let content = response
                .items
                .iter()
                .filter_map(|item| match item {
                    RuntimeItem::Message(message) if message.role == RuntimeRole::Assistant => {
                        Some(message.content.iter().filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        }))
                    }
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>()
                .join("");
            Ok(ModelRunResult {
                final_output: (!content.is_empty()).then_some(content),
                prepared_request: Some(prepared_request.clone()),
                response: Some(response),
            })
        }
        .await;
        self.active_runs.remove(&run_id);
        result.map_err(|error| error.with_prepared_request(prepared_request))
    }

    async fn cancel(&mut self, run_id: &RunId) -> Result<bool, ProviderError> {
        // The current ModelProvider trait awaits a run while mutably
        // borrowing the adapter, so concurrent HTTP cancellation belongs to
        // the planned background-dispatch/event-sink revision.
        Ok(self.active_runs.remove(run_id))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiChatCodec;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenAiChatRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<serde_json::Number>,
    model: String,
    messages: Vec<OpenAiMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAiTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<OpenAiToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<OpenAiThinking>,
    #[serde(default, skip_serializing_if = "is_false")]
    stream: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct OpenAiThinking {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct OpenAiMessage {
    role: OpenAiRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<OpenAiToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum OpenAiRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct OpenAiToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: OpenAiToolKind,
    function: OpenAiFunctionCall,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum OpenAiToolKind {
    Function,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct OpenAiFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct OpenAiTool {
    #[serde(rename = "type")]
    kind: OpenAiToolKind,
    function: OpenAiFunctionDefinition,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct OpenAiFunctionDefinition {
    name: String,
    description: String,
    parameters: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum OpenAiToolChoice {
    Mode(OpenAiToolChoiceMode),
    Specific(OpenAiSpecificToolChoice),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum OpenAiToolChoiceMode {
    Auto,
    None,
    Required,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct OpenAiSpecificToolChoice {
    #[serde(rename = "type")]
    kind: OpenAiToolKind,
    function: OpenAiSpecificFunction,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct OpenAiSpecificFunction {
    name: String,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiChatResponse {
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<OpenAiCompletionTokensDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiPromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiCompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

impl ApiCodec for OpenAiChatCodec {
    type WireRequest = OpenAiChatRequest;
    type WireResponse = OpenAiChatResponse;

    fn api_type(&self) -> ApiType {
        ApiType::OpenAiChatCompletions
    }

    fn encode(&self, request: &RuntimeRequest) -> Result<Self::WireRequest, ProviderError> {
        let mut messages = Vec::new();
        for item in &request.items {
            match item {
                RuntimeItem::Message(message) => messages.push(OpenAiMessage {
                    role: match message.role {
                        RuntimeRole::System => OpenAiRole::System,
                        RuntimeRole::Developer => OpenAiRole::Developer,
                        RuntimeRole::User => OpenAiRole::User,
                        RuntimeRole::Assistant => OpenAiRole::Assistant,
                    },
                    content: Some(message_content(&message.content, self.api_type())?),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                }),
                RuntimeItem::ToolCall(call) => {
                    reject_foreign_state(call.provider_state.as_ref(), self.api_type())?;
                    let wire_call = OpenAiToolCall {
                        id: call.call_id.clone(),
                        kind: OpenAiToolKind::Function,
                        function: OpenAiFunctionCall {
                            name: call.name.clone(),
                            arguments: serde_json::to_string(&call.arguments).map_err(|error| {
                                ProviderError::new(format!(
                                    "tool arguments cannot serialize: {error}"
                                ))
                            })?,
                        },
                    };
                    if let Some(message) = messages.last_mut().filter(|message| {
                        message.role == OpenAiRole::Assistant && message.content.is_none()
                    }) {
                        message.tool_calls.push(wire_call);
                    } else {
                        messages.push(OpenAiMessage {
                            role: OpenAiRole::Assistant,
                            content: None,
                            reasoning_content: None,
                            tool_calls: vec![wire_call],
                            tool_call_id: None,
                        });
                    }
                }
                RuntimeItem::ToolResult(result) => messages.push(OpenAiMessage {
                    role: OpenAiRole::Tool,
                    content: Some(Value::String(text_content(
                        &result.content,
                        self.api_type(),
                    )?)),
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                    tool_call_id: Some(result.call_id.clone()),
                }),
                RuntimeItem::Reasoning(reasoning) => {
                    let Some(ProviderState::OpenAiChatCompletions { reasoning_content }) =
                        reasoning.provider_state.as_ref()
                    else {
                        return Err(ProviderError::new(
                            "open_ai_chat_completions cannot losslessly encode foreign or untyped reasoning state",
                        ));
                    };
                    messages.push(OpenAiMessage {
                        role: OpenAiRole::Assistant,
                        content: None,
                        reasoning_content: Some(reasoning_content.clone()),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                }
            }
        }

        let tools = request
            .tools
            .iter()
            .map(|tool| OpenAiTool {
                kind: OpenAiToolKind::Function,
                function: OpenAiFunctionDefinition {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters: tool.input_schema.clone(),
                    strict: tool.strict,
                },
            })
            .collect();
        let tool_choice = (!request.tools.is_empty()).then(|| match &request.tool_choice {
            ToolChoice::Auto => OpenAiToolChoice::Mode(OpenAiToolChoiceMode::Auto),
            ToolChoice::None => OpenAiToolChoice::Mode(OpenAiToolChoiceMode::None),
            ToolChoice::Required => OpenAiToolChoice::Mode(OpenAiToolChoiceMode::Required),
            ToolChoice::Specific { name } => OpenAiToolChoice::Specific(OpenAiSpecificToolChoice {
                kind: OpenAiToolKind::Function,
                function: OpenAiSpecificFunction { name: name.clone() },
            }),
        });

        Ok(OpenAiChatRequest {
            seed: None,
            temperature: None,
            top_p: None,
            model: request.model.clone(),
            messages,
            tools,
            tool_choice,
            max_tokens: None,
            thinking: None,
            stream: false,
        })
    }

    fn decode(&self, response: Self::WireResponse) -> Result<RuntimeResponse, ProviderError> {
        let choice = response
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| ProviderError::new("OpenAI response contained no choices"))?;
        let mut items = Vec::new();
        if let Some(reasoning_content) = choice
            .message
            .reasoning_content
            .filter(|content| !content.is_empty())
        {
            items.push(RuntimeItem::Reasoning(ReasoningItem {
                id: None,
                summary: vec![reasoning_content.clone()],
                provider_state: Some(ProviderState::OpenAiChatCompletions { reasoning_content }),
            }));
        }
        let content = match choice.message.content {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text),
            Some(_) => {
                return Err(ProviderError::new(
                    "OpenAI Chat returned unsupported non-text output",
                ));
            }
        };
        if let Some(content) = content.filter(|content| !content.is_empty()) {
            items.push(RuntimeItem::Message(MessageItem::text(
                RuntimeRole::Assistant,
                content,
            )));
        }
        for call in choice.message.tool_calls {
            let arguments = serde_json::from_str(&call.function.arguments).map_err(|error| {
                ProviderError::new(format!("invalid OpenAI tool arguments: {error}"))
            })?;
            items.push(RuntimeItem::ToolCall(ToolCallItem {
                id: None,
                call_id: call.id,
                name: call.function.name,
                arguments,
                provider_state: None,
            }));
        }
        let usage = response.usage.unwrap_or_default();
        Ok(RuntimeResponse {
            items,
            finish_reason: choice.finish_reason.map(openai_finish_reason),
            usage: RuntimeUsage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                cached_input_tokens: usage
                    .prompt_tokens_details
                    .map_or(0, |details| details.cached_tokens),
                cache_creation_input_tokens: 0,
                reasoning_output_tokens: usage
                    .completion_tokens_details
                    .map_or(0, |details| details.reasoning_tokens),
            },
            provider_state: None,
        })
    }
}

fn openai_finish_reason(reason: String) -> FinishReason {
    match reason.as_str() {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Provider { value: reason },
    }
}

#[cfg(test)]
mod tests;
