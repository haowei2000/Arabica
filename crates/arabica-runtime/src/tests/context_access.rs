use super::*;

fn readonly_context_policy() -> ContextPolicy {
    ContextPolicy {
        policy_id: "readonly".into(),
        version: 1,
        sets: BTreeMap::new(),
        base_sets: BTreeSet::new(),
        include: BTreeSet::from(["tool:read_file".into()]),
        exclude: BTreeSet::new(),
        disabled_sources: BTreeSet::new(),
        default_mode: arabica_protocol::ContextMode::Unfolded,
        unfolded: BTreeSet::new(),
    }
}

#[derive(Debug)]
struct NeverExecuteRunner;
impl RunnerEnvironment for NeverExecuteRunner {
    async fn execute(
        &mut self,
        _: ToolExecutionRequest,
    ) -> Result<ToolExecutionResult, RunnerError> {
        panic!("disabled calls must never reach the runner")
    }
    async fn cancel(&mut self, _: &RunId) -> Result<bool, RunnerError> {
        Ok(false)
    }
}

#[tokio::test]
async fn context_filters_requests_and_blocks_runner_and_internal_calls() {
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response(
                "write",
                "write_file",
                serde_json::json!({"path":"x", "content":"x"}),
            ),
            tool_response("memory", "memory_read", serde_json::json!({"path":"x"})),
            tool_response(
                "finish",
                "runtime_complete",
                serde_json::json!({"summary":"done"}),
            ),
            tool_response("unknown", "invented", serde_json::json!({})),
            text_response("done"),
        ]),
    };
    let mut runtime = CoreRuntime::new(model, NeverExecuteRunner);
    runtime
        .set_context_policy(Some(readonly_context_policy()))
        .unwrap();
    let session = SessionId::new("context-session");
    runtime
        .open_session(&session, &WorkspaceId::new("context-workspace"))
        .unwrap();
    let events = handle(
        &mut runtime,
        &session,
        Some(&RunId::new("context-run")),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "hello".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::ContextCallRejected { .. }))
            .count(),
        4
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::ContextCallStarted { .. } | Event::ToolCallPermissionRequested { .. }
    )));
    assert!(runtime.model.requests.iter().all(|request| {
        request.tools.len() == 2
            && request.tools.iter().any(|tool| tool.name == "read_file")
            && request
                .tools
                .iter()
                .any(|tool| tool.name == "context_unfold")
    }));
    assert!(matches!(events.last(), Some(Event::RunCompleted { .. })));
    let history: Vec<_> = events
        .into_iter()
        .enumerate()
        .map(|(i, event)| history_event(i as u64 + 1, event))
        .collect();
    let report = context_report(&history);
    assert_eq!(report.unknown_context_rejections, 1);
    let read = report
        .items
        .iter()
        .find(|(key, _)| key.contains("tool:read_file"))
        .unwrap()
        .1;
    assert_eq!(
        (read.eligible_runs, read.exposed_runs, read.activated_runs),
        (1, 1, 0)
    );
    assert_eq!(read.completed_exposed_runs, 1);
    let write = report
        .items
        .iter()
        .find(|(key, _)| key.contains("tool:write_file"))
        .unwrap()
        .1;
    assert_eq!(
        (
            write.exposed_runs,
            write.rejected_calls,
            write.started_calls
        ),
        (0, 1, 0)
    );
}

