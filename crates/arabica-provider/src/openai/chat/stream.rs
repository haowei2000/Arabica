use super::*;

#[derive(Default)]
pub(super) struct OpenAiChatStreamState {
    content: String,
    reasoning: String,
    calls: BTreeMap<usize, StreamToolCall>,
    finish_reason: Option<String>,
    usage: Option<OpenAiUsage>,
    saw_choice: bool,
}

#[derive(Default)]
struct StreamToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl OpenAiChatStreamState {
    pub(super) fn finish(self) -> Result<OpenAiChatResponse, ProviderError> {
        if !self.saw_choice {
            return Err(ProviderError::new("OpenAI stream contained no choices"));
        }
        let calls = self
            .calls
            .into_values()
            .map(|call| {
                if call.id.is_empty() || call.name.is_empty() {
                    return Err(ProviderError::new(
                        "OpenAI stream contained an incomplete tool call",
                    ));
                }
                Ok(OpenAiToolCall {
                    id: call.id,
                    kind: OpenAiToolKind::Function,
                    function: OpenAiFunctionCall {
                        name: call.name,
                        arguments: call.arguments,
                    },
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(OpenAiChatResponse {
            choices: vec![OpenAiChoice {
                message: OpenAiMessage {
                    role: OpenAiRole::Assistant,
                    content: (!self.content.is_empty()).then_some(Value::String(self.content)),
                    reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
                    tool_calls: calls,
                    tool_call_id: None,
                },
                finish_reason: self.finish_reason,
            }],
            usage: self.usage,
        })
    }
}

pub(super) fn parse_chat_stream_event(
    event: &[u8],
    state: &mut OpenAiChatStreamState,
    progress: &ModelProgressSink,
) -> Result<bool, ProviderError> {
    let event = std::str::from_utf8(event)
        .map_err(|error| ProviderError::new(format!("OpenAI stream is not UTF-8: {error}")))?;
    let data = event
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }
    let value: serde_json::Value = serde_json::from_str(&data)
        .map_err(|error| ProviderError::new(format!("invalid OpenAI stream event: {error}")))?;
    if let Some(detail) = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
    {
        return Err(ProviderError::new(format!(
            "OpenAI stream failed: {detail}"
        )));
    }
    if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
        state.usage = Some(serde_json::from_value(usage.clone()).map_err(|error| {
            ProviderError::new(format!("invalid OpenAI stream usage: {error}"))
        })?);
    }
    let Some(choice) = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return Ok(false);
    };
    state.saw_choice = true;
    if let Some(reason) = choice
        .get("finish_reason")
        .and_then(serde_json::Value::as_str)
    {
        state.finish_reason = Some(reason.to_owned());
    }
    let Some(delta) = choice.get("delta") else {
        return Ok(false);
    };
    if let Some(reasoning) = delta
        .get("reasoning_content")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
    {
        state.reasoning.push_str(reasoning);
        progress.emit(ModelProgress::Reasoning(reasoning.to_owned()));
    }
    if let Some(content) = delta
        .get("content")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
    {
        state.content.push_str(content);
        progress.emit(ModelProgress::Message(content.to_owned()));
    }
    if let Some(calls) = delta
        .get("tool_calls")
        .and_then(serde_json::Value::as_array)
    {
        for call in calls {
            let index = call
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| ProviderError::new("OpenAI stream tool call has no index"))?
                as usize;
            let entry = state.calls.entry(index).or_default();
            if let Some(id) = call.get("id").and_then(serde_json::Value::as_str) {
                entry.id.push_str(id);
            }
            if let Some(function) = call.get("function") {
                if let Some(name) = function.get("name").and_then(serde_json::Value::as_str) {
                    entry.name.push_str(name);
                }
                if let Some(arguments) = function
                    .get("arguments")
                    .and_then(serde_json::Value::as_str)
                {
                    entry.arguments.push_str(arguments);
                }
            }
        }
    }
    Ok(false)
}
