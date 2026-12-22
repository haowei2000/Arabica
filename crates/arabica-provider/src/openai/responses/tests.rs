use super::*;
use arabica_model::ToolResultItem;

#[test]
fn responses_codec_round_trips_reasoning_and_function_state_losslessly() {
    let wire = serde_json::json!({
        "id": "resp_1",
        "object": "response",
        "status": "completed",
        "output": [
            {
                "id": "rs_1",
                "type": "reasoning",
                "encrypted_content": "opaque",
                "summary": [{"type": "summary_text", "text": "Inspect the file."}]
            },
            {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{\"path\":\"src/lib.rs\"}",
                "status": "completed"
            }
        ],
        "usage": {
            "input_tokens": 120,
            "input_tokens_details": {"cached_tokens": 80},
            "output_tokens": 30,
            "output_tokens_details": {"reasoning_tokens": 20}
        }
    });
    let response = OpenAiResponsesCodec
        .decode(wire.clone())
        .expect("response decodes");
    assert_eq!(response.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(response.usage.cached_input_tokens, 80);
    assert_eq!(response.usage.reasoning_output_tokens, 20);
    let request = RuntimeRequest {
        model: "test-model".to_owned(),
        items: vec![
            response.items[0].clone(),
            response.items[1].clone(),
            RuntimeItem::ToolResult(ToolResultItem {
                id: None,
                call_id: "call_1".to_owned(),
                name: Some("read_file".to_owned()),
                content: vec![ContentBlock::text("contents")],
                is_error: false,
            }),
        ],
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        generation: arabica_model::RuntimeGenerationConfig::default(),
    };
    let encoded = OpenAiResponsesCodec
        .encode(&request)
        .expect("continuation encodes");
    assert_eq!(encoded.input[0], wire["output"][0]);
    assert_eq!(encoded.input[1], wire["output"][1]);
    assert_eq!(encoded.input[2]["type"], "function_call_output");
    assert_eq!(encoded.input[2]["call_id"], "call_1");
}

#[test]
fn responses_request_uses_stateless_reasoning_contract() {
    let request = RuntimeRequest {
        model: "LongCat-2.0".to_owned(),
        items: vec![RuntimeItem::Message(MessageItem::text(
            RuntimeRole::User,
            "hello",
        ))],
        tools: vec![ToolDefinition {
            name: "read_file".to_owned(),
            description: "Read a file".to_owned(),
            input_schema: json!({"type": "object"}),
            strict: Some(true),
        }],
        tool_choice: ToolChoice::Auto,
        generation: arabica_model::RuntimeGenerationConfig {
            max_output_tokens: Some(4096),
            thinking_enabled: true,
            reasoning_effort: Some("high".to_owned()),
        },
    };
    let encoded = OpenAiResponsesCodec
        .encode(&request)
        .expect("request encodes");
    let value = serde_json::to_value(encoded).expect("request serializes");
    assert_eq!(value["store"], false);
    assert_eq!(value["reasoning"]["effort"], "high");
    assert_eq!(value["reasoning"]["summary"], "auto");
    assert_eq!(value["include"][0], "reasoning.encrypted_content");
    assert_eq!(value["tools"][0]["name"], "read_file");
}

#[test]
fn chatgpt_payload_uses_supported_streaming_and_tool_contract() {
    let adapted = chatgpt_responses_payload(json!({
        "model": "gpt-6.1-sol",
        "store": false,
        "max_output_tokens": 2048,
        "input": [
            {"role": "system", "content": "Instructions"},
            {"role": "user", "content": "hello"}
        ],
        "tools": [{"type": "function", "name": "read_file"}],
        "tool_choice": "auto"
    }))
    .expect("ChatGPT payload adapts");

    assert_eq!(adapted["stream"], true);
    assert_eq!(adapted["store"], false);
    assert!(adapted.get("max_output_tokens").is_none());
    assert!(adapted.get("tools").is_none());
    assert_eq!(adapted["input"][0]["role"], "developer");
    assert_eq!(adapted["input"][2]["type"], "additional_tools");
    assert_eq!(adapted["input"][2]["tools"][0]["name"], "read_file");
}

#[test]
fn chatgpt_stream_reassembles_text_when_completed_event_has_empty_output() {
    let response = parse_chatgpt_responses_stream(
        "event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hello\"}\r\n\r\nevent: response.completed\r\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\r\n\r\ndata: [DONE]\r\n",
    )
    .expect("stream produces a completed response");
    assert_eq!(response["output"][0]["type"], "message");
    assert_eq!(response["output"][0]["content"][0]["text"], "Hello");
}

#[test]
fn chatgpt_stream_preserves_completed_tool_items_and_failures() {
    let response = parse_chatgpt_responses_stream(
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n",
    )
    .expect("tool output item is retained");
    assert_eq!(response["output"][0]["type"], "function_call");
    assert_eq!(response["output"][0]["call_id"], "call_1");

    let error = parse_chatgpt_responses_stream(
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"unavailable\"}}}\n",
    )
    .expect_err("failed stream is surfaced");
    assert!(error.to_string().contains("unavailable"));
}