#[tokio::test]
async fn unfolding_changes_the_next_request_without_exposing_folded_skill_content() {
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("hidden", "read_file", serde_json::json!({"path":"x"})),
            tool_response(
                "unfold-read",
                "context_unfold",
                serde_json::json!({"name":"read_file","type":"tool"}),
            ),
            tool_response("read", "read_file", serde_json::json!({"path":"x"})),
            tool_response(
                "unfold-skill",
                "context_unfold",
                serde_json::json!({"name":"review","type":"skill"}),
            ),
            tool_response(
                "resource",
                "context_read",
                serde_json::json!({"name":"review","path":"checklist.md"}),
            ),
            tool_response(
                "traversal",
                "context_read",
                serde_json::json!({"name":"review","path":"../private"}),
            ),
            tool_response(
                "denied-unfold",
                "context_unfold",
                serde_json::json!({"name":"write_file","type":"tool"}),
            ),
            text_response("done"),
        ]),
    };
    let skill = SkillDefinition {
        identity: arabica_protocol::ContextIdentity {
            id: "skill:review".into(),
            kind: arabica_protocol::ContextSourceKind::Skill,
            version: Some("v1".into()),
            display_name: "review".into(),
            server_id: None,
            tool_id: None,
        },
        instructions: "PRIVATE_REVIEW_INSTRUCTIONS".into(),
        requirements: BTreeSet::from(["tool:read_file".into()]),
        resources: BTreeMap::from([("checklist.md".into(), "PRIVATE_CHECKLIST".into())]),
    };
    let session = SessionId::new("session-1");
    let mut runtime = opened(model, SuccessfulValidationRunner, &session);
    runtime.set_skills(vec![skill]);
    let mut policy = readonly_context_policy();
    policy.default_mode = arabica_protocol::ContextMode::Folded;
    policy
        .include
        .extend(["skill:review".into(), "tool:write_file".into()]);
    policy.exclude.insert("tool:write_file".into());
    runtime.set_context_policy(Some(policy)).unwrap();
    let events = handle(
        &mut runtime,
        &session,
        Some(&RunId::new("run-1")),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "review".into(),
        },
    )
    .await
    .unwrap();
    let requests = &runtime.model.requests;
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "read_file")
    );
    assert!(
        !requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "read_file")
    );
    assert!(
        requests[2]
            .tools
            .iter()
            .any(|tool| tool.name == "read_file")
    );
    assert!(requests[..4].iter().all(|request| {
        !request
            .system_instructions
            .join("\n")
            .contains("PRIVATE_REVIEW_INSTRUCTIONS")
    }));
    assert!(requests[4..].iter().all(|request| {
        request
            .system_instructions
            .join("\n")
            .contains("PRIVATE_REVIEW_INSTRUCTIONS")
    }));
    assert!(
        requests
            .iter()
            .all(|request| !request.tools.iter().any(|tool| tool.name == "write_file"))
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::ContextItemUnfolded { .. }))
            .count(),
        2
    );
    assert!(events.iter().any(|event| matches!(event, Event::ToolCallCompleted { call_id, result, is_error: false, .. } if call_id == "resource" && result == "PRIVATE_CHECKLIST")));
    assert!(events.iter().any(|event| matches!(event, Event::ToolCallCompleted { call_id, is_error: true, .. } if call_id == "traversal")));
    let history: Vec<_> = events
        .into_iter()
        .enumerate()
        .map(|(i, event)| history_event(i as u64 + 1, event))
        .collect();
    let report = context_report(&history);
    let skill = report
        .items
        .iter()
        .find(|(key, _)| key.contains("skill:review"))
        .unwrap()
        .1;
    assert_eq!(
        (
            skill.folded_runs,
            skill.exposed_runs,
            skill.unfold_count,
            skill.activated_runs
        ),
        (1, 1, 1, 0)
    );
    let read = report
        .items
        .iter()
        .find(|(key, _)| key.contains("tool:read_file"))
        .unwrap()
        .1;
    assert_eq!(
        (
            read.folded_model_calls,
            read.unfold_count,
            read.started_calls,
            read.rejected_calls
        ),
        (2, 1, 1, 1)
    );
}

#[tokio::test]
async fn skill_source_is_refreshed_once_per_run_and_modes_reset() {
    #[derive(Debug)]
    struct Source(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl SkillSource for Source {
        fn load(&self) -> Result<Vec<SkillDefinition>, RuntimeError> {
            let revision = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok(vec![SkillDefinition {
                identity: arabica_protocol::ContextIdentity {
                    id: "skill:review".into(),
                    kind: arabica_protocol::ContextSourceKind::Skill,
                    version: Some(revision.to_string()),
                    display_name: "review".into(),
                    server_id: None,
                    tool_id: None,
                },
                instructions: format!("REVIEW_REVISION_{revision}"),
                requirements: BTreeSet::new(),
                resources: BTreeMap::new(),
            }])
        }
    }
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response(
                "unfold-1",
                "context_unfold",
                serde_json::json!({"name":"review","type":"skill"}),
            ),
            text_response("first"),
            tool_response(
                "unfold-2",
                "context_unfold",
                serde_json::json!({"name":"review","type":"skill"}),
            ),
            text_response("second"),
        ]),
    };
    let session = SessionId::new("session-1");
    let mut runtime = opened(model, NeverExecuteRunner, &session);
    runtime.set_skill_source(Box::new(Source(calls.clone())));
    for run in ["run-1", "run-2"] {
        handle(
            &mut runtime,
            &session,
            Some(&RunId::new(run)),
            &[],
            &Command::MessageSend {
                images: Vec::new(),
                content: "review".into(),
            },
        )
        .await
        .unwrap();
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let requests = &runtime.model.requests;
    assert!(
        !requests[0]
            .system_instructions
            .join("\n")
            .contains("REVIEW_REVISION_1")
    );
    assert!(
        requests[1]
            .system_instructions
            .join("\n")
            .contains("REVIEW_REVISION_1")
    );
    assert!(
        !requests[2]
            .system_instructions
            .join("\n")
            .contains("REVIEW_REVISION_1")
    );
    assert!(
        !requests[2]
            .system_instructions
            .join("\n")
            .contains("REVIEW_REVISION_2")
    );
    assert!(
        requests[3]
            .system_instructions
            .join("\n")
            .contains("REVIEW_REVISION_2")
    );
}

