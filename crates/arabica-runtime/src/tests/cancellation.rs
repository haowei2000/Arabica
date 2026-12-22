use super::*;

#[tokio::test]
async fn step_limit_emits_one_failure_after_the_final_tool_result() {
    let session_id = SessionId::new("session-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_response(
            "validate-1",
            "validate",
            serde_json::json!({}),
        )]),
    };
    let mut runtime = opened(model, SuccessfulValidationRunner, &session_id);
    runtime.set_max_model_steps_per_run(1);
    let events = handle_controlled(
        &mut runtime,
        &session_id,
        &RunId::new("run-1"),
        &RunControl::default(),
        None,
    )
    .await;
    assert!(matches!(
        events.as_slice(),
        [
            ..,
            Event::ToolCallCompleted {
                is_error: false,
                ..
            },
            Event::AgentLoopTerminated {
                model_step: 1,
                reason: AgentLoopTerminationReason::ModelStepLimit,
                ..
            },
            Event::RunFailed { .. },
        ]
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                Event::RunFailed { .. } | Event::RunCompleted { .. } | Event::RunCancelled
            ))
            .count(),
        1
    );
}

#[tokio::test]
async fn an_uncancelled_control_changes_nothing() {
    // A cancellation handle that is never signalled must leave the run's
    // semantic events identical to a run without control: recorded campaigns and
    // hosts that attach control unconditionally both depend on it.
    let script = || SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("validate-1", "validate", serde_json::json!({})),
            text_response("done"),
        ]),
    };
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");

    let mut plain = opened(script(), SuccessfulValidationRunner, &session_id);
    let expected = handle(
        &mut plain,
        &session_id,
        Some(&run_id),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "do the task".to_owned(),
        },
    )
    .await
    .expect("the uncontrolled run is handled");

    let mut controlled = opened(script(), SuccessfulValidationRunner, &session_id);
    let control = RunControl {
        cancellation: Some(RunCancellation::new()),

        ..Default::default()
    };
    let events = handle_controlled(&mut controlled, &session_id, &run_id, &control, None).await;

    // Wall-clock durations vary between otherwise identical runs.
    let normalize_timing = |mut events: Vec<Event>| {
        for event in &mut events {
            if let Event::ModelCallObserved { elapsed_ms, .. } = event {
                *elapsed_ms = 0;
            }
        }
        events
    };
    assert_eq!(normalize_timing(events.clone()), normalize_timing(expected));
    assert!(matches!(events.last(), Some(Event::RunCompleted { .. })));
}

#[tokio::test]
async fn a_run_cancelled_before_it_starts_never_calls_the_model() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut runtime = opened(HangingModel::default(), NoopRunner, &session_id);
    let cancellation = RunCancellation::new();
    cancellation.cancel();
    let control = RunControl {
        cancellation: Some(cancellation),

        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert!(matches!(
        events.as_slice(),
        [
            Event::RunStarted,
            Event::MessageAccepted { .. },
            Event::ContextRunResolved { .. },
            Event::RunCancelled
        ]
    ));
}

#[tokio::test]
async fn cancelling_during_the_model_call_aborts_it() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let mut runtime = opened(HangingModel::default(), NoopRunner, &session_id);
    let control = RunControl {
        cancellation: Some(RunCancellation::new()),

        ..Default::default()
    };
    let events = handle_controlled(
        &mut runtime,
        &session_id,
        &run_id,
        &control,
        Some(std::time::Duration::from_millis(20)),
    )
    .await;

    assert!(matches!(events.last(), Some(Event::RunCancelled)));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ModelCallObserved {
            outcome: ModelCallOutcome::Cancelled,
            usage: None,
            ..
        }
    )));
    assert!(
        runtime.model().cancelled,
        "the provider is told to clean up"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ModelRequestPrepared { .. })),
        "an aborted call recorded a completed request"
    );
}

#[tokio::test]
async fn cancelling_during_tool_execution_still_completes_the_call() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_response("call-1", "inspect", serde_json::json!({}))]),
    };
    let mut runtime = opened(model, HangingRunner::default(), &session_id);
    let control = RunControl {
        cancellation: Some(RunCancellation::new()),

        ..Default::default()
    };
    let events = handle_controlled(
        &mut runtime,
        &session_id,
        &run_id,
        &control,
        Some(std::time::Duration::from_millis(20)),
    )
    .await;

    assert_every_requested_call_completed(&events);
    let completion = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallCompleted {
                call_id,
                result,
                is_error,
                ..
            } => Some((call_id.clone(), result.clone(), *is_error)),
            _ => None,
        })
        .expect("the interrupted call is completed");
    assert_eq!(
        completion,
        ("call-1".to_owned(), CANCELLED_TOOL_RESULT.to_owned(), true)
    );
    assert!(matches!(events.last(), Some(Event::RunCancelled)));
    assert!(runtime.runner().cancelled, "the runner is told to clean up");
}

#[tokio::test]
async fn cancelling_between_tool_calls_requests_no_further_call() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let call = |call_id: &str| {
        RuntimeItem::ToolCall(ToolCallItem {
            id: None,
            call_id: call_id.to_owned(),
            name: "inspect".to_owned(),
            arguments: serde_json::json!({}),
            provider_state: None,
        })
    };
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([ModelRunResult {
            final_output: None,
            prepared_request: None,
            response: Some(arabica_model::RuntimeResponse {
                items: vec![call("call-a"), call("call-b")],
                finish_reason: Some(FinishReason::ToolCalls),
                usage: arabica_model::RuntimeUsage::default(),
                provider_state: None,
            }),
        }]),
    };
    let cancellation = RunCancellation::new();
    let runner = CancellingRunner {
        cancellation: cancellation.clone(),
        executed: Vec::new(),
    };
    let mut runtime = opened(model, runner, &session_id);
    let control = RunControl {
        cancellation: Some(cancellation),

        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert_eq!(runtime.runner().executed, vec!["call-a".to_owned()]);
    assert_every_requested_call_completed(&events);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::ToolCallRequested { call_id, .. } if call_id == "call-b"
        )),
        "the second call was requested after cancellation"
    );
    assert!(matches!(events.last(), Some(Event::RunCancelled)));
}
