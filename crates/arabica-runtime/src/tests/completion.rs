use super::*;

#[tokio::test]
async fn runtime_completes_a_text_only_model_turn() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut runtime = CoreRuntime::new(EchoModel::default(), NoopRunner);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "hello".to_owned(),
        },
    )
    .await
    .expect("message succeeds");

    assert_eq!(events.first(), Some(&Event::RunStarted));
    assert_eq!(
        events.last(),
        Some(&Event::RunCompleted {
            output: Some("hello".to_owned())
        })
    );
}

#[tokio::test]
async fn runtime_complete_tool_ends_the_run_without_invoking_the_runner() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = RecordingModel {
        request: None,
        result: Ok(ModelRunResult {
            final_output: None,
            prepared_request: None,
            response: Some(arabica_model::RuntimeResponse {
                items: vec![RuntimeItem::ToolCall(ToolCallItem {
                    id: None,
                    call_id: "complete-1".to_owned(),
                    name: RUNTIME_COMPLETE_TOOL_NAME.to_owned(),
                    arguments: serde_json::json!({"summary": "tests pass"}),
                    provider_state: None,
                })],
                finish_reason: Some(FinishReason::ToolCalls),
                usage: arabica_model::RuntimeUsage::default(),
                provider_state: None,
            }),
        }),
        cancel_result: Ok(false),
    };
    let mut runtime = CoreRuntime::new(model, NoopRunner);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "complete the task".to_owned(),
        },
    )
    .await
    .expect("completion tool succeeds");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ToolCallCompleted {
            call_id,
            name,
            is_error: false,
            ..
        } if call_id == "complete-1" && name == RUNTIME_COMPLETE_TOOL_NAME
    )));
    assert_eq!(
        events.last(),
        Some(&Event::RunCompleted {
            output: Some("tests pass".to_owned())
        })
    );
}

#[tokio::test]
async fn typed_terminal_controller_forces_one_specific_completion_turn() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            tool_response(
                "complete-1",
                RUNTIME_COMPLETE_TOOL_NAME,
                serde_json::json!({"summary": "validated"}),
            ),
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionV1);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "validate and finish".to_owned(),
        },
    )
    .await
    .expect("typed completion succeeds");

    assert_eq!(runtime.model().requests.len(), 2);
    let forced = &runtime.model().requests[1];
    assert_eq!(forced.tools, vec![runtime_complete_tool_definition()]);
    assert_eq!(
        forced.tool_choice,
        ToolChoice::Specific {
            name: RUNTIME_COMPLETE_TOOL_NAME.to_owned()
        }
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TerminalControlTransition {
            from: TerminalControllerState::Working,
            to: TerminalControllerState::CompletionRequired,
            reason: TerminalControllerTransitionReason::ValidationSucceeded,
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TerminalControlTransition {
            from: TerminalControllerState::CompletionRequired,
            to: TerminalControllerState::Completed,
            reason: TerminalControllerTransitionReason::CompletionAccepted,
            ..
        }
    )));
    assert_eq!(
        events.last(),
        Some(&Event::RunCompleted {
            output: Some("validated".to_owned())
        })
    );
}

#[tokio::test]
async fn typed_auto_terminal_controller_uses_one_tool_and_auto_choice() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            tool_response(
                "complete-1",
                RUNTIME_COMPLETE_TOOL_NAME,
                serde_json::json!({"summary": "validated with auto"}),
            ),
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionAutoV1);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "validate and finish".to_owned(),
        },
    )
    .await
    .expect("typed auto completion succeeds");

    assert_eq!(runtime.model().requests.len(), 2);
    let completion = &runtime.model().requests[1];
    assert_eq!(completion.tools, vec![runtime_complete_tool_definition()]);
    assert_eq!(completion.tool_choice, ToolChoice::Auto);
    assert_eq!(
        completion.continuation.last(),
        Some(&RuntimeItem::Message(MessageItem::text(
            RuntimeRole::System,
            AUTO_COMPLETION_REQUIRED_MESSAGE,
        )))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TerminalControlTransition {
            policy: TerminalControllerPolicy::TypedCompletionAutoV1,
            from: TerminalControllerState::CompletionRequired,
            to: TerminalControllerState::Completed,
            reason: TerminalControllerTransitionReason::CompletionAccepted,
            ..
        }
    )));
    assert_eq!(
        events.last(),
        Some(&Event::RunCompleted {
            output: Some("validated with auto".to_owned())
        })
    );
}

