use super::*;

#[tokio::test]
async fn runtime_resolves_memory_before_calling_model_provider() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = RecordingModel::successful();
    let mut runtime = CoreRuntime::new(model, NoopRunner);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");
    handle(
        &mut runtime,
        &session_id,
        None,
        &[],
        &Command::ContextUpdate {
            path: "/knowledge/design/".to_owned(),
            content: "protocol first".to_owned(),
        },
    )
    .await
    .expect("context update succeeds");
    handle(
        &mut runtime,
        &session_id,
        None,
        &[],
        &Command::ContextSetDisclosure {
            level: DisclosureLevel::Glance,
        },
    )
    .await
    .expect("disclosure update succeeds");

    let history = vec![history_event(
        1,
        Event::MessageAccepted {
            images: Vec::new(),
            content: "earlier".to_owned(),
        },
    )];
    handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &history,
        &Command::MessageSend {
            images: Vec::new(),
            content: "continue".to_owned(),
        },
    )
    .await
    .expect("message succeeds");

    let request = runtime
        .model()
        .request
        .as_ref()
        .expect("model provider received request");
    assert_eq!(request.disclosure, DisclosureLevel::Glance);
    assert_eq!(
        request.long_memory,
        vec![ContextEntry {
            path: "knowledge/design".to_owned(),
            content: "protocol first".to_owned(),
        }]
    );
    assert_eq!(
        request.short_memory,
        vec![ShortMemoryEntry {
            source_event_ids: vec!["event-1".to_owned()],
            sequence: 1,
            item: ShortMemoryItem::UserMessage {
                images: Vec::new(),
                content: "earlier".to_owned(),
            },
        }]
    );
}

