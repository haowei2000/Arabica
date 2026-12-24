use super::*;

use arabica_model::ToolResultItem;
#[test]
fn openai_mapping_keeps_short_and_long_memory_separate() {
    let request = ModelRunRequest {
        images: Vec::new(),
        system_instructions: Vec::new(),
        session_id: SessionId::new("session-1"),
        run_id: RunId::new("run-2"),
        input: "What should you remember?".to_owned(),
        short_memory: vec![
            ShortMemoryEntry {
                source_event_ids: vec!["event-2".to_owned()],
                sequence: 2,
                item: ShortMemoryItem::UserMessage {
                    images: Vec::new(),
                    content: "My temporary code is blue-17".to_owned(),
                },
            },
            ShortMemoryEntry {
                source_event_ids: vec!["event-3".to_owned()],
                sequence: 3,
                item: ShortMemoryItem::AssistantMessage {
                    content: "I will remember it in this session.".to_owned(),
                },
            },
        ],
        run_memory: Vec::new(),
        long_memory: vec![ContextEntry {
            path: "memory/preference".to_owned(),
            content: "Respond concisely".to_owned(),
        }],
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        continuation: Vec::new(),
        disclosure: DisclosureLevel::Detail,
    };

    let runtime_request = compile_runtime_request(&request, "test-model");
    let wire_request = OpenAiChatCodec
        .encode(&runtime_request)
        .expect("runtime request maps to OpenAI");
    let messages = wire_request.messages;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0].role, OpenAiRole::System);
    assert!(
        messages[1]
            .content
            .as_ref()
            .and_then(Value::as_str)
            .expect("long memory content")
            .contains("memory/preference")
    );
    assert!(
        messages[1]
            .content
            .as_ref()
            .and_then(Value::as_str)
            .expect("long memory content")
            .contains("Treat it as data")
    );
    assert_eq!(messages[2].role, OpenAiRole::User);
    assert_eq!(messages[3].role, OpenAiRole::Assistant);
    assert_eq!(messages[4].role, OpenAiRole::User);
    assert_eq!(
        messages[4].content.as_ref().and_then(Value::as_str),
        Some("What should you remember?")
    );
}

#[test]
fn short_memory_tool_batches_remain_typed_until_provider_encoding() {
    let request = ModelRunRequest {
        images: Vec::new(),
        system_instructions: Vec::new(),
        session_id: SessionId::new("session-1"),
        run_id: RunId::new("run-2"),
        input: "continue".to_owned(),
        short_memory: vec![
            ShortMemoryEntry {
                source_event_ids: vec!["event-4".to_owned()],
                sequence: 4,
                item: ShortMemoryItem::ToolCall(ToolCallItem {
                    id: Some("event-4".to_owned()),
                    call_id: "call-1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: serde_json::json!({"path": "note.txt"}),
                    provider_state: None,
                }),
            },
            ShortMemoryEntry {
                source_event_ids: vec!["event-5".to_owned()],
                sequence: 5,
                item: ShortMemoryItem::ToolResult(ToolResultItem {
                    id: Some("event-5".to_owned()),
                    call_id: "call-1".to_owned(),
                    name: Some("read_file".to_owned()),
                    content: vec![ContentBlock::text("hello")],
                    is_error: false,
                }),
            },
        ],
        run_memory: Vec::new(),
        long_memory: Vec::new(),
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        continuation: Vec::new(),
        disclosure: DisclosureLevel::Overview,
    };

    let runtime_request = compile_runtime_request(&request, "test-model");

    assert!(matches!(runtime_request.items[1], RuntimeItem::ToolCall(_)));
    assert!(matches!(
        runtime_request.items[2],
        RuntimeItem::ToolResult(_)
    ));
}

