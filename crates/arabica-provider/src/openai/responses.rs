use super::*;

/// OpenAI-compatible Responses adapter. It uses stateless continuation:
/// provider output items (including encrypted reasoning) are retained in the
/// event log and replayed verbatim on the next model step.
#[derive(Debug)]
pub struct OpenAiResponsesModelProvider {
    client: Client,
    pub(crate) config: OpenAiProviderConfig,
    active_runs: HashSet<RunId>,
    raw_exchange_sequence: u64,
}

impl OpenAiResponsesModelProvider {
    pub fn new(config: OpenAiProviderConfig) -> Self {
        let client = build_http_client(config.request_timeout_secs);
        Self {
            client,
            config,
            active_runs: HashSet::new(),
            raw_exchange_sequence: 0,
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/responses", self.config.base_url)
    }

    pub async fn discover_models(&self) -> Result<Vec<DiscoveredModel>, ProviderError> {
        let endpoint = format!("{}/models", self.config.base_url);
        let chatgpt_token =
            credentials::access_token(&self.client, self.config.chatgpt_credentials.as_deref())
                .await?;
        let is_chatgpt_auth = self.config.chatgpt_credentials.is_some();
        let mut builder = self.client.get(&endpoint);
        builder = builder.bearer_auth(chatgpt_token.as_deref().unwrap_or(&self.config.api_key));
        let response = match builder.send().await {
            Ok(resp) => resp,
            Err(error) => {
                if is_chatgpt_auth {
                    return Ok(default_chatgpt_models());
                }
                return Err(ProviderError::new(format!(
                    "OpenAI Responses models request failed: {error}"
                )));
            }
        };
        let status = response.status();
        if !status.is_success() {
            if is_chatgpt_auth {
                return Ok(default_chatgpt_models());
            }
            let body = response.text().await.unwrap_or_default();
            let detail = openai_error_message(&body).unwrap_or_else(|| format!("HTTP {status}"));
            return Err(ProviderError::new(format!(
                "OpenAI Responses endpoint rejected models request: {detail}"
            )));
        }
        let json: serde_json::Value = match response.json().await {
            Ok(j) => j,
            Err(error) => {
                if is_chatgpt_auth {
                    return Ok(default_chatgpt_models());
                }
                return Err(ProviderError::new(format!(
                    "invalid JSON from models endpoint: {error}"
                )));
            }
        };
        match parse_openai_models_response(&json) {
            Ok(models) if !models.is_empty() => Ok(models),
            Ok(_) | Err(_) if is_chatgpt_auth => Ok(default_chatgpt_models()),
            Ok(models) => Ok(models),
            Err(e) => Err(e),
        }
    }

    fn map_prepared_request(
        &self,
        request: &RuntimeRequest,
    ) -> Result<OpenAiResponsesRequest, ProviderError> {
        OpenAiResponsesCodec.encode(request)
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

fn chatgpt_responses_payload(mut request: Value) -> Result<Value, ProviderError> {
    // The supported SIWC Responses route requires HTTP streaming and rejects
    // system-role messages and max_output_tokens. Function tools are supplied
    // through the supported additional_tools input item.
    request["stream"] = json!(true);
    if let Some(object) = request.as_object_mut() {
        object.remove("max_output_tokens");
        let tools = object
            .remove("tools")
            .filter(|tools| tools.as_array().is_some_and(|array| !array.is_empty()));
        if let Some(tools) = tools {
            request
                .get_mut("input")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| ProviderError::new("OpenAI Responses input must be an array"))?
                .push(json!({
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": tools,
                }));
        }
    }
    if let Some(input) = request.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            if item.get("role").and_then(Value::as_str) == Some("system") {
                item["role"] = json!("developer");
            }
        }
    }
    Ok(request)
}

