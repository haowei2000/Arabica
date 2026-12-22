use super::*;

#[test]
fn v1_trace_correlates_shell_results_and_covers_non_tool_events() {
    let events = [
        history_event(
            1,
            Event::ToolCallRequested {
                call_id: "c1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({"command": "sed -n '1p' secret-file"}),
                provider_state: None,
            },
        ),
        history_event(
            2,
            Event::ToolCallCompleted {
                call_id: "c1".into(),
                name: "shell".into(),
                result: "secret-output".into(),
                is_error: false,
            },
        ),
        history_event(3, Event::RunCancelled),
    ];
    let trace = arabica_protocol::event_trace_v1(&events.iter().collect::<Vec<_>>()).unwrap();
    assert!(
        Regex::new(r"(?m)^toolcall\.shell\.(sed|rg)\|")
            .unwrap()
            .is_match(&trace)
    );
    assert!(trace.contains("toolresult.shell.sed.success|call=c1|"));
    assert!(trace.contains("run.cancelled|"));
    assert!(!trace.contains("secret"));
}

#[test]
fn blend_tool_routes_follow_exact_regex_then_kind_precedence() {
    let run_id = RunId::new("prior-run");
    let events = vec![
        history_event(
            1,
            Event::ToolCallRequested {
                call_id: "call-plan".to_owned(),
                name: "create_plan".to_owned(),
                arguments: serde_json::json!({"goal": "ship"}),
                provider_state: None,
            },
        ),
        history_event(
            2,
            Event::ToolCallClassified {
                call_id: "call-plan".to_owned(),
                kind: ToolInteractionKind::Plan,
            },
        ),
        history_event(
            3,
            Event::ToolCallCompleted {
                call_id: "call-plan".to_owned(),
                name: "create_plan".to_owned(),
                result: "ok".to_owned(),
                is_error: false,
            },
        ),
    ];
    let mut policy = BlendRoutingPolicy {
        policy_id: "test".to_owned(),
        version: 1,
        default_model: "default".to_owned(),
        after_tool_success: None,
        after_tool_error: None,
        recovery_model: None,
        planning_model: None,
        tool_routes: vec![
            BlendToolRoute {
                id: "plan-kind".to_owned(),
                matcher: BlendToolMatcher::Kind(ToolInteractionKind::Plan),
                model: "by-kind".to_owned(),
                priority: 100,
            },
            BlendToolRoute {
                id: "plan-regex".to_owned(),
                matcher: BlendToolMatcher::RegexName(".*_plan$".to_owned()),
                model: "by-regex".to_owned(),
                priority: 0,
            },
            BlendToolRoute {
                id: "plan-exact".to_owned(),
                matcher: BlendToolMatcher::ExactName("create_plan".to_owned()),
                model: "by-exact".to_owned(),
                priority: -1,
            },
        ],
        recovery_after_no_progress_steps: 2,
        minimum_model_dwell_steps: 1,
        tool_call_capable_models: BTreeSet::new(),
        typed_completion_capable_models: BTreeSet::new(),
    };

    let exact = choose_tool_route(&policy, &events, &run_id).expect("exact rule matches");
    assert_eq!(exact.model_alias, "by-exact");
    assert_eq!(exact.rule_id.as_deref(), Some("plan-exact"));

    policy.tool_routes.pop();
    let regex = choose_tool_route(&policy, &events, &run_id).expect("regex rule matches");
    assert_eq!(regex.model_alias, "by-regex");
    assert_eq!(regex.rule_id.as_deref(), Some("plan-regex"));

    policy.tool_routes.pop();
    let kind = choose_tool_route(&policy, &events, &run_id).expect("kind rule matches");
    assert_eq!(kind.model_alias, "by-kind");
    assert_eq!(kind.rule_id.as_deref(), Some("plan-kind"));

    policy.tool_routes = vec![BlendToolRoute {
        id: "v1".into(),
        matcher: BlendToolMatcher::EventTraceV1Regex(r"(?m)^run\.cancelled\|".into()),
        model: "by-trace".into(),
        priority: 0,
    }];
    let non_tool_events = vec![history_event(1, Event::RunCancelled)];
    assert_eq!(
        choose_tool_route(&policy, &non_tool_events, &run_id)
            .unwrap()
            .model_alias,
        "by-trace"
    );
    assert!(choose_tool_route(&policy, &non_tool_events, &RunId::new("other-run")).is_none());
}

