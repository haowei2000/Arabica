use super::*;

#[tokio::test]
async fn memory_read_hydrates_exact_archived_evidence_without_using_the_runner() {
    #[derive(Debug, Default)]
    struct MemoryReadModel {
        requests: Vec<ModelRunRequest>,
    }

    impl ModelProvider for MemoryReadModel {
        async fn complete(
            &mut self,
            request: ModelRunRequest,
        ) -> Result<ModelRunResult, ProviderError> {
            self.requests.push(request);
            if self.requests.len() == 1 {
                return Ok(ModelRunResult {
                    final_output: None,
                    prepared_request: None,
                    response: Some(arabica_model::RuntimeResponse {
                        items: vec![RuntimeItem::ToolCall(ToolCallItem {
                            id: None,
                            call_id: "memory-call".to_owned(),
                            name: MEMORY_READ_TOOL_NAME.to_owned(),
                            arguments: serde_json::json!({
                                "path": "m/test.json"
                            }),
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

    let session_id = SessionId::new("session-1");
    let workspace_id = WorkspaceId::new("workspace-1");
    let run_id = RunId::new("run-1");
    let exact_evidence = r#"[{"event":"exact"}]"#;
    let mut runtime = CoreRuntime::new(MemoryReadModel::default(), NoopRunner);
    runtime
        .open_session(&session_id, &workspace_id)
        .expect("runtime session opens");
    runtime
        .session_memory_mut(&session_id)
        .expect("session memory exists")
        .put_archive(
            "m/test.json",
            exact_evidence.to_owned(),
            stable_content_hash(exact_evidence),
        )
        .expect("archive write succeeds");

    let events = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "recover the evidence".to_owned(),
        },
    )
    .await
    .expect("message succeeds");

    assert!(events.iter().any(|event| matches!(
        event,
        Event::ToolCallCompleted {
            call_id,
            result,
            is_error: false,
            ..
        } if call_id == "memory-call" && result == exact_evidence
    )));
    let second_request = &runtime.model().requests[1];
    assert!(matches!(
        second_request
            .continuation
            .iter()
            .collect::<Vec<_>>()
            .as_slice(),
        [RuntimeItem::ToolCall(call), RuntimeItem::ToolResult(result)]
            if call.name == MEMORY_READ_TOOL_NAME
                && result.content == vec![ContentBlock::text(exact_evidence)]
    ));
    assert!(
        second_request
            .tools
            .iter()
            .any(|tool| tool.name == MEMORY_READ_TOOL_NAME)
    );
}

#[test]
fn memory_search_returns_paths_without_eagerly_hydrating_content() {
    let mut memory = LongMemoryManager::default();
    memory
        .put_archive(
            "m/tool/cargo/test-failure.json",
            "cargo test failed with unique_symbol_42".to_owned(),
            stable_content_hash("cargo test failed with unique_symbol_42"),
        )
        .expect("archive insert succeeds");
    let result = memory_search_result(
        &memory,
        &ToolCallItem {
            id: None,
            call_id: "search-call".to_owned(),
            name: MEMORY_SEARCH_TOOL_NAME.to_owned(),
            arguments: serde_json::json!({"query": "unique_symbol_42"}),
            provider_state: None,
        },
    );
    let text = tool_result_text(&result);
    assert!(!result.is_error);
    assert!(text.contains("m/tool/cargo/test-failure.json"));
    assert!(!text.contains("cargo test failed"));
}

#[tokio::test]
async fn model_provider_failure_becomes_a_terminal_protocol_event() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = RecordingModel {
        request: None,
        result: Err(ProviderError::new("unavailable")),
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
    .expect("provider failures are normalized");

    assert_eq!(events[0], Event::RunStarted);
    assert!(matches!(
        events.last(),
        Some(Event::RunFailed { message }) if message.contains("unavailable")
    ));
}

#[tokio::test]
async fn lifecycle_releases_session_state_but_keeps_workspace_long_memory() {
    let source = SessionId::new("source");
    let target = SessionId::new("target");
    let workspace_id = WorkspaceId::new("workspace-1");
    let mut runtime = CoreRuntime::new(EchoModel::default(), NoopRunner);
    runtime
        .open_session(&source, &workspace_id)
        .expect("source opens");
    handle(
        &mut runtime,
        &source,
        None,
        &[],
        &Command::ContextUpdate {
            path: "memory/shared".to_owned(),
            content: "durable".to_owned(),
        },
    )
    .await
    .expect("long memory update succeeds");
    runtime
        .fork_session(&source, &target)
        .expect("target forks");

    assert_eq!(
        runtime
            .fork_session(&source, &target)
            .expect_err("existing target is rejected")
            .kind(),
        RuntimeErrorKind::TargetSessionAlreadyOpen
    );
    runtime.close_session(&source).expect("source closes");
    assert!(!runtime.is_session_open(&source));
    assert!(runtime.is_session_open(&target));
    assert_eq!(
        runtime
            .long_memory(&workspace_id)
            .expect("workspace long memory survives")
            .read("memory/shared", DisclosureLevel::Detail)
            .expect("valid path")
            .expect("entry exists")
            .content,
        "durable"
    );
    assert_eq!(
        handle(
            &mut runtime,
            &source,
            None,
            &[],
            &Command::ContextSearch {
                query: String::new(),
            },
        )
        .await
        .expect_err("closed runtime session rejects work")
        .kind(),
        RuntimeErrorKind::SessionNotOpen
    );
}

#[test]
fn restore_session_replays_context_updates_in_order() {
    let session_id = SessionId::new("session-1");
    let workspace_id = WorkspaceId::new("workspace-1");
    let mut runtime = CoreRuntime::new(EchoModel::default(), NoopRunner);
    let history = vec![
        history_event(
            1,
            Event::ContextUpdated {
                entry: ContextEntry {
                    path: "notes/a".to_owned(),
                    content: "first".to_owned(),
                },
            },
        ),
        history_event(
            2,
            Event::ContextUpdated {
                entry: ContextEntry {
                    path: "notes/a".to_owned(),
                    content: "second".to_owned(),
                },
            },
        ),
    ];
    runtime
        .restore_session(&session_id, &workspace_id, &history)
        .expect("restore succeeds");

    assert_eq!(
        runtime
            .long_memory(&workspace_id)
            .expect("long memory reopened")
            .read("notes/a", DisclosureLevel::Detail)
            .expect("valid path")
            .expect("entry exists")
            .content,
        "second",
        "the later update in history must win, not the earlier one"
    );
}

#[test]
fn restore_session_replays_a_later_delete_over_an_earlier_update() {
    let session_id = SessionId::new("session-1");
    let workspace_id = WorkspaceId::new("workspace-1");
    let mut runtime = CoreRuntime::new(EchoModel::default(), NoopRunner);
    let history = vec![
        history_event(
            1,
            Event::ContextUpdated {
                entry: ContextEntry {
                    path: "notes/a".to_owned(),
                    content: "first".to_owned(),
                },
            },
        ),
        history_event(
            2,
            Event::ContextDeleted {
                path: "notes/a".to_owned(),
            },
        ),
    ];
    runtime
        .restore_session(&session_id, &workspace_id, &history)
        .expect("restore succeeds");

    assert_eq!(
        runtime
            .long_memory(&workspace_id)
            .expect("long memory reopened")
            .read("notes/a", DisclosureLevel::Detail)
            .expect("valid path"),
        None,
        "the delete must remove the entry the earlier update wrote"
    );
}

#[test]
fn restore_session_does_not_replay_into_a_workspace_another_session_already_populated() {
    let workspace_id = WorkspaceId::new("workspace-1");
    let mut runtime = CoreRuntime::new(EchoModel::default(), NoopRunner);
    // A session already live in this workspace, with state that did not
    // come from any restore.
    runtime
        .open_session(&SessionId::new("live-session"), &workspace_id)
        .expect("live session opens");
    runtime
        .long_memory
        .get_mut(&workspace_id)
        .expect("workspace long memory exists")
        .update("notes/a".to_owned(), "from the live session".to_owned())
        .expect("update succeeds");

    // Restoring a second, unrelated session into the same workspace,
    // whose own history would overwrite that entry if replayed.
    let history = vec![history_event(
        1,
        Event::ContextUpdated {
            entry: ContextEntry {
                path: "notes/a".to_owned(),
                content: "from the restored session's stale history".to_owned(),
            },
        },
    )];
    runtime
        .restore_session(&SessionId::new("restored-session"), &workspace_id, &history)
        .expect("restore succeeds");

    assert_eq!(
        runtime
            .long_memory(&workspace_id)
            .expect("workspace long memory exists")
            .read("notes/a", DisclosureLevel::Detail)
            .expect("valid path")
            .expect("entry exists")
            .content,
        "from the live session",
        "a second session's restore must not roll back state the workspace's first session already established"
    );
}

#[tokio::test]
async fn cancellation_requires_matching_active_run() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let other_run_id = RunId::new("run-2");
    let mut model = RecordingModel::successful();
    model.cancel_result = Ok(false);
    let mut runtime = CoreRuntime::new(model, NoopRunner);
    runtime
        .open_session(&session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");

    assert_eq!(
        handle(
            &mut runtime,
            &session_id,
            Some(&other_run_id),
            &[],
            &Command::RunCancel {
                run_id: run_id.clone(),
            },
        )
        .await
        .expect_err("mismatched run ids are rejected")
        .kind(),
        RuntimeErrorKind::MismatchedRunId
    );
    assert_eq!(
        handle(
            &mut runtime,
            &session_id,
            Some(&run_id),
            &[],
            &Command::RunCancel {
                run_id: run_id.clone(),
            },
        )
        .await
        .expect_err("inactive runner run is rejected")
        .kind(),
        RuntimeErrorKind::RunNotActive
    );
}