#[tokio::test]
async fn context_policy_updates_only_change_future_run_snapshots() {
    let session = SessionId::new("session-1");
    let mut runtime = opened(RecordingModel::successful(), NeverExecuteRunner, &session);
    runtime
        .set_context_policy(Some(readonly_context_policy()))
        .unwrap();
    let first = handle(
        &mut runtime,
        &session,
        Some(&RunId::new("run-1")),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "first".into(),
        },
    )
    .await
    .unwrap();
    let first_snapshot = first
        .iter()
        .find_map(|event| match event {
            Event::ContextRunResolved { snapshot } => Some(snapshot.clone()),
            _ => None,
        })
        .unwrap();
    let mut next = readonly_context_policy();
    next.version = 2;
    next.include = BTreeSet::from(["tool:write_file".into()]);
    runtime.set_context_policy(Some(next)).unwrap();
    let second = handle(
        &mut runtime,
        &session,
        Some(&RunId::new("run-2")),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "second".into(),
        },
    )
    .await
    .unwrap();
    let second_snapshot = second
        .iter()
        .find_map(|event| match event {
            Event::ContextRunResolved { snapshot } => Some(snapshot),
            _ => None,
        })
        .unwrap();
    assert_ne!(
        first_snapshot.policy_fingerprint,
        second_snapshot.policy_fingerprint
    );
    assert_eq!(first_snapshot.policy_version, 1);
    assert_eq!(second_snapshot.policy_version, 2);
    assert_eq!(
        first_snapshot
            .items
            .iter()
            .filter(|item| item.enabled)
            .map(|item| item.exposed_name.as_str())
            .collect::<Vec<_>>(),
        vec!["context_unfold", "read_file"]
    );
    assert_eq!(
        second_snapshot
            .items
            .iter()
            .filter(|item| item.enabled)
            .map(|item| item.exposed_name.as_str())
            .collect::<Vec<_>>(),
        vec!["context_unfold", "write_file"]
    );
}

#[tokio::test]
async fn context_enablement_cannot_bypass_permission_denial() {
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("read", "read_file", serde_json::json!({"path":"x"})),
            text_response("done"),
        ]),
    };
    let session = SessionId::new("session-1");
    let mut runtime = opened(model, NeverExecuteRunner, &session);
    runtime
        .set_context_policy(Some(readonly_context_policy()))
        .unwrap();
    let control = RunControl {
        permissions: Some(ToolPermissionGate {
            policy: ToolPermissionPolicy {
                default: ToolPermissionRule::Deny,
                by_tool: BTreeMap::new(),
                argument_rules: Vec::new(),
            },
            approver: None,
        }),
        ..Default::default()
    };
    let events =
        handle_controlled(&mut runtime, &session, &RunId::new("run-1"), &control, None).await;
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ToolCallPermissionResolved {
            outcome: ToolPermissionOutcome::Denied,
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ContextCallStarted { .. }))
    );
    let history: Vec<_> = events
        .into_iter()
        .enumerate()
        .map(|(i, event)| history_event(i as u64 + 1, event))
        .collect();
    let report = context_report(&history);
    let read = report
        .items
        .iter()
        .find(|(key, _)| key.contains("tool:read_file"))
        .unwrap()
        .1;
    assert_eq!(
        (
            read.exposed_runs,
            read.activated_runs,
            read.permission_denied_calls
        ),
        (1, 0, 1)
    );
}

#[tokio::test]
async fn context_counts_reuse_separately_from_activation() {
    let model = SequencedModel {
        requests: Vec::new(),
        results: VecDeque::from([
            tool_response("read-1", "read_file", serde_json::json!({"path":"x"})),
            tool_response("read-2", "read_file", serde_json::json!({"path":"x"})),
            text_response("done"),
        ]),
    };
    let session = SessionId::new("session-1");
    let mut runtime = opened(model, SuccessfulValidationRunner, &session);
    runtime
        .set_context_policy(Some(readonly_context_policy()))
        .unwrap();
    let events = handle(
        &mut runtime,
        &session,
        Some(&RunId::new("run-1")),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "hello".into(),
        },
    )
    .await
    .unwrap();
    let history: Vec<_> = events
        .into_iter()
        .enumerate()
        .map(|(i, event)| history_event(i as u64 + 1, event))
        .collect();
    let report = context_report(&history);
    let read = report
        .items
        .iter()
        .find(|(key, _)| key.contains("tool:read_file"))
        .unwrap()
        .1;
    assert_eq!(
        (read.started_calls, read.successful_calls, read.reused_calls),
        (1, 1, 1)
    );
    assert_eq!(
        (
            read.exposed_runs,
            read.activated_runs,
            read.exposed_model_calls
        ),
        (1, 1, 3)
    );
}

#[tokio::test]
async fn typed_completion_rejects_a_profile_without_completion_before_model_call() {
    let mut runtime = CoreRuntime::new(RecordingModel::successful(), NeverExecuteRunner);
    runtime
        .set_context_policy(Some(readonly_context_policy()))
        .unwrap();
    runtime.set_terminal_controller_policy(TerminalControllerPolicy::TypedCompletionV1);
    let session = SessionId::new("context-session");
    runtime
        .open_session(&session, &WorkspaceId::new("context-workspace"))
        .unwrap();
    let error = handle(
        &mut runtime,
        &session,
        Some(&RunId::new("context-run")),
        &[],
        &Command::MessageSend {
            images: Vec::new(),
            content: "hello".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), RuntimeErrorKind::InvalidConfiguration);
    assert!(runtime.model.request.is_none());
}