#[tokio::test]
async fn typed_auto_terminal_controller_rejects_mixed_text_and_completion() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut mixed_completion = tool_response(
        "complete-1",
        RUNTIME_COMPLETE_TOOL_NAME,
        serde_json::json!({"summary": "validated"}),
    );
    mixed_completion
        .response
        .as_mut()
        .expect("tool response exists")
        .items
        .insert(
            0,
            RuntimeItem::Message(MessageItem::text(RuntimeRole::Assistant, "I am done.")),
        );
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            mixed_completion,
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionAutoV1);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "validate and finish".to_owned(),
        },
    )
    .await
    .expect("mixed output becomes canonical failure events");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseRejected {
            reason: ModelResponseRejectionReason::TerminalControllerViolation,
            ..
        }
    )));
    assert!(matches!(events.last(), Some(Event::RunFailed { .. })));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::RunCompleted { .. }))
    );
}

#[tokio::test]
async fn typed_auto_v2_normalizes_mixed_text_but_uses_only_completion_arguments() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut mixed_completion = tool_response(
        "complete-1",
        RUNTIME_COMPLETE_TOOL_NAME,
        serde_json::json!({"summary": "authoritative summary"}),
    );
    mixed_completion
        .response
        .as_mut()
        .expect("tool response exists")
        .items
        .insert(
            0,
            RuntimeItem::Message(MessageItem::text(
                RuntimeRole::Assistant,
                "ignored provider text",
            )),
        );
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            mixed_completion,
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionAutoV2);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "validate and finish".to_owned(),
        },
    )
    .await
    .expect("v2 normalization succeeds");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseNormalized {
            policy: TerminalControllerPolicy::TypedCompletionAutoV2,
            ignored_assistant_text: true,
            ..
        }
    )));
    assert_eq!(
        events.last(),
        Some(&Event::RunCompleted {
            output: Some("authoritative summary".to_owned())
        })
    );
}

#[tokio::test]
async fn typed_terminal_controller_rejects_text_in_the_forced_turn() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            ModelRunResult {
                final_output: Some("done".to_owned()),
                prepared_request: None,
                response: Some(arabica_model::RuntimeResponse {
                    items: vec![RuntimeItem::Message(arabica_model::MessageItem::text(
                        arabica_model::RuntimeRole::Assistant,
                        "done",
                    ))],
                    finish_reason: Some(FinishReason::Stop),
                    usage: arabica_model::RuntimeUsage::default(),
                    provider_state: None,
                }),
            },
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionV1);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "validate and finish".to_owned(),
        },
    )
    .await
    .expect("violation becomes canonical events");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseRejected {
            reason: ModelResponseRejectionReason::TerminalControllerViolation,
            ..
        }
    )));
    assert!(matches!(events.last(), Some(Event::RunFailed { .. })));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::RunCompleted { .. }))
    );
}

#[tokio::test]
async fn typed_terminal_controller_rejects_invalid_completion_arguments() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            tool_response(
                "complete-1",
                RUNTIME_COMPLETE_TOOL_NAME,
                serde_json::json!({}),
            ),
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionV1);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "validate and finish".to_owned(),
        },
    )
    .await
    .expect("invalid arguments become canonical events");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseRejected {
            reason: ModelResponseRejectionReason::TerminalControllerViolation,
            ..
        }
    )));
    assert!(matches!(events.last(), Some(Event::RunFailed { .. })));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::RunCompleted { .. }))
    );
}

#[tokio::test]
async fn typed_terminal_controller_rejects_completion_before_validation() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response(
                "complete-early",
                RUNTIME_COMPLETE_TOOL_NAME,
                serde_json::json!({"summary": "not validated"}),
            ),
            text_response("stopped"),
        ]),
    };
    let mut runtime = CoreRuntime::new(model, SuccessfulValidationRunner);
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionV1);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "finish without validation".to_owned(),
        },
    )
    .await
    .expect("premature completion remains an internal tool error");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ToolCallCompleted {
            name,
            is_error: true,
            ..
        } if name == RUNTIME_COMPLETE_TOOL_NAME
    )));
    assert!(matches!(events.last(), Some(Event::RunFailed { .. })));
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::TerminalControlTransition {
            to: TerminalControllerState::Completed,
            ..
        }
    )));
}