fn parse_chatgpt_responses_stream(body: &str) -> Result<Value, ProviderError> {
    let mut terminal_response = None;
    let mut failure = None;
    let mut output_items = BTreeMap::<usize, Value>::new();
    let mut output_text = BTreeMap::<usize, String>::new();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let output_index = event
            .get("output_index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .unwrap_or(0);
        match event.get("type").and_then(Value::as_str) {
            Some("response.output_item.done") => {
                if let Some(item) = event.get("item") {
                    output_items.insert(output_index, item.clone());
                }
            }
            Some("response.output_text.delta") => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    output_text.entry(output_index).or_default().push_str(delta);
                }
            }
            Some("response.output_text.done") => {
                if let Some(text) = event.get("text").and_then(Value::as_str) {
                    output_text
                        .entry(output_index)
                        .or_insert_with(|| text.to_owned());
                }
            }
            Some("response.completed" | "response.incomplete") => {
                terminal_response = event.get("response").cloned();
            }
            Some("response.failed") => {
                failure = event
                    .pointer("/response/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| Some("the Responses stream failed".to_owned()));
            }
            _ => {}
        }
    }
    if let Some(message) = failure {
        return Err(ProviderError::new(format!(
            "ChatGPT Responses request failed: {message}"
        )));
    }
    let mut response = terminal_response.ok_or_else(|| {
        ProviderError::new("ChatGPT Responses stream ended without a terminal response event")
    })?;
    let response_has_output = response
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    if !response_has_output {
        let mut items = output_items.into_values().collect::<Vec<_>>();
        if items.is_empty() {
            items.extend(
                output_text
                    .into_values()
                    .filter(|text| !text.is_empty())
                    .map(|text| {
                        json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": text, "annotations": []}],
                        })
                    }),
            );
        }
        if !items.is_empty() {
            response["output"] = json!(items);
        }
    }
    Ok(response)
}

impl ModelProvider for OpenAiResponsesModelProvider {
    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        let run_id = request.run_id.clone();
        self.active_runs.insert(run_id.clone());
        let mut prepared_request = compile_runtime_request(&request, &self.config.model);
        prepared_request.generation.max_output_tokens = self.config.max_tokens;
        prepared_request.generation.thinking_enabled = self.config.thinking_enabled;
        prepared_request.generation.reasoning_effort = self.config.reasoning_effort.clone();
        let result = async {
            let wire_request = self.map_prepared_request(&prepared_request)?;
            let mut request_value = serde_json::to_value(&wire_request).map_err(|error| {
                ProviderError::new(format!(
                    "OpenAI Responses request serialization failed: {error}"
                ))
            })?;
            let chatgpt_token = credentials::access_token(&self.client, self.config.chatgpt_credentials.as_deref()).await?;
            if chatgpt_token.is_some() {
                request_value = chatgpt_responses_payload(request_value)?;
            }
            let request_body = serde_json::to_vec(&request_value).map_err(|error| {
                ProviderError::new(format!(
                    "OpenAI Responses request serialization failed: {error}"
                ))
            })?;
            let raw_exchange = self.begin_raw_exchange(&run_id, &request_body)?;
            let mut builder = self
                .client
                .post(self.endpoint())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(request_body);
            builder = builder.bearer_auth(chatgpt_token.as_deref().unwrap_or(&self.config.api_key));
            let response = builder.send().await;
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    if let Some(directory) = &raw_exchange {
                        write_json_file(
                            &directory.join("error.json"),
                            &RawExchangeError {
                                stage: "send",
                                message: error.to_string(),
                            },
                        )?;
                    }
                    return Err(ProviderError::new(format!(
                        "OpenAI Responses request failed: {error}"
                    )));
                }
            };
            let status = response.status();
            let body = response.bytes().await.map_err(|error| {
                ProviderError::new(format!("OpenAI Responses response failed: {error}"))
            })?;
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
                ProviderError::new(format!("OpenAI Responses body was not UTF-8 JSON: {error}"))
            })?;
            if !status.is_success() {
                let detail = openai_error_message(body).unwrap_or_else(|| format!("HTTP {status}"));
                return Err(ProviderError::new(format!(
                    "OpenAI Responses endpoint rejected request: {detail}"
                )));
            }
            let body = if chatgpt_token.is_some() {
                let value = parse_chatgpt_responses_stream(body)?;
                serde_json::to_string(&value).map_err(|error| {
                    ProviderError::new(format!("invalid completed ChatGPT response: {error}"))
                })?
            } else {
                body.to_owned()
            };
            let wire: Value = serde_json::from_str(&body).map_err(|error| {
                ProviderError::new(format!("invalid OpenAI Responses response: {error}"))
            })?;
            let mut response = OpenAiResponsesCodec.decode(wire)?;
            response.provider_state =
                Some(ProviderResponseState::OpenAiResponses { raw_body: body });
            let content = assistant_text(&response.items);
            if chatgpt_token.is_some()
                && content.is_empty()
                && response.finish_reason != Some(FinishReason::ToolCalls)
            {
                return Err(ProviderError::new(format!(
                    "ChatGPT Responses completed without assistant text (finish_reason={:?}, output_items={})",
                    response.finish_reason,
                    response.items.len()
                )));
            }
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
        Ok(self.active_runs.remove(run_id))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenAiResponsesCodec;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenAiResponsesRequest {
    model: String,
    input: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    store: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Value>,
}