#[test]
fn blend_routes_to_error_model_when_any_tool_in_previous_step_failed() {
    let run_id = RunId::new("prior-run");
    let policy = BlendRoutingPolicy {
        policy_id: "test".to_owned(),
        version: 1,
        default_model: "balanced".to_owned(),
        after_tool_success: Some("fast".to_owned()),
        after_tool_error: Some("strong".to_owned()),
        recovery_model: None,
        planning_model: None,
        tool_routes: Vec::new(),
        recovery_after_no_progress_steps: 2,
        minimum_model_dwell_steps: 1,
        tool_call_capable_models: BTreeSet::new(),
        typed_completion_capable_models: BTreeSet::new(),
    };
    let history = vec![
        history_event(
            1,
            Event::ModelRouteSelected {
                model_step: 1,
                decision_id: "prior-run:1".to_owned(),
                policy_id: "test".to_owned(),
                policy_version: 1,
                policy_fingerprint: "test-fingerprint".to_owned(),
                model_registry_snapshot: "balanced=balanced".to_owned(),
                model_alias: Some("balanced".to_owned()),
                reason: "default".to_owned(),
            },
        ),
        history_event(
            2,
            Event::ToolCallCompleted {
                call_id: "failed".to_owned(),
                name: "test".to_owned(),
                result: "failed".to_owned(),
                is_error: true,
            },
        ),
        history_event(
            3,
            Event::ToolCallCompleted {
                call_id: "succeeded".to_owned(),
                name: "test".to_owned(),
                result: "ok".to_owned(),
                is_error: false,
            },
        ),
    ];

    assert_eq!(
        choose_blend_model(&policy, &history, &run_id, 0, 2),
        BlendRouteDecision {
            model_alias: "strong".to_owned(),
            reason: BlendRouteReason::AfterToolError,
            rule_id: None
        }
    );
}

#[test]
fn blend_holds_model_until_minimum_dwell_then_allows_success_route() {
    let run_id = RunId::new("prior-run");
    let policy = BlendRoutingPolicy {
        policy_id: "test".to_owned(),
        version: 1,
        default_model: "balanced".to_owned(),
        after_tool_success: Some("fast".to_owned()),
        after_tool_error: Some("strong".to_owned()),
        recovery_model: Some("strong".to_owned()),
        planning_model: None,
        tool_routes: Vec::new(),
        recovery_after_no_progress_steps: 3,
        minimum_model_dwell_steps: 2,
        tool_call_capable_models: BTreeSet::new(),
        typed_completion_capable_models: BTreeSet::new(),
    };
    let history = vec![
        history_event(
            1,
            Event::ModelRouteSelected {
                model_step: 1,
                decision_id: "prior-run:1".to_owned(),
                policy_id: "test".to_owned(),
                policy_version: 1,
                policy_fingerprint: "test".to_owned(),
                model_registry_snapshot: "balanced=balanced".to_owned(),
                model_alias: Some("balanced".to_owned()),
                reason: "default".to_owned(),
            },
        ),
        history_event(
            2,
            Event::ToolCallCompleted {
                call_id: "succeeded".to_owned(),
                name: "test".to_owned(),
                result: "ok".to_owned(),
                is_error: false,
            },
        ),
    ];

    assert_eq!(
        choose_blend_model(&policy, &history, &run_id, 0, 2),
        BlendRouteDecision {
            model_alias: "balanced".to_owned(),
            reason: BlendRouteReason::MinimumDwell,
            rule_id: None
        }
    );
    let mut second_step = history.clone();
    second_step.push(history_event(
        3,
        Event::ModelRouteSelected {
            model_step: 2,
            decision_id: "prior-run:2".to_owned(),
            policy_id: "test".to_owned(),
            policy_version: 1,
            policy_fingerprint: "test".to_owned(),
            model_registry_snapshot: "balanced=balanced".to_owned(),
            model_alias: Some("balanced".to_owned()),
            reason: "minimum_dwell".to_owned(),
        },
    ));
    second_step.push(history_event(
        4,
        Event::ToolCallCompleted {
            call_id: "succeeded-2".to_owned(),
            name: "test".to_owned(),
            result: "ok".to_owned(),
            is_error: false,
        },
    ));
    assert_eq!(
        choose_blend_model(&policy, &second_step, &run_id, 0, 3),
        BlendRouteDecision {
            model_alias: "fast".to_owned(),
            reason: BlendRouteReason::AfterToolSuccess,
            rule_id: None
        }
    );
}

#[test]
fn blend_capability_fallback_requires_every_requested_capability() {
    let mut policy = BlendRoutingPolicy {
        policy_id: "test".to_owned(),
        version: 1,
        default_model: "balanced".to_owned(),
        after_tool_success: None,
        after_tool_error: None,
        recovery_model: None,
        planning_model: None,
        tool_routes: Vec::new(),
        recovery_after_no_progress_steps: 2,
        minimum_model_dwell_steps: 1,
        tool_call_capable_models: BTreeSet::from(["fast".to_owned()]),
        typed_completion_capable_models: BTreeSet::from(["strong".to_owned()]),
    };

    assert_eq!(
        capability_eligible_alias(&policy, "balanced", true, false),
        Some("fast".to_owned())
    );
    assert_eq!(
        capability_eligible_alias(&policy, "balanced", true, true),
        None
    );
    policy
        .typed_completion_capable_models
        .insert("fast".to_owned());
    assert_eq!(
        capability_eligible_alias(&policy, "balanced", true, true),
        Some("fast".to_owned())
    );
}