#[tokio::test]
async fn runner_output_order_is_preserved() {
    #[derive(Debug, Default)]
    struct ToolCallingModel {
        step: u8,
    }

    impl ModelProvider for ToolCallingModel {
        async fn complete(
            &mut self,
            _request: ModelRunRequest,
        ) -> Result<ModelRunResult, ProviderError> {
            self.step += 1;
            if self.step == 1 {
                return Ok(ModelRunResult {
                    final_output: None,
                    prepared_request: None,
                    response: Some(arabica_model::RuntimeResponse {
                        items: vec![RuntimeItem::ToolCall(arabica_model::ToolCallItem {
                            id: None,
                            call_id: "call-1".to_owned(),
                            name: "test_tool".to_owned(),
                            arguments: serde_json::json!({}),
                            provider_state: None,
                        })],
                        finish_reason: Some(arabica_model::FinishReason::ToolCalls),
                        usage: arabica_model::RuntimeUsage::default(),
                        provider_state: None,
                    }),
                });
            }
            Ok(ModelRunResult {
                final_output: Some("done".to_owned()),
                prepared_request: None,
                response: None,
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
            Ok(false)
        }
    }

    #[derive(Debug, Default)]
    struct OutputRunner;

    impl RunnerEnvironment for OutputRunner {
        async fn execute(
            &mut self,
            request: ToolExecutionRequest,
        ) -> Result<ToolExecutionResult, RunnerError> {
            Ok(ToolExecutionResult {
                result: ToolResultItem {
                    id: None,
                    call_id: request.call.call_id,
                    name: Some(request.call.name),
                    content: vec![ContentBlock::text("ok")],
                    is_error: false,
                },
                output: vec![
                    RunnerOutput::Stdout("one".to_owned()),
                    RunnerOutput::Stderr("two".to_owned()),
                    RunnerOutput::Stdout("three".to_owned()),
                ],
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
            Ok(false)
        }
    }

    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut runtime = CoreRuntime::new(ToolCallingModel::default(), OutputRunner);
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
    .expect("message succeeds");

    let command_outputs = events
        .iter()
        .filter(|event| matches!(event, Event::CommandOutput { .. }))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        command_outputs,
        vec![
            Event::CommandOutput {
                stream: OutputStream::Stdout,
                chunk: "one".to_owned(),
            },
            Event::CommandOutput {
                stream: OutputStream::Stderr,
                chunk: "two".to_owned(),
            },
            Event::CommandOutput {
                stream: OutputStream::Stdout,
                chunk: "three".to_owned(),
            },
        ]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ToolCallClassified {
            call_id,
            kind: arabica_protocol::ToolInteractionKind::Generic,
        } if call_id == "call-1"
    )));
}

#[tokio::test]
async fn repeated_successful_validation_is_reused_then_blocked_without_runner_reexecution() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct RepeatingValidationModel {
        step: usize,
    }

    impl ModelProvider for RepeatingValidationModel {
        async fn complete(
            &mut self,
            _request: ModelRunRequest,
        ) -> Result<ModelRunResult, ProviderError> {
            self.step += 1;
            Ok(ModelRunResult {
                final_output: None,
                prepared_request: None,
                response: Some(arabica_model::RuntimeResponse {
                    items: vec![RuntimeItem::ToolCall(ToolCallItem {
                        id: None,
                        call_id: format!("validation-call-{}", self.step),
                        name: "validate".to_owned(),
                        arguments: serde_json::json!({"suite": "all"}),
                        provider_state: None,
                    })],
                    finish_reason: Some(FinishReason::ToolCalls),
                    usage: arabica_model::RuntimeUsage::default(),
                    provider_state: None,
                }),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
            Ok(false)
        }
    }

    #[derive(Debug)]
    struct CountingValidationRunner {
        executions: Arc<AtomicUsize>,
    }

    impl RunnerEnvironment for CountingValidationRunner {
        fn classify(&self, _call: &ToolCallItem) -> ToolInteractionKind {
            ToolInteractionKind::Validation
        }

        async fn execute(
            &mut self,
            request: ToolExecutionRequest,
        ) -> Result<ToolExecutionResult, RunnerError> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolExecutionResult {
                result: ToolResultItem {
                    id: None,
                    call_id: request.call.call_id,
                    name: Some(request.call.name),
                    content: vec![ContentBlock::text("18 passed")],
                    is_error: false,
                },
                output: Vec::new(),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
            Ok(false)
        }
    }

    for strategy in [
        RuntimeCompactionStrategy::Disabled,
        RuntimeCompactionStrategy::FileBackedGc,
    ] {
        let executions = Arc::new(AtomicUsize::new(0));
        let mut runtime = CoreRuntime::new(
            RepeatingValidationModel::default(),
            CountingValidationRunner {
                executions: executions.clone(),
            },
        );
        runtime.set_compaction_strategy(strategy);
        runtime.set_max_model_steps_per_run(8);
        let session_id = SessionId::new(format!("session-{strategy:?}"));
        let run_id = RunId::new(format!("run-{strategy:?}"));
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
                content: "run validation".to_owned(),
            },
        )
        .await
        .expect("loop guard produces terminal protocol events");

        assert_eq!(executions.load(Ordering::SeqCst), 1, "{strategy:?}");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::ToolCallReused { .. }))
                .count(),
            1,
            "{strategy:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::ToolCallLoopBlocked { .. }))
                .count(),
            2,
            "{strategy:?}"
        );
        assert!(
            matches!(
                events.last(),
                Some(Event::RunFailed { message }) if message.starts_with("tool_loop_detected:")
            ),
            "{strategy:?}"
        );
    }
}

