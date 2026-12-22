use super::*;

#[test]
fn rule_for_falls_back_to_the_default() {
    let mut policy = ToolPermissionPolicy {
        default: ToolPermissionRule::Ask,
        by_tool: BTreeMap::new(),
        argument_rules: Vec::new(),
    };
    assert_eq!(
        policy.rule_for("shell", &serde_json::Value::Null),
        ToolPermissionRule::Ask
    );
    policy
        .by_tool
        .insert("read_file".to_owned(), ToolPermissionRule::Allow);
    assert_eq!(
        policy.rule_for("read_file", &serde_json::Value::Null),
        ToolPermissionRule::Allow
    );
    assert_eq!(
        policy.rule_for("shell", &serde_json::Value::Null),
        ToolPermissionRule::Ask
    );
}

#[test]
fn session_decision_matches_only_the_resolved_tool_name_and_session_scope() {
    let resolution_for =
        |outcome: ToolPermissionOutcome, scope: ToolPermissionScope| -> Vec<EventEnvelope> {
            vec![
                history_event(
                    1,
                    Event::ToolCallRequested {
                        call_id: "call-1".to_owned(),
                        name: "shell".to_owned(),
                        arguments: serde_json::json!({}),
                        provider_state: None,
                    },
                ),
                history_event(
                    2,
                    Event::ToolCallPermissionResolved {
                        call_id: "call-1".to_owned(),
                        outcome,
                        scope,
                        source: ToolPermissionSource::User,
                    },
                ),
            ]
        };
    let allowed = resolution_for(ToolPermissionOutcome::Allowed, ToolPermissionScope::Session);
    assert_eq!(
        session_decision(&allowed, "shell"),
        Some(ToolPermissionOutcome::Allowed)
    );
    assert_eq!(session_decision(&allowed, "edit_files"), None);
    assert_eq!(session_decision(&[], "shell"), None);

    let denied = resolution_for(ToolPermissionOutcome::Denied, ToolPermissionScope::Session);
    assert_eq!(
        session_decision(&denied, "shell"),
        Some(ToolPermissionOutcome::Denied)
    );

    // Once-scoped and Cancelled resolutions must never short-circuit a
    // later ask: Once is deliberately not remembered, and a Cancelled
    // decision reflects the run ending before anyone answered, not an
    // actual answer.
    let once = resolution_for(ToolPermissionOutcome::Allowed, ToolPermissionScope::Once);
    assert_eq!(session_decision(&once, "shell"), None);
    let cancelled = resolution_for(
        ToolPermissionOutcome::Cancelled,
        ToolPermissionScope::Session,
    );
    assert_eq!(session_decision(&cancelled, "shell"), None);
}

#[tokio::test]
async fn an_allow_rule_matches_the_ungated_baseline() {
    // A gate configured but never triggered must be invisible: hosts that
    // only gate shell must leave read tools byte-identical to today.
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let script = || SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_call_message(&["read_file"]), text_response("done")]),
    };

    let mut plain = opened(script(), CountingRunner::default(), &session_id);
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
    .expect("the ungated run is handled");

    let mut gated = opened(script(), CountingRunner::default(), &session_id);
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy {
                default: ToolPermissionRule::Allow,
                by_tool: BTreeMap::new(),
                argument_rules: Vec::new(),
            },
            approver: None,
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut gated, &session_id, &run_id, &control, None).await;

    assert_eq!(events, expected);
    assert!(permission_events(&events).is_empty());
    assert_eq!(gated.runner().executed, vec!["call-1".to_owned()]);
}

#[tokio::test]
async fn a_policy_denial_never_reaches_the_runner() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_call_message(&["shell"]), text_response("done")]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let mut by_tool = BTreeMap::new();
    by_tool.insert("shell".to_owned(), ToolPermissionRule::Deny);
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy {
                default: ToolPermissionRule::Allow,
                by_tool,
                argument_rules: Vec::new(),
            },
            approver: None,
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert!(
        runtime.runner().executed.is_empty(),
        "the runner must not run a denied call"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ToolCallPermissionRequested { .. })),
        "policy denies without asking anyone"
    );
    let resolved = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallPermissionResolved {
                outcome,
                scope,
                source,
                ..
            } => Some((*outcome, *scope, *source)),
            _ => None,
        })
        .expect("a resolution is recorded");
    assert_eq!(
        resolved,
        (
            ToolPermissionOutcome::Denied,
            ToolPermissionScope::Once,
            ToolPermissionSource::Policy
        )
    );
    assert_every_requested_call_completed(&events);
    let completion = events.iter().find_map(|event| match event {
        Event::ToolCallCompleted {
            is_error, result, ..
        } => Some((*is_error, result.clone())),
        _ => None,
    });
    assert_eq!(
        completion,
        Some((
            true,
            permission_denied_result("shell", ToolPermissionSource::Policy)
        ))
    );
    assert!(matches!(events.last(), Some(Event::RunCompleted { .. })));
}

#[tokio::test]
async fn an_approved_call_executes_after_the_approver_answers() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_call_message(&["shell"]), text_response("done")]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy::default(), // default rule is Ask
            approver: Some(fixed_approver(PermissionDecision::allow_once())),
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert_eq!(runtime.runner().executed, vec!["call-1".to_owned()]);
    let kinds = permission_events(&events)
        .into_iter()
        .map(std::mem::discriminant)
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![
            std::mem::discriminant(&Event::ToolCallPermissionRequested {
                call_id: String::new()
            }),
            std::mem::discriminant(&Event::ToolCallPermissionResolved {
                call_id: String::new(),
                outcome: ToolPermissionOutcome::Allowed,
                scope: ToolPermissionScope::Once,
                source: ToolPermissionSource::User,
            }),
        ]
    );
    let completion = events.iter().find_map(|event| match event {
        Event::ToolCallCompleted {
            is_error, result, ..
        } => Some((*is_error, result.clone())),
        _ => None,
    });
    assert_eq!(completion, Some((false, "done".to_owned())));
}

