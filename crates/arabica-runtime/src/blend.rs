use super::*;

/// Deterministic per-run routing rules. Each configured alias must exist in
/// the ModelProvider supplied to this runtime.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlendRoutingPolicy {
    pub policy_id: String,
    pub version: u64,
    pub default_model: String,
    pub after_tool_success: Option<String>,
    pub after_tool_error: Option<String>,
    pub recovery_model: Option<String>,
    #[serde(default)]
    pub planning_model: Option<String>,
    #[serde(default)]
    pub tool_routes: Vec<BlendToolRoute>,
    pub recovery_after_no_progress_steps: usize,
    #[serde(default = "default_blend_model_dwell_steps")]
    pub minimum_model_dwell_steps: usize,
    #[serde(default)]
    pub tool_call_capable_models: BTreeSet<String>,
    #[serde(default)]
    pub typed_completion_capable_models: BTreeSet<String>,
}

/// A route selected after a completed tool batch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlendToolRoute {
    pub id: String,
    pub matcher: BlendToolMatcher,
    pub model: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum BlendToolMatcher {
    ExactName(String),
    RegexName(String),
    EventTraceRegex(String),
    EventTraceV1Regex(String),
    Kind(ToolInteractionKind),
}

const fn default_blend_model_dwell_steps() -> usize {
    1
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlendModelEvaluation {
    pub selected_calls: u64,
    pub observed_calls: u64,
    pub provider_failures: u64,
    pub cancelled_calls: u64,
    pub calls_with_unknown_outcome: u64,
    pub elapsed_ms_total: u64,
    pub usage_reported_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub downstream_tool_successes: u64,
    pub downstream_tool_errors: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlendPolicyEvaluation {
    pub runs_completed: u64,
    pub runs_failed: u64,
    pub runs_cancelled: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlendEvaluationReport {
    /// Metrics are direct observations for calls made by this alias. Tool
    /// outcomes are downstream associations, not causal proof.
    pub models: std::collections::BTreeMap<String, BlendModelEvaluation>,
    /// End-to-end run outcomes are grouped by the pinned policy version.
    pub policies: std::collections::BTreeMap<String, BlendPolicyEvaluation>,
}

/// Rebuild call and trajectory measurements from canonical persisted events.
pub fn evaluate_blend_history(events: &[EventEnvelope]) -> BlendEvaluationReport {
    let mut report = BlendEvaluationReport::default();
    let mut selected_by_step = HashMap::<(RunId, usize), String>::new();
    let mut policy_by_run = HashMap::<RunId, String>::new();
    let mut latest_model_by_run = HashMap::<RunId, String>::new();

    for envelope in events {
        let Some(run_id) = envelope.run_id.as_ref() else {
            continue;
        };
        match &envelope.event {
            Event::ModelRouteSelected {
                model_step,
                policy_id,
                policy_version,
                model_alias,
                ..
            } => {
                let alias = model_alias
                    .clone()
                    .unwrap_or_else(|| "unreported".to_owned());
                report
                    .models
                    .entry(alias.clone())
                    .or_default()
                    .selected_calls += 1;
                selected_by_step.insert((run_id.clone(), *model_step), alias.clone());
                latest_model_by_run.insert(run_id.clone(), alias);
                policy_by_run.insert(run_id.clone(), format!("{policy_id}@{policy_version}"));
            }
            Event::ModelCallObserved {
                model_step,
                elapsed_ms,
                provider_succeeded,
                outcome,
                usage,
                ..
            } => {
                let Some(alias) = selected_by_step.get(&(run_id.clone(), *model_step)) else {
                    continue;
                };
                let metrics = report.models.entry(alias.clone()).or_default();
                metrics.observed_calls += 1;
                match outcome {
                    ModelCallOutcome::Failed => metrics.provider_failures += 1,
                    ModelCallOutcome::Cancelled => metrics.cancelled_calls += 1,
                    ModelCallOutcome::Unknown => {
                        metrics.calls_with_unknown_outcome += 1;
                        metrics.provider_failures += u64::from(!provider_succeeded);
                    }
                    ModelCallOutcome::Succeeded => {}
                }
                metrics.elapsed_ms_total = metrics.elapsed_ms_total.saturating_add(*elapsed_ms);
                if let Some(usage) = usage {
                    metrics.usage_reported_calls += 1;
                    metrics.input_tokens = metrics.input_tokens.saturating_add(usage.input_tokens);
                    metrics.output_tokens =
                        metrics.output_tokens.saturating_add(usage.output_tokens);
                }
            }
            Event::ToolCallCompleted { is_error, .. } => {
                if let Some(alias) = latest_model_by_run.get(run_id) {
                    let metrics = report.models.entry(alias.clone()).or_default();
                    if *is_error {
                        metrics.downstream_tool_errors += 1;
                    } else {
                        metrics.downstream_tool_successes += 1;
                    }
                }
            }
            Event::RunCompleted { .. } => {
                if let Some(policy) = policy_by_run.get(run_id) {
                    report
                        .policies
                        .entry(policy.clone())
                        .or_default()
                        .runs_completed += 1;
                }
            }
            Event::RunFailed { .. } => {
                if let Some(policy) = policy_by_run.get(run_id) {
                    report
                        .policies
                        .entry(policy.clone())
                        .or_default()
                        .runs_failed += 1;
                }
            }
            Event::RunCancelled => {
                if let Some(policy) = policy_by_run.get(run_id) {
                    report
                        .policies
                        .entry(policy.clone())
                        .or_default()
                        .runs_cancelled += 1;
                }
            }
            _ => {}
        }
    }
    report
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BlendRouteReason {
    Default,
    AfterToolSuccess,
    AfterToolError,
    ToolRouteExactName,
    ToolRouteRegexName,
    ToolRouteEventTraceRegex,
    ToolRouteEventTraceV1Regex,
    ToolRouteKind,
    NoProgressRecovery,
    MinimumDwell,
    CapabilityFallback,
}

impl BlendRouteReason {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AfterToolSuccess => "after_tool_success",
            Self::AfterToolError => "after_tool_error",
            Self::ToolRouteExactName => "tool_route_exact_name",
            Self::ToolRouteRegexName => "tool_route_regex_name",
            Self::ToolRouteEventTraceRegex => "tool_route_event_trace_regex",
            Self::ToolRouteEventTraceV1Regex => "tool_route_event_trace_v1_regex",
            Self::ToolRouteKind => "tool_route_kind",
            Self::NoProgressRecovery => "no_progress_recovery",
            Self::MinimumDwell => "minimum_model_dwell",
            Self::CapabilityFallback => "capability_fallback",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct BlendRouteDecision {
    pub(super) model_alias: String,
    pub(super) reason: BlendRouteReason,
    pub(super) rule_id: Option<String>,
}

pub(super) fn choose_blend_model(
    policy: &BlendRoutingPolicy,
    history: &[EventEnvelope],
    run_id: &RunId,
    consecutive_no_progress_steps: usize,
    model_step: usize,
) -> BlendRouteDecision {
    if consecutive_no_progress_steps >= policy.recovery_after_no_progress_steps
        && let Some(alias) = policy.recovery_model.as_ref()
    {
        return BlendRouteDecision {
            model_alias: alias.clone(),
            reason: BlendRouteReason::NoProgressRecovery,
            rule_id: None,
        };
    }

    let previous_route = history.iter().rposition(|envelope| {
        envelope.run_id.as_ref() == Some(run_id)
            && matches!(
                envelope.event,
                Event::ModelRouteSelected { model_step: previous_step, .. }
                    if previous_step < model_step
            )
    });
    let previous_step_events = previous_route.map_or(history, |index| &history[index + 1..]);
    // Route from the whole completed tool batch. A later successful call must
    // not erase an earlier failure from the same model step.
    let denied_calls = previous_step_events
        .iter()
        .filter(|envelope| envelope.run_id.as_ref() == Some(run_id))
        .filter_map(|envelope| match &envelope.event {
            Event::ToolCallPermissionResolved {
                call_id,
                outcome: ToolPermissionOutcome::Denied,
                ..
            } => Some(call_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let completed_tool_outcome = previous_step_events
        .iter()
        .filter(|envelope| envelope.run_id.as_ref() == Some(run_id))
        .filter_map(|envelope| match &envelope.event {
            Event::ToolCallCompleted {
                call_id, is_error, ..
            } if !denied_calls.contains(call_id.as_str()) => Some(*is_error),
            _ => None,
        })
        .fold(None, |outcome, is_error| {
            Some(outcome.unwrap_or(false) || is_error)
        });
    let previous_tool_outcome = if !denied_calls.is_empty() && completed_tool_outcome != Some(true)
    {
        None
    } else {
        completed_tool_outcome
    };

    let desired = if previous_tool_outcome == Some(true)
        && let Some(model) = policy.after_tool_error.as_ref()
    {
        BlendRouteDecision {
            model_alias: model.clone(),
            reason: BlendRouteReason::AfterToolError,
            rule_id: None,
        }
    } else if let Some(route) = choose_tool_route(policy, previous_step_events, run_id) {
        route
    } else {
        match previous_tool_outcome {
            Some(false) if policy.after_tool_success.is_some() => BlendRouteDecision {
                model_alias: policy.after_tool_success.clone().expect("checked above"),
                reason: BlendRouteReason::AfterToolSuccess,
                rule_id: None,
            },
            _ => BlendRouteDecision {
                model_alias: policy.default_model.clone(),
                reason: BlendRouteReason::Default,
                rule_id: None,
            },
        }
    };
    let previous_alias = history.iter().rev().find_map(|envelope| {
        if envelope.run_id.as_ref() != Some(run_id) {
            return None;
        }
        match &envelope.event {
            Event::ModelRouteSelected {
                model_step: prior,
                model_alias,
                ..
            } if *prior < model_step => model_alias.clone(),
            _ => None,
        }
    });
    if matches!(
        desired.reason,
        BlendRouteReason::AfterToolSuccess | BlendRouteReason::Default
    ) && let Some(previous_alias) = previous_alias
        && desired.model_alias != previous_alias
    {
        let consecutive_alias_calls = history
            .iter()
            .rev()
            .filter(|envelope| envelope.run_id.as_ref() == Some(run_id))
            .filter_map(|envelope| match &envelope.event {
                Event::ModelRouteSelected {
                    model_step: prior,
                    model_alias,
                    ..
                } if *prior < model_step => Some(model_alias.as_deref()),
                _ => None,
            })
            .take_while(|alias| *alias == Some(previous_alias.as_str()))
            .count();
        if consecutive_alias_calls < policy.minimum_model_dwell_steps {
            return BlendRouteDecision {
                model_alias: previous_alias,
                reason: BlendRouteReason::MinimumDwell,
                rule_id: None,
            };
        }
    }
    desired
}

pub(super) fn choose_tool_route(
    policy: &BlendRoutingPolicy,
    events: &[EventEnvelope],
    run_id: &RunId,
) -> Option<BlendRouteDecision> {
    let event_trace = tool_event_trace(events, run_id);
    let v1_events: Vec<_> = events
        .iter()
        .filter(|event| event.run_id.as_ref() == Some(run_id))
        .collect();
    let trace_v1 = arabica_protocol::event_trace_v1(&v1_events);
    let mut calls = HashMap::<String, (String, ToolInteractionKind)>::new();
    let mut completed = Vec::<(String, ToolInteractionKind)>::new();
    for envelope in events
        .iter()
        .filter(|envelope| envelope.run_id.as_ref() == Some(run_id))
    {
        match &envelope.event {
            Event::ToolCallRequested { call_id, name, .. } => {
                calls.insert(
                    call_id.clone(),
                    (name.clone(), ToolInteractionKind::Generic),
                );
            }
            Event::ToolCallClassified { call_id, kind } => {
                if let Some((_, current_kind)) = calls.get_mut(call_id) {
                    *current_kind = *kind;
                }
            }
            Event::ToolCallCompleted { call_id, name, .. } => {
                let kind = calls
                    .get(call_id)
                    .map_or(ToolInteractionKind::Generic, |(_, kind)| *kind);
                completed.push((name.clone(), kind));
            }
            _ => {}
        }
    }

    let mut selected: Option<(u8, i32, usize, String, BlendRouteReason, String)> = None;
    let no_completed_tools = completed.is_empty();
    if no_completed_tools {
        completed.push((String::new(), ToolInteractionKind::Generic));
    }
    for (name, kind) in completed {
        for (index, route) in policy.tool_routes.iter().enumerate() {
            if no_completed_tools
                && !matches!(route.matcher, BlendToolMatcher::EventTraceV1Regex(_))
            {
                continue;
            }
            let (tier, reason, matched) = match &route.matcher {
                BlendToolMatcher::ExactName(expected) => {
                    (3, BlendRouteReason::ToolRouteExactName, name == *expected)
                }
                BlendToolMatcher::RegexName(pattern) => (
                    2,
                    BlendRouteReason::ToolRouteRegexName,
                    cached_regex_is_match(pattern, &name),
                ),
                BlendToolMatcher::EventTraceRegex(pattern) => (
                    2,
                    BlendRouteReason::ToolRouteEventTraceRegex,
                    cached_regex_is_match(pattern, &event_trace),
                ),
                BlendToolMatcher::EventTraceV1Regex(pattern) => (
                    2,
                    BlendRouteReason::ToolRouteEventTraceV1Regex,
                    trace_v1
                        .as_ref()
                        .is_some_and(|trace| cached_regex_is_match(pattern, trace)),
                ),
                BlendToolMatcher::Kind(expected) => {
                    (1, BlendRouteReason::ToolRouteKind, kind == *expected)
                }
            };
            if matched {
                let candidate = (
                    tier,
                    route.priority,
                    usize::MAX - index,
                    route.model.clone(),
                    reason,
                    route.id.clone(),
                );
                if selected.as_ref().is_none_or(|current| {
                    (candidate.0, candidate.1, candidate.2) > (current.0, current.1, current.2)
                }) {
                    selected = Some(candidate);
                }
            }
        }
    }
    selected.map(
        |(_, _, _, model_alias, reason, rule_id)| BlendRouteDecision {
            model_alias,
            reason,
            rule_id: Some(rule_id),
        },
    )
}

/// Stable, payload-light trace language used by Blend event-trace routes.
/// The trace is scoped to this run and starts immediately after its previous
/// model-route decision. Tool arguments and results are deliberately omitted.
pub(super) fn tool_event_trace(events: &[EventEnvelope], run_id: &RunId) -> String {
    let mut names = HashMap::<&str, &str>::new();
    for envelope in events {
        if envelope.run_id.as_ref() != Some(run_id) {
            continue;
        }
        if let Event::ToolCallRequested { call_id, name, .. } = &envelope.event {
            names.insert(call_id, name);
        }
    }
    let mut tokens = Vec::new();
    for envelope in events
        .iter()
        .filter(|envelope| envelope.run_id.as_ref() == Some(run_id))
    {
        let token = match &envelope.event {
            Event::ModelCallObserved { outcome, .. } => {
                Some(format!("modelcall.{:?}", outcome).to_ascii_lowercase())
            }
            Event::ModelResponseCompleted { .. } => Some("modelresponse.completed".to_owned()),
            Event::ModelResponseRejected { .. } => Some("modelresponse.rejected".to_owned()),
            Event::ToolCallRequested {
                name, arguments, ..
            } => {
                let argument = if name == "shell" {
                    arguments
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|command| command.split_whitespace().next())
                } else {
                    None
                };
                Some(argument.map_or_else(
                    || format!("toolcall.{name}"),
                    |argument| format!("toolcall.{name}.{argument}"),
                ))
            }
            Event::ToolCallClassified { call_id, kind } => names
                .get(call_id.as_str())
                .map(|name| format!("toolclass.{name}.{:?}", kind).to_ascii_lowercase()),
            Event::ToolCallPermissionRequested { call_id } => names
                .get(call_id.as_str())
                .map(|name| format!("toolpermission.requested.{name}")),
            Event::ToolCallPermissionResolved {
                call_id, outcome, ..
            } => names.get(call_id.as_str()).map(|name| {
                format!("toolpermission.resolved.{name}.{:?}", outcome).to_ascii_lowercase()
            }),
            Event::ToolCallCompleted { name, is_error, .. } => Some(format!(
                "toolresult.{name}.{}",
                if *is_error { "error" } else { "success" }
            )),
            Event::AgentProgressAdvisory { .. } => Some("agentprogress.advisory".to_owned()),
            Event::AgentLoopTerminated { .. } => Some("agentloop.terminated".to_owned()),
            _ => None,
        };
        if let Some(token) = token {
            tokens.push(token);
        }
    }
    tokens.join(" ")
}

pub(super) fn capability_eligible_alias(
    policy: &BlendRoutingPolicy,
    preferred: &str,
    requires_tool_calling: bool,
    requires_typed_completion: bool,
) -> Option<String> {
    let eligible = |alias: &str| {
        (!requires_tool_calling || policy.tool_call_capable_models.contains(alias))
            && (!requires_typed_completion
                || policy.typed_completion_capable_models.contains(alias))
    };
    if eligible(preferred) {
        return Some(preferred.to_owned());
    }
    std::iter::once(policy.default_model.as_str())
        .chain(policy.tool_call_capable_models.iter().map(String::as_str))
        .chain(
            policy
                .typed_completion_capable_models
                .iter()
                .map(String::as_str),
        )
        .find(|alias| eligible(alias))
        .map(str::to_owned)
}

impl<M: ModelProvider, R> CoreRuntime<M, R> {
    pub fn set_blend_policy(
        &mut self,
        policy: Option<BlendRoutingPolicy>,
    ) -> Result<(), RuntimeError> {
        if let Some(policy) = policy.as_ref() {
            let mut aliases = std::iter::once(policy.default_model.as_str())
                .chain(policy.after_tool_success.as_deref())
                .chain(policy.after_tool_error.as_deref())
                .chain(policy.recovery_model.as_deref())
                .chain(policy.planning_model.as_deref())
                .chain(policy.tool_routes.iter().map(|route| route.model.as_str()));
            let mut declared_capabilities = policy
                .tool_call_capable_models
                .iter()
                .chain(&policy.typed_completion_capable_models);
            let mut route_ids = HashSet::new();
            let invalid_route = policy.tool_routes.iter().any(|route| {
                route.id.trim().is_empty()
                    || !route_ids.insert(route.id.as_str())
                    || !self.model.supports_model_alias(&route.model)
                    || matches!(&route.matcher, BlendToolMatcher::RegexName(pattern) | BlendToolMatcher::EventTraceRegex(pattern) | BlendToolMatcher::EventTraceV1Regex(pattern) if Regex::new(pattern).is_err())
            });
            if policy.policy_id.trim().is_empty()
                || policy.version == 0
                || policy.recovery_after_no_progress_steps == 0
                || policy.minimum_model_dwell_steps == 0
                || invalid_route
                || aliases.clone().any(str::is_empty)
                || aliases.any(|alias| !self.model.supports_model_alias(alias))
                || declared_capabilities.any(|alias| !self.model.supports_model_alias(alias))
            {
                return Err(RuntimeError::new(
                    RuntimeErrorKind::InvalidConfiguration,
                    "Blend policy has an invalid version, threshold, or model alias",
                ));
            }
        }
        self.blend_policy = policy;
        Ok(())
    }
}