#[tokio::test]
async fn varying_inspections_trip_the_no_progress_guard() {
    #[derive(Debug, Default)]
    struct VaryingInspectionModel {
        step: usize,
    }

    impl ModelProvider for VaryingInspectionModel {
        async fn complete(
            &mut self,
            _request: ModelRunRequest,
        ) -> Result<ModelRunResult, ProviderError> {
            self.step += 1;
            Ok(ModelRunResult {
                final_output: None,
                prepared_request: None,
                response: Some(arabica_model::RuntimeResponse {
                    items: vec![RuntimeItem::ToolCall(ToolCallItem {
                        id: None,
                        call_id: format!("inspection-call-{}", self.step),
                        name: "inspect".to_owned(),
                        arguments: serde_json::json!({"page": self.step}),
                        provider_state: None,
                    })],
                    finish_reason: Some(FinishReason::ToolCalls),
                    usage: arabica_model::RuntimeUsage::default(),
                    provider_state: None,
                }),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
            Ok(false)
        }
    }

    #[derive(Debug, Default)]
    struct InspectionRunner;

    impl RunnerEnvironment for InspectionRunner {
        fn classify(&self, _call: &ToolCallItem) -> ToolInteractionKind {
            ToolInteractionKind::Inspection
        }

        async fn execute(
            &mut self,
            request: ToolExecutionRequest,
        ) -> Result<ToolExecutionResult, RunnerError> {
            Ok(ToolExecutionResult {
                result: ToolResultItem {
                    id: None,
                    call_id: request.call.call_id,
                    name: Some(request.call.name),
                    content: vec![ContentBlock::text("observed")],
                    is_error: false,
                },
                output: Vec::new(),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
            Ok(false)
        }
    }

    let session_id = SessionId::new("session-no-progress");
    let run_id = RunId::new("run-no-progress");
    let mut runtime = CoreRuntime::new(VaryingInspectionModel::default(), InspectionRunner);
    runtime.set_max_model_steps_per_run(10);
    runtime.set_max_model_steps_without_progress(7);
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
            content: "inspect forever".to_owned(),
        },
    )
    .await
    .expect("no-progress loop becomes terminal events");

    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::ToolCallRequested { .. }))
            .count(),
        7
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::AgentProgressAdvisory {
            model_step: 5,
            consecutive_no_progress_steps: 6,
            message,
        } if message.contains("call runtime_complete now")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::AgentLoopTerminated {
            model_step: 6,
            reason: AgentLoopTerminationReason::NoStateProgress,
            consecutive_no_progress_steps: 7,
        }
    )));
    assert!(matches!(
        events.last(),
        Some(Event::RunFailed { message }) if message.starts_with("agent_no_progress:")
    ));
}

#[test]
fn completion_advisory_distinguishes_failed_work_from_clean_validation() {
    let clean = completion_advisory_message(6, 6, 0);
    assert!(clean.contains("no tool errors"));
    assert!(clean.contains("call runtime_complete now"));

    let failed = completion_advisory_message(6, 6, 3);
    assert!(failed.contains("contained 3 tool errors"));
    assert!(failed.contains("corrective mutation, dependency, or build action"));
    assert!(failed.contains("Do not call runtime_complete"));
}

#[test]
fn blocked_tool_result_provides_actionable_recovery_guidance() {
    let call = ToolCallItem {
        id: None,
        call_id: "test-call-1".to_owned(),
        name: "grep".to_owned(),
        arguments: serde_json::json!({"pattern": "foo"}),
        provider_state: None,
    };
    let result = blocked_tool_result(&call, 2);
    assert!(result.is_error);
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("expected text content");
    };
    assert!(text.starts_with("duplicate_tool_call_blocked:"));
    assert!(text.contains("requested 2 more times"));
    assert!(text.contains("read-only loop"));
    assert!(text.contains("apply them now using mutation tools"));
    assert!(text.contains("submit completion or report your final answer"));
}