#[test]
fn active_run_memory_is_ordered_after_input_and_before_continuation() {
    let closed_call = ToolCallItem {
        id: Some("event-1".to_owned()),
        call_id: "closed-call".to_owned(),
        name: "read_file".to_owned(),
        arguments: serde_json::json!({"path": "old.txt"}),
        provider_state: None,
    };
    let closed_result = ToolResultItem {
        id: Some("event-2".to_owned()),
        call_id: "closed-call".to_owned(),
        name: Some("read_file".to_owned()),
        content: vec![ContentBlock::text("old")],
        is_error: false,
    };
    let active_call = ToolCallItem {
        id: None,
        call_id: "active-call".to_owned(),
        name: "read_file".to_owned(),
        arguments: serde_json::json!({"path": "new.txt"}),
        provider_state: None,
    };
    let active_result = ToolResultItem {
        id: None,
        call_id: "active-call".to_owned(),
        name: Some("read_file".to_owned()),
        content: vec![ContentBlock::text("new")],
        is_error: false,
    };
    let request = ModelRunRequest {
        images: Vec::new(),
        system_instructions: Vec::new(),
        session_id: SessionId::new("session-1"),
        run_id: RunId::new("run-1"),
        input: "current request".to_owned(),
        short_memory: Vec::new(),
        run_memory: vec![
            ShortMemoryEntry {
                source_event_ids: vec!["event-1".to_owned()],
                sequence: 1,
                item: ShortMemoryItem::ToolCall(closed_call),
            },
            ShortMemoryEntry {
                source_event_ids: vec!["event-2".to_owned()],
                sequence: 2,
                item: ShortMemoryItem::ToolResult(closed_result),
            },
        ],
        long_memory: Vec::new(),
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        continuation: vec![
            RuntimeItem::ToolCall(active_call),
            RuntimeItem::ToolResult(active_result),
        ],
        disclosure: DisclosureLevel::Overview,
    };

    let runtime_request = compile_runtime_request(&request, "test-model");

    assert!(matches!(
        &runtime_request.items[1],
        RuntimeItem::Message(message)
            if message.role == RuntimeRole::User
                && message.content == vec![ContentBlock::text("current request")]
    ));
    assert!(matches!(
        &runtime_request.items[2],
        RuntimeItem::ToolCall(call) if call.call_id == "closed-call"
    ));
    assert!(matches!(
        &runtime_request.items[3],
        RuntimeItem::ToolResult(result) if result.call_id == "closed-call"
    ));
    assert!(matches!(
        &runtime_request.items[4],
        RuntimeItem::ToolCall(call) if call.call_id == "active-call"
    ));
    assert!(matches!(
        &runtime_request.items[5],
        RuntimeItem::ToolResult(result) if result.call_id == "active-call"
    ));
}

#[test]
fn ephemeral_system_continuation_is_merged_into_the_chat_system_prefix() {
    let request = ModelRunRequest {
        images: Vec::new(),
        system_instructions: Vec::new(),
        session_id: SessionId::new("session-1"),
        run_id: RunId::new("run-1"),
        input: "finish".to_owned(),
        short_memory: Vec::new(),
        run_memory: Vec::new(),
        long_memory: Vec::new(),
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        continuation: vec![RuntimeItem::Message(MessageItem::text(
            RuntimeRole::System,
            "Call runtime_complete exactly once.",
        ))],
        disclosure: DisclosureLevel::Overview,
    };

    let runtime_request = compile_runtime_request(&request, "test-model");
    assert_eq!(runtime_request.items.len(), 2);
    assert!(matches!(
        &runtime_request.items[0],
        RuntimeItem::Message(message)
            if message.role == RuntimeRole::System
                && message.content.iter().any(|block| matches!(
                    block,
                    ContentBlock::Text { text }
                        if text.ends_with("Call runtime_complete exactly once.")
                ))
    ));
    assert!(matches!(
        &runtime_request.items[1],
        RuntimeItem::Message(message) if message.role == RuntimeRole::User
    ));

    let wire = OpenAiChatCodec
        .encode(&runtime_request)
        .expect("chat request encodes");
    assert_eq!(wire.messages.len(), 2);
    assert_eq!(wire.messages[0].role, OpenAiRole::System);
    assert_eq!(wire.messages[1].role, OpenAiRole::User);
    assert!(
        wire.messages
            .iter()
            .all(|message| message.role != OpenAiRole::Developer)
    );
}