impl ApiCodec for OpenAiResponsesCodec {
    type WireRequest = OpenAiResponsesRequest;
    type WireResponse = Value;

    fn api_type(&self) -> ApiType {
        ApiType::OpenAiResponses
    }

    fn encode(&self, request: &RuntimeRequest) -> Result<Self::WireRequest, ProviderError> {
        let mut input = Vec::new();
        for item in &request.items {
            match item {
                RuntimeItem::Message(message) => {
                    if let Some(state) = &message.provider_state {
                        input.push(openai_responses_raw_item(state)?);
                    } else {
                        input.push(json!({
                            "role": match message.role {
                                RuntimeRole::System => "system",
                                RuntimeRole::Developer => "developer",
                                RuntimeRole::User => "user",
                                RuntimeRole::Assistant => "assistant",
                            },
                            "content": message_content(&message.content, self.api_type())?,
                        }));
                    }
                }
                RuntimeItem::Reasoning(reasoning) => {
                    let state = reasoning.provider_state.as_ref().ok_or_else(|| {
                        ProviderError::new(
                            "open_ai_responses cannot losslessly encode untyped reasoning state",
                        )
                    })?;
                    input.push(openai_responses_raw_item(state)?);
                }
                RuntimeItem::ToolCall(call) => {
                    if let Some(state) = &call.provider_state {
                        input.push(openai_responses_raw_item(state)?);
                    } else {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.call_id,
                            "name": call.name,
                            "arguments": serde_json::to_string(&call.arguments).map_err(|error| {
                                ProviderError::new(format!(
                                    "tool arguments cannot serialize: {error}"
                                ))
                            })?,
                        }));
                    }
                }
                RuntimeItem::ToolResult(result) => input.push(json!({
                    "type": "function_call_output",
                    "call_id": result.call_id,
                    "output": text_content(&result.content, self.api_type())?,
                })),
            }
        }
        let tools = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    "strict": tool.strict,
                })
            })
            .collect();
        let tool_choice = (!request.tools.is_empty()).then(|| match &request.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Required => json!("required"),
            ToolChoice::Specific { name } => json!({"type": "function", "name": name}),
        });
        let reasoning = request.generation.thinking_enabled.then(|| {
            json!({
                "effort": request
                    .generation
                    .reasoning_effort
                    .as_deref()
                    .unwrap_or("high"),
                "summary": "auto",
            })
        });
        Ok(OpenAiResponsesRequest {
            model: request.model.clone(),
            input,
            tools,
            tool_choice,
            store: false,
            include: reasoning
                .is_some()
                .then_some("reasoning.encrypted_content".to_owned())
                .into_iter()
                .collect(),
            max_output_tokens: request.generation.max_output_tokens,
            reasoning,
        })
    }

    fn decode(&self, response: Self::WireResponse) -> Result<RuntimeResponse, ProviderError> {
        let output = response
            .get("output")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderError::new("OpenAI Responses response has no output array"))?;
        let mut items = Vec::new();
        let mut has_tool_call = false;
        for raw_item in output {
            let item_type = raw_item.get("type").and_then(Value::as_str).unwrap_or("");
            let id = raw_item
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let state = Some(ProviderState::OpenAi {
                item_id: id.clone(),
                encrypted_content: raw_item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                raw_item: Some(raw_item.clone()),
            });
            match item_type {
                "reasoning" => {
                    let summary = raw_item
                        .get("summary")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|part| {
                            part.get("text").and_then(Value::as_str).map(str::to_owned)
                        })
                        .collect();
                    items.push(RuntimeItem::Reasoning(ReasoningItem {
                        id,
                        summary,
                        provider_state: state,
                    }));
                }
                "message" => {
                    let role = match raw_item.get("role").and_then(Value::as_str) {
                        Some("assistant") => RuntimeRole::Assistant,
                        Some("developer") => RuntimeRole::Developer,
                        Some("system") => RuntimeRole::System,
                        Some("user") => RuntimeRole::User,
                        Some(role) => {
                            return Err(ProviderError::new(format!(
                                "unknown OpenAI Responses message role {role}"
                            )));
                        }
                        None => RuntimeRole::Assistant,
                    };
                    let content = raw_item
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|part| {
                            part.get("text")
                                .and_then(Value::as_str)
                                .map(ContentBlock::text)
                        })
                        .collect();
                    items.push(RuntimeItem::Message(MessageItem {
                        id,
                        role,
                        content,
                        provider_state: state,
                    }));
                }
                "function_call" => {
                    has_tool_call = true;
                    let arguments = raw_item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            ProviderError::new("OpenAI Responses function call has no arguments")
                        })?;
                    items.push(RuntimeItem::ToolCall(ToolCallItem {
                        id,
                        call_id: required_string(raw_item, "call_id", "function call")?,
                        name: required_string(raw_item, "name", "function call")?,
                        arguments: serde_json::from_str(arguments).map_err(|error| {
                            ProviderError::new(format!(
                                "invalid OpenAI Responses function arguments: {error}"
                            ))
                        })?,
                        provider_state: state,
                    }));
                }
                // Hosted-tool and future output items remain byte-for-byte in
                // ProviderResponseState. Runtime intentionally does not invent
                // execution semantics for unknown provider-owned operations.
                _ => {}
            }
        }
        let usage = response.get("usage").unwrap_or(&Value::Null);
        let status = response
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let incomplete_reason = response
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str);
        let finish_reason = if has_tool_call {
            Some(FinishReason::ToolCalls)
        } else if status == "completed" {
            Some(FinishReason::Stop)
        } else if matches!(incomplete_reason, Some("max_output_tokens" | "max_tokens")) {
            Some(FinishReason::Length)
        } else if matches!(incomplete_reason, Some("content_filter")) {
            Some(FinishReason::ContentFilter)
        } else {
            Some(FinishReason::Provider {
                value: incomplete_reason.unwrap_or(status).to_owned(),
            })
        };
        Ok(RuntimeResponse {
            items,
            finish_reason,
            usage: RuntimeUsage {
                input_tokens: json_u64(usage, "input_tokens"),
                output_tokens: json_u64(usage, "output_tokens"),
                cached_input_tokens: usage
                    .pointer("/input_tokens_details/cached_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                cache_creation_input_tokens: usage
                    .pointer("/input_tokens_details/cache_write_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                reasoning_output_tokens: usage
                    .pointer("/output_tokens_details/reasoning_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            },
            provider_state: Some(ProviderResponseState::OpenAiResponses {
                raw_body: serde_json::to_string(&response).map_err(|error| {
                    ProviderError::new(format!("cannot retain OpenAI Responses body: {error}"))
                })?,
            }),
        })
    }
}

fn openai_responses_raw_item(state: &ProviderState) -> Result<Value, ProviderError> {
    let ProviderState::OpenAi {
        raw_item: Some(raw_item),
        ..
    } = state
    else {
        return Err(ProviderError::new(
            "open_ai_responses cannot losslessly encode foreign or incomplete continuation state",
        ));
    };
    Ok(raw_item.clone())
}

fn required_string(value: &Value, field: &str, context: &str) -> Result<String, ProviderError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ProviderError::new(format!("OpenAI Responses {context} has no {field}")))
}

fn json_u64(value: &Value, field: &str) -> u64 {
    value.get(field).and_then(Value::as_u64).unwrap_or(0)
}

fn assistant_text(items: &[RuntimeItem]) -> String {
    items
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
        .join("")
}

#[cfg(test)]
mod tests;