#[tokio::test]
async fn runtime_fails_a_length_truncated_model_turn() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let prepared_request = arabica_model::RuntimeRequest {
        model: "model-1".to_owned(),
        items: vec![RuntimeItem::Message(arabica_model::MessageItem::text(
            arabica_model::RuntimeRole::User,
            "run",
        ))],
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        generation: arabica_model::RuntimeGenerationConfig::default(),
    };
    let recorded_response = arabica_model::RuntimeResponse {
        items: vec![RuntimeItem::Message(arabica_model::MessageItem::text(
            arabica_model::RuntimeRole::Assistant,
            "partial output",
        ))],
        finish_reason: Some(FinishReason::Length),
        usage: arabica_model::RuntimeUsage {
            input_tokens: 100,
            output_tokens: 8_192,
            cached_input_tokens: 80,
            cache_creation_input_tokens: 0,
            reasoning_output_tokens: 0,
        },
        provider_state: Some(arabica_model::ProviderResponseState::OpenAiResponses {
            raw_body: "{\"id\":\"resp-test\"}".to_owned(),
        }),
    };
    let model = RecordingModel {
        request: None,
        result: Ok(ModelRunResult {
            final_output: Some("partial output".to_owned()),
            prepared_request: Some(prepared_request.clone()),
            response: Some(recorded_response.clone()),
        }),
        cancel_result: Ok(true),
    };
    let mut runtime = CoreRuntime::new(model, NoopRunner);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "run".to_owned(),
        },
    )
    .await
    .expect("truncation is normalized into a protocol event");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelRequestPrepared { model_step: 0, request }
            if request == &prepared_request
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseItem { model_step: 0, item_index: 0, item }
            if item == &recorded_response.items[0]
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseCompleted {
            model_step: 0,
            finish_reason,
            usage,
            provider_state,
        }
            if finish_reason == &recorded_response.finish_reason
                && usage == &recorded_response.usage
                && provider_state == &recorded_response.provider_state
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelResponseRejected {
            model_step: 0,
            reason: ModelResponseRejectionReason::OutputLength,
            finish_reason: Some(FinishReason::Length),
            tool_call_count: 0,
            final_output_present: true,
        }
    )));

    assert!(matches!(
        events.last(),
        Some(Event::RunFailed { message }) if message.starts_with("model_output_truncated:")
    ));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::RunCompleted { .. }))
    );
}

#[test]
fn terminal_response_validation_rejects_incomplete_or_inconsistent_results() {
    assert!(invalid_terminal_response(Some(&FinishReason::Stop), 0, Some("done")).is_none());
    assert!(invalid_terminal_response(Some(&FinishReason::ToolCalls), 1, None).is_none());
    assert!(invalid_terminal_response(Some(&FinishReason::Length), 0, Some("partial")).is_some());
    assert!(invalid_terminal_response(Some(&FinishReason::ContentFilter), 0, None).is_some());
    assert!(invalid_terminal_response(Some(&FinishReason::ToolCalls), 0, None).is_some());
    assert!(invalid_terminal_response(Some(&FinishReason::Stop), 1, Some("done")).is_some());
    assert!(invalid_terminal_response(None, 0, None).is_some());
}

#[test]
fn runtime_complete_requires_a_non_empty_summary() {
    let call = |arguments| ToolCallItem {
        id: None,
        call_id: "complete-1".to_owned(),
        name: RUNTIME_COMPLETE_TOOL_NAME.to_owned(),
        arguments,
        provider_state: None,
    };

    assert_eq!(
        runtime_completion_output(&call(serde_json::json!({"summary": " done "}))),
        Ok("done".to_owned())
    );
    assert!(runtime_completion_output(&call(serde_json::json!({"summary": "  "}))).is_err());
    assert!(runtime_completion_output(&call(serde_json::json!({}))).is_err());
    for summary in [
        "placeholder",
        "Placeholder - not complete",
        "incomplete",
        "TODO",
    ] {
        assert!(
            runtime_completion_output(&call(serde_json::json!({"summary": summary}))).is_err(),
            "{summary}"
        );
    }
}

#[test]
fn failed_composite_mutation_and_validation_still_counts_as_progress() {
    assert!(tool_execution_made_state_progress(
        ToolInteractionKind::MutationWithValidation,
        true
    ));
    assert!(!tool_execution_made_state_progress(
        ToolInteractionKind::Validation,
        true
    ));
    assert!(tool_execution_made_state_progress(
        ToolInteractionKind::Mutation,
        true
    ));
}
