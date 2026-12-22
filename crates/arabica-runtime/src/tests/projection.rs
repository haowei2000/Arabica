use super::*;

#[tokio::test]
async fn active_run_reprojects_closed_tools_without_continuation_history() {
    #[derive(Debug, Default)]
    struct SequencedToolModel {
        requests: Vec<ModelRunRequest>,
    }

    impl ModelProvider for SequencedToolModel {
        async fn complete(
            &mut self,
            request: ModelRunRequest,
        ) -> Result<ModelRunResult, ProviderError> {
            self.requests.push(request);
            let step = self.requests.len();
            if step <= 3 {
                return Ok(ModelRunResult {
                    final_output: None,
                    prepared_request: None,
                    response: Some(arabica_model::RuntimeResponse {
                        items: vec![RuntimeItem::ToolCall(arabica_model::ToolCallItem {
                            id: None,
                            call_id: format!("call-{step}"),
                            name: "test_tool".to_owned(),
                            arguments: serde_json::json!({"step": step}),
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
    struct LargeResultRunner;

    impl RunnerEnvironment for LargeResultRunner {
        async fn execute(
            &mut self,
            request: ToolExecutionRequest,
        ) -> Result<ToolExecutionResult, RunnerError> {
            Ok(ToolExecutionResult {
                result: ToolResultItem {
                    id: None,
                    call_id: request.call.call_id,
                    name: Some(request.call.name),
                    content: vec![ContentBlock::text("x".repeat(5_000))],
                    is_error: false,
                },
                output: Vec::new(),
            })
        }

        async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
            Ok(false)
        }
    }

    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut runtime = CoreRuntime::with_short_memory_policy(
        SequencedToolModel::default(),
        LargeResultRunner,
        ShortMemoryPolicy::batch_only(0),
    );
    runtime.set_compaction_strategy(RuntimeCompactionStrategy::PointerGc);
    runtime.set_pointer_gc_checkpoint_batches(2);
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
    .expect("message succeeds");

    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::MessageAccepted { .. }))
            .count(),
        1
    );
    let requests = &runtime.model().requests;
    assert_eq!(requests.len(), 4);
    assert!(requests[0].run_memory.is_empty());
    assert!(requests[0].continuation.is_empty());
    assert!(matches!(
        requests[1]
            .continuation
            .iter()
            .collect::<Vec<_>>()
            .as_slice(),
        [RuntimeItem::ToolCall(call), RuntimeItem::ToolResult(result)]
            if call.call_id == "call-1" && result.call_id == "call-1"
    ));
    assert!(requests[1].run_memory.iter().all(|entry| !matches!(
        entry.item,
        ShortMemoryItem::ToolCall(_) | ShortMemoryItem::ToolResult(_)
    )));
    assert!(
        requests[2]
            .run_memory
            .iter()
            .all(|entry| !matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    assert!(
        requests[2]
            .continuation
            .iter()
            .any(|item| matches!(item, RuntimeItem::ToolCall(call) if call.call_id == "call-2"))
    );
    assert!(
        requests[2].continuation.iter().any(
            |item| matches!(item, RuntimeItem::ToolResult(result) if result.call_id == "call-2")
        )
    );
    assert_eq!(
        requests[3]
            .run_memory
            .iter()
            .filter(|entry| matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
            .count(),
        2
    );
    assert!(
        requests[3]
            .continuation
            .iter()
            .any(|item| matches!(item, RuntimeItem::ToolCall(call) if call.call_id == "call-3"))
    );
    assert_eq!(
        runtime
            .long_memory(&WorkspaceId::new("workspace-1"))
            .expect("workspace memory exists")
            .archived_count()
            .expect("archive count succeeds"),
        2
    );
}

/// A model whose scripted responses are consumed one per call, shared
/// across multiple separate `handle()` invocations (multiple runs) so a
/// second turn's request can be inspected after a first turn completed.
#[derive(Debug, Default)]
struct MultiTurnModel {
    requests: Vec<ModelRunRequest>,
    results: VecDeque<ModelRunResult>,
}

impl ModelProvider for MultiTurnModel {
    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        self.requests.push(request);
        self.results
            .pop_front()
            .ok_or_else(|| ProviderError::new("test model has no response"))
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
        Ok(false)
    }
}

/// Every tool call succeeds and also reports one line of command output,
/// exactly like `arabica-runner`'s read_file/write_file/list_dir/grep
/// tools do today (each maps its one success value to one
/// `RunnerOutput::Stdout`, see `crates/arabica-runner/src/lib.rs`'s
/// `ToolRun::text`). This is the ordinary case, not a contrived one.
#[derive(Debug, Default)]
struct ToolWithOutputRunner;

impl RunnerEnvironment for ToolWithOutputRunner {
    async fn execute(
        &mut self,
        request: ToolExecutionRequest,
    ) -> Result<ToolExecutionResult, RunnerError> {
        Ok(ToolExecutionResult {
            result: ToolResultItem {
                id: None,
                call_id: request.call.call_id,
                name: Some(request.call.name),
                content: vec![ContentBlock::text("wrote 5 bytes to note.txt")],
                is_error: false,
            },
            output: vec![RunnerOutput::Stdout("wrote 5 bytes to note.txt".to_owned())],
        })
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
        Ok(false)
    }
}

/// Run one Command directly against `RuntimeEngine::handle`, returning
/// every canonical envelope (not just the client-visible subset `handle()`
/// returns) so it can be replayed as prior history for a later run.
async fn handle_capturing_history<M: ModelProvider, R: RunnerEnvironment>(
    runtime: &mut CoreRuntime<M, R>,
    session_id: &SessionId,
    run_id: &RunId,
    history: &[EventEnvelope],
    command: &Command,
) -> Vec<EventEnvelope> {
    let mut event_log = TestEventLog::new(history, session_id, Some(run_id));
    RuntimeEngine::handle(runtime, session_id, Some(run_id), &mut event_log, command)
        .await
        .expect("the run is handled");
    event_log.history
}

/// Whether the first `Message(role)` immediately follows a `ToolCall` and
/// immediately precedes the `ToolResult` for the same call, which is what
/// every OpenAI-compatible Chat encoder requires: a `tool` message must
/// come directly after the assistant message containing its `tool_calls`
/// entry, with nothing between them.
fn tool_call_and_result_are_adjacent(items: &[RuntimeItem]) -> bool {
    let Some(call_index) = items
        .iter()
        .position(|item| matches!(item, RuntimeItem::ToolCall(_)))
    else {
        return true; // nothing to check
    };
    matches!(items.get(call_index + 1), Some(RuntimeItem::ToolResult(_)))
}

#[tokio::test]
async fn policy_projection_keeps_past_tool_pair_provider_valid() {
    let session_id = SessionId::new("session-1");
    let run_1 = RunId::new("run-1");
    let run_2 = RunId::new("run-2");
    let model = MultiTurnModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response(
                "call-1",
                "write_file",
                serde_json::json!({"path": "note.txt"}),
            ),
            text_response("turn one complete"),
            text_response("turn two complete"),
        ]),
    };
    let mut runtime = opened(model, ToolWithOutputRunner, &session_id);
    let first = handle_capturing_history(
        &mut runtime,
        &session_id,
        &run_1,
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "write note.txt".to_owned(),
        },
    )
    .await;
    handle_capturing_history(
        &mut runtime,
        &session_id,
        &run_2,
        &first,
        &Command::MessageSend {
            images: Vec::new(),
            content: "what changed?".to_owned(),
        },
    )
    .await;
    let items = &runtime.model().requests[2].short_memory;
    let call_index = items
        .iter()
        .position(|entry| matches!(entry.item, ShortMemoryItem::ToolCall(_)))
        .expect("past tool call remains visible");
    assert!(
        matches!(items[call_index + 1].item, ShortMemoryItem::ToolResult(_)),
        "a tool result must immediately follow its call in Policy projection"
    );
}

#[test]
fn policy_projection_drops_orphans_and_keeps_multiple_completed_pairs() {
    let session_id = SessionId::new("session-1");
    let old_run = RunId::new("run-1");
    let current_run = RunId::new("run-2");
    let mut log = TestEventLog::new(&[], &session_id, Some(&old_run));
    for call_id in ["call-1", "call-2"] {
        log.append(Event::ToolCallRequested {
            call_id: call_id.to_owned(),
            name: "read_file".to_owned(),
            arguments: serde_json::json!({"path": "note.txt"}),
            provider_state: None,
        });
        log.append(Event::CommandOutput {
            stream: arabica_protocol::OutputStream::Stdout,
            chunk: "contents".to_owned(),
        });
        log.append(Event::ToolCallCompleted {
            call_id: call_id.to_owned(),
            name: "read_file".to_owned(),
            result: "contents".to_owned(),
            is_error: false,
        });
    }
    log.append(Event::ToolCallRequested {
        call_id: "orphan".to_owned(),
        name: "shell".to_owned(),
        arguments: serde_json::json!({"command": "true"}),
        provider_state: None,
    });
    log.append(Event::RunFailed {
        message: "runner stopped".to_owned(),
    });
    let projected = ShortMemoryProjector::materialize_for_model_step(
        &log.history,
        &current_run,
        &HashSet::new(),
        &ShortMemoryPolicy::default(),
    );
    let entries = provider_safe_policy_entries(
        projected.entries,
        &log.history,
        &projected.batches,
        &current_run,
    );
    let calls = entries
        .iter()
        .filter_map(|entry| match &entry.item {
            ShortMemoryItem::ToolCall(call) => Some(call.call_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(calls, ["call-1", "call-2"]);
    for (index, entry) in entries.iter().enumerate() {
        if let ShortMemoryItem::ToolCall(call) = &entry.item {
            assert!(
                matches!(entries[index + 1].item, ShortMemoryItem::ToolResult(ref result) if result.call_id == call.call_id)
            );
        }
    }
}

#[tokio::test]
async fn a_tool_call_and_its_result_stay_adjacent_across_turns() {
    // This pins the fix for B4 from the CLI extension plan. Written
    // first against the DEFAULT short memory policy, it FAILED: a tool
    // call from an EARLIER, completed run is still within its TTL on the
    // very next turn and is therefore materialized with `LoadAll`, which
    // expands every event in its batch -- including the `command.output`
    // event every successful tool call records. That becomes a `system`
    // message sitting between the assistant's `tool_calls` message and the
    // matching `tool` result message, which an OpenAI-compatible encoder
    // cannot repair by reordering; the request would very likely be
    // rejected. `HistoryProjection::ExactTranscript` fixes this by
    // reconstructing a past run's exchange directly from its typed
    // `model.response.item` and `tool.call.completed` Events instead of
    // expanding the batch event-by-event.
    let session_id = SessionId::new("session-1");
    let run_1 = RunId::new("run-1");
    let run_2 = RunId::new("run-2");

    let model = MultiTurnModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response(
                "call-1",
                "write_file",
                serde_json::json!({"path": "note.txt"}),
            ),
            text_response("turn one complete"),
            text_response("turn two complete"),
        ]),
    };
    let mut runtime = opened(model, ToolWithOutputRunner, &session_id);
    runtime.set_history_projection(HistoryProjection::ExactTranscript);

    let turn_one_history = handle_capturing_history(
        &mut runtime,
        &session_id,
        &run_1,
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "please update note.txt".to_owned(),
        },
    )
    .await;

    handle_capturing_history(
        &mut runtime,
        &session_id,
        &run_2,
        &turn_one_history,
        &Command::MessageSend {
            images: Vec::new(),
            content: "thanks, what did you change".to_owned(),
        },
    )
    .await;

    // The third request is the one built for turn two: the first two
    // requests belong to turn one (a tool-calling step, then the step that
    // returned the final text).
    let second_turn_request = &runtime.model().requests[2];
    let items = second_turn_request
        .short_memory
        .iter()
        .filter_map(|entry| match &entry.item {
            ShortMemoryItem::ToolCall(call) => Some(RuntimeItem::ToolCall(call.clone())),
            ShortMemoryItem::ToolResult(result) => Some(RuntimeItem::ToolResult(result.clone())),
            ShortMemoryItem::Observation { .. } => Some(RuntimeItem::Message(MessageItem::text(
                RuntimeRole::System,
                "observation placeholder",
            ))),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(
        tool_call_and_result_are_adjacent(&items),
        "a tool.call.completed's ShortMemoryItem::ToolResult must sit immediately after its ShortMemoryItem::ToolCall; nothing may be materialized between them, or an OpenAI-compatible encoder will see an assistant tool_calls message with no immediately following tool message"
    );
}

#[tokio::test]
async fn exact_transcript_is_rejected_alongside_a_compaction_strategy() {
    // ExactTranscript bypasses the same TTL/batch projection PointerGC
    // and FileBackedGC operate on for past runs, so the combination is
    // rejected before a run starts rather than silently favoring one
    // setting over the other.
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut runtime = opened(
        SequencedModel {
            requests: Vec::new(),
            results: VecDeque::new(),
        },
        CountingRunner::default(),
        &session_id,
    );
    runtime.set_history_projection(HistoryProjection::ExactTranscript);
    runtime.set_compaction_strategy(RuntimeCompactionStrategy::PointerGc);

    let error = handle(
        &mut runtime,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "do the task".to_owned(),
        },
    )
    .await
    .expect_err("the combination must be rejected");

    assert_eq!(error.kind(), RuntimeErrorKind::InvalidConfiguration);
    // Nothing may have been appended for a Command that was never valid.
    assert!(runtime.model().requests.is_empty());
}