#[tokio::test]
async fn a_session_wide_allow_is_not_asked_for_twice() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    // Both calls name the same tool in one model turn, so the second must
    // see the first's Session-scoped resolution before it is gated.
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_call_message(&["shell", "shell"]),
            text_response("done"),
        ]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let (approver, asked) = approver_answering_once(PermissionDecision::allow_for_session());
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy::default(),
            approver: Some(approver),
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert_eq!(
        runtime.runner().executed,
        vec!["call-1".to_owned(), "call-2".to_owned()]
    );
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the second call must not ask the approver again"
    );
    let resolutions = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCallPermissionResolved {
                call_id,
                outcome,
                scope,
                source,
            } => Some((call_id.clone(), *outcome, *scope, *source)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        resolutions,
        vec![
            (
                "call-1".to_owned(),
                ToolPermissionOutcome::Allowed,
                ToolPermissionScope::Session,
                ToolPermissionSource::User
            ),
            (
                "call-2".to_owned(),
                ToolPermissionOutcome::Allowed,
                ToolPermissionScope::Session,
                ToolPermissionSource::SessionRule
            ),
        ]
    );
}

#[tokio::test]
async fn a_session_wide_denial_is_not_asked_for_twice() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    // Both calls name the same tool in one model turn, so the second must
    // see the first's Session-scoped resolution before it is gated.
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_call_message(&["shell", "shell"]),
            text_response("done"),
        ]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let (approver, asked) = approver_answering_once(PermissionDecision {
        outcome: ToolPermissionOutcome::Denied,
        scope: ToolPermissionScope::Session,
        source: ToolPermissionSource::User,
    });
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy::default(),
            approver: Some(approver),
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert!(
        runtime.runner().executed.is_empty(),
        "a session-wide denial must keep the runner from ever running either call"
    );
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the second call must not ask the approver again"
    );
    let resolutions = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCallPermissionResolved {
                call_id,
                outcome,
                scope,
                source,
            } => Some((call_id.clone(), *outcome, *scope, *source)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        resolutions,
        vec![
            (
                "call-1".to_owned(),
                ToolPermissionOutcome::Denied,
                ToolPermissionScope::Session,
                ToolPermissionSource::User
            ),
            (
                "call-2".to_owned(),
                ToolPermissionOutcome::Denied,
                ToolPermissionScope::Session,
                ToolPermissionSource::SessionRule
            ),
        ]
    );
}

#[tokio::test]
async fn a_missing_approver_fails_closed() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_call_message(&["shell"]), text_response("done")]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy::default(),
            approver: None,
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert!(runtime.runner().executed.is_empty());
    let resolved = events.iter().find_map(|event| match event {
        Event::ToolCallPermissionResolved {
            outcome, source, ..
        } => Some((*outcome, *source)),
        _ => None,
    });
    assert_eq!(
        resolved,
        Some((
            ToolPermissionOutcome::Denied,
            ToolPermissionSource::ApproverUnavailable
        ))
    );
}

#[tokio::test]
async fn a_dropped_reply_fails_closed() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_call_message(&["shell"]), text_response("done")]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<PermissionRequest>();
    tokio::spawn(async move {
        // Receive the request and drop it immediately without answering.
        let _ = receiver.recv().await;
    });
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy::default(),
            approver: Some(sender),
        }),
        ..Default::default()
    };
    let events = handle_controlled(&mut runtime, &session_id, &run_id, &control, None).await;

    assert!(runtime.runner().executed.is_empty());
    let resolved = events.iter().find_map(|event| match event {
        Event::ToolCallPermissionResolved {
            outcome, source, ..
        } => Some((*outcome, *source)),
        _ => None,
    });
    assert_eq!(
        resolved,
        Some((
            ToolPermissionOutcome::Denied,
            ToolPermissionSource::ApproverUnavailable
        ))
    );
}

#[tokio::test]
async fn cancelling_while_a_decision_is_pending_cancels_the_run() {
    let session_id = SessionId::new("session-1");
    let run_id = RunId::new("run-1");
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([tool_call_message(&["shell"])]),
    };
    let mut runtime = opened(model, CountingRunner::default(), &session_id);
    let control = RunControl {
        cancellation: Some(RunCancellation::new()),
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy::default(),
            approver: Some(silent_approver()),
        }),
    };
    let events = handle_controlled(
        &mut runtime,
        &session_id,
        &run_id,
        &control,
        Some(std::time::Duration::from_millis(20)),
    )
    .await;

    assert!(
        runtime.runner().executed.is_empty(),
        "a cancelled decision must not run"
    );
    let resolved = events.iter().find_map(|event| match event {
        Event::ToolCallPermissionResolved {
            outcome, source, ..
        } => Some((*outcome, *source)),
        _ => None,
    });
    assert_eq!(
        resolved,
        Some((ToolPermissionOutcome::Cancelled, ToolPermissionSource::User))
    );
    assert_every_requested_call_completed(&events);
    let completion = events.iter().find_map(|event| match event {
        Event::ToolCallCompleted {
            is_error, result, ..
        } => Some((*is_error, result.clone())),
        _ => None,
    });
    assert_eq!(completion, Some((true, CANCELLED_TOOL_RESULT.to_owned())));
    assert!(matches!(events.last(), Some(Event::RunCancelled)));
}