#[tokio::test]
async fn recovered_clean_advisory_window_gets_one_completion_turn_at_hard_limit() {
    #[derive(Debug, Default)]
    struct RecoveringValidationModel {
        step: usize,
    }

    impl ModelProvider for RecoveringValidationModel {
        async fn complete(
            &mut self,
            _request: ModelRunRequest,
        ) -> Result<ModelRunResult, ProviderError> {
            self.step += 1;
            let call = if self.step <= 12 {
                ToolCallItem {
                    id: None,
                    call_id: format!("validation-call-{}", self.step),
                    name: if self.step <= 6 {
                        "failing-validation".to_owned()
                    } else {
                        "clean-validation".to_owned()
                    },
                    arguments: serde_json::json!({"attempt": self.step}),
                    provider_state: None,
                }
            } else {
                ToolCallItem {
                    id: None,
                    call_id: "completion-call".to_owned(),
                    name: RUNTIME_COMPLETE_TOOL_NAME.to_owned(),
                    arguments: serde_json::json!({"summary": "validation recovered"}),
                    provider_state: None,
                }
            };
            Ok(ModelRunResult {
                final_output: None,
                prepared_request: None,
                response: Some(arabica_model::RuntimeResponse {
                    items: vec![RuntimeItem::ToolCall(call)],
                    finish_reason: Some(FinishReason::ToolCalls),
                    usage: arabica_model::RuntimeUsage::default(),
                    provider_state: None,
                }),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
            Ok(false)
        }
    }

    #[derive(Debug, Default)]
    struct RecoveringValidationRunner;

    impl RunnerEnvironment for RecoveringValidationRunner {
        fn classify(&self, _call: &ToolCallItem) -> ToolInteractionKind {
            ToolInteractionKind::Validation
        }

        async fn execute(
            &mut self,
            request: ToolExecutionRequest,
        ) -> Result<ToolExecutionResult, RunnerError> {
            let is_error = request.call.name == "failing-validation";
            Ok(ToolExecutionResult {
                result: ToolResultItem {
                    id: None,
                    call_id: request.call.call_id,
                    name: Some(request.call.name),
                    content: vec![ContentBlock::text(if is_error {
                        "failed"
                    } else {
                        "passed"
                    })],
                    is_error,
                },
                output: Vec::new(),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
            Ok(false)
        }
    }

    let session_id = SessionId::new("session-recovered-window");
    let run_id = RunId::new("run-recovered-window");
    let mut runtime = CoreRuntime::new(
        RecoveringValidationModel::default(),
        RecoveringValidationRunner,
    );
    runtime.set_max_model_steps_per_run(20);
    runtime.set_max_model_steps_without_progress(12);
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
            content: "recover validation and finish".to_owned(),
        },
    )
    .await
    .expect("recovered validation receives a completion turn");

    let advisories = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentProgressAdvisory { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(advisories.len(), 2);
    assert!(advisories[0].contains("contained 6 tool errors"));
    assert!(advisories[1].contains("no tool errors"));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::RunCompleted { output: Some(output) } if output == "validation recovered"
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AgentLoopTerminated { .. }))
    );
}

#[test]
fn state_changing_tool_invalidates_reusable_validation_and_fingerprint_is_canonical() {
    let first_arguments = serde_json::json!({"suite": "all", "options": {"b": 2, "a": 1}});
    let reordered_arguments = serde_json::json!({"options": {"a": 1, "b": 2}, "suite": "all"});
    assert_eq!(
        semantic_tool_fingerprint("validate", &first_arguments),
        semantic_tool_fingerprint("validate", &reordered_arguments)
    );

    let validation = ToolCallItem {
        id: None,
        call_id: "validation-1".to_owned(),
        name: "validate".to_owned(),
        arguments: first_arguments,
        provider_state: None,
    };
    let validation_result = ToolResultItem {
        id: None,
        call_id: validation.call_id.clone(),
        name: Some(validation.name.clone()),
        content: vec![ContentBlock::text("passed")],
        is_error: false,
    };
    let mut guard = ToolLoopGuard::default();
    guard.observe_execution(
        &validation,
        ToolInteractionKind::Validation,
        &validation_result,
    );
    assert!(matches!(
        guard.evaluate(&validation, ToolInteractionKind::Validation),
        ToolLoopDecision::Reuse { .. }
    ));

    let mutation = ToolCallItem {
        id: None,
        call_id: "mutation-1".to_owned(),
        name: "write".to_owned(),
        arguments: serde_json::json!({"path": "src/lib.rs"}),
        provider_state: None,
    };
    guard.observe_execution(
        &mutation,
        ToolInteractionKind::Mutation,
        &ToolResultItem {
            id: None,
            call_id: mutation.call_id.clone(),
            name: Some(mutation.name.clone()),
            content: vec![ContentBlock::text("written")],
            is_error: false,
        },
    );
    assert!(matches!(
        guard.evaluate(&validation, ToolInteractionKind::Validation),
        ToolLoopDecision::Execute
    ));
}

#[test]
fn failed_read_only_calls_remain_retryable() {
    let call = ToolCallItem {
        id: None,
        call_id: "validation-error".to_owned(),
        name: "validate".to_owned(),
        arguments: serde_json::json!({"suite": "all"}),
        provider_state: None,
    };
    let failed = ToolResultItem {
        id: None,
        call_id: call.call_id.clone(),
        name: Some(call.name.clone()),
        content: vec![ContentBlock::text("timed out")],
        is_error: true,
    };
    let mut guard = ToolLoopGuard::default();

    guard.observe_execution(&call, ToolInteractionKind::Validation, &failed);

    assert!(matches!(
        guard.evaluate(&call, ToolInteractionKind::Validation),
        ToolLoopDecision::Execute
    ));
}