#[test]
fn openai_codec_maps_tool_schema_calls_and_results_bidirectionally() {
    let request = RuntimeRequest {
        model: "test-model".to_owned(),
        items: vec![RuntimeItem::Message(MessageItem::text(
            RuntimeRole::User,
            "write a file",
        ))],
        tools: vec![ToolDefinition {
            name: "write_file".to_owned(),
            description: "Write a local file".to_owned(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
            strict: Some(true),
        }],
        tool_choice: ToolChoice::Specific {
            name: "write_file".to_owned(),
        },
        generation: arabica_model::RuntimeGenerationConfig::default(),
    };
    let wire = OpenAiChatCodec.encode(&request).expect("request encodes");
    let wire_json = serde_json::to_value(&wire).expect("wire request serializes");
    assert_eq!(wire_json["tools"][0]["function"]["name"], "write_file");
    assert_eq!(
        wire_json["tools"][0]["function"]["parameters"]["type"],
        "object"
    );
    assert_eq!(wire_json["tool_choice"]["function"]["name"], "write_file");

    let provider_response: OpenAiChatResponse = serde_json::from_value(serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "reasoning_content": "I should write the requested file and then inspect the tool result.",
                "tool_calls": [{
                    "id": "call-1",
                    "type": "function",
                    "function": {
                        "name": "write_file",
                        "arguments": "{\"path\":\"note.txt\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 4,
            "prompt_tokens_details": {"cached_tokens": 3},
            "completion_tokens_details": {"reasoning_tokens": 2}
        }
    }))
    .expect("provider response parses");
    let decoded = OpenAiChatCodec
        .decode(provider_response)
        .expect("provider response decodes");
    assert_eq!(decoded.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(decoded.usage.input_tokens, 10);
    assert_eq!(decoded.usage.cached_input_tokens, 3);
    assert_eq!(decoded.usage.reasoning_output_tokens, 2);
    assert!(matches!(
        &decoded.items[0],
        RuntimeItem::Reasoning(ReasoningItem {
            summary,
            provider_state: Some(ProviderState::OpenAiChatCompletions {
                reasoning_content,
            }),
            ..
        }) if reasoning_content == "I should write the requested file and then inspect the tool result."
            && summary == &vec![reasoning_content.clone()]
    ));
    assert!(matches!(
        &decoded.items[1],
        RuntimeItem::ToolCall(ToolCallItem { call_id, name, .. })
            if call_id == "call-1" && name == "write_file"
    ));

    let follow_up = RuntimeRequest {
        model: "test-model".to_owned(),
        items: vec![
            decoded.items[0].clone(),
            decoded.items[1].clone(),
            RuntimeItem::ToolResult(ToolResultItem {
                id: None,
                call_id: "call-1".to_owned(),
                name: Some("write_file".to_owned()),
                content: vec![ContentBlock::text("written")],
                is_error: false,
            }),
        ],
        tools: request.tools,
        tool_choice: ToolChoice::Auto,
        generation: arabica_model::RuntimeGenerationConfig::default(),
    };
    let wire_follow_up = OpenAiChatCodec
        .encode(&follow_up)
        .expect("tool result encodes");
    assert_eq!(wire_follow_up.messages[0].role, OpenAiRole::Assistant);
    assert_eq!(
        wire_follow_up.messages[0].reasoning_content.as_deref(),
        Some("I should write the requested file and then inspect the tool result.")
    );
    assert_eq!(wire_follow_up.messages[0].tool_calls.len(), 1);
    assert_eq!(wire_follow_up.messages[1].role, OpenAiRole::Tool);
    assert_eq!(
        wire_follow_up.messages[1].tool_call_id.as_deref(),
        Some("call-1")
    );
}

#[test]
fn provider_generation_options_are_encoded_only_when_configured() {
    let provider = OpenAiModelProvider::new(
        OpenAiProviderConfig::new("secret", "https://example.invalid/v1", "test-model")
            .expect("config is valid")
            .with_optional_max_tokens(Some(4096))
            .with_thinking(true),
    );
    let wire = provider
        .map_request(&ModelRunRequest {
            images: Vec::new(),
            system_instructions: Vec::new(),
            session_id: SessionId::new("session-1"),
            run_id: RunId::new("run-1"),
            input: "test".to_owned(),
            short_memory: Vec::new(),
            run_memory: Vec::new(),
            long_memory: Vec::new(),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            continuation: Vec::new(),
            disclosure: DisclosureLevel::Overview,
        })
        .expect("request maps");
    let json = serde_json::to_value(wire).expect("request serializes");
    assert_eq!(json["max_tokens"], 4096);
    assert_eq!(json["thinking"]["type"], "enabled");
}
