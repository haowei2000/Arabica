use super::*;

impl<M: ModelProvider, R: RunnerEnvironment> CoreRuntime<M, R> {
    pub(super) async fn handle_tool(
        &mut self,
        run: &mut ActiveRun<'_>,
        step: &mut ToolStep,
        event_log: &mut dyn RuntimeEventLog,
        call: ToolCallItem,
    ) -> Result<(), RunEnd> {
        let control = run.control;
        // Stop before requesting the next call rather than
        // after, so every requested call also completes.
        if control.is_cancelled() {
            return Err(RunEnd::Cancelled);
        }
        let interaction_kind = if matches!(
            call.name.as_str(),
            RUNTIME_COMPLETE_TOOL_NAME
                | context_state::CONTEXT_UNFOLD
                | context_state::CONTEXT_READ
        ) {
            ToolInteractionKind::Inspection
        } else {
            self.runner.classify(&call)
        };
        let requested = event_log.append(Event::ToolCallRequested {
            call_id: call.call_id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            provider_state: call.provider_state.clone(),
        });
        step.protected.insert(requested.event_id);
        let classified = event_log.append(Event::ToolCallClassified {
            call_id: call.call_id.clone(),
            kind: interaction_kind,
        });
        step.protected.insert(classified.event_id);
        // Enforce before internal tools, cache reuse, approval, or runner dispatch.
        let context_item = run.context.snapshot.items.iter().find(|item| {
            item.exposed_name == call.name
                && matches!(
                    item.identity.item_type(),
                    arabica_protocol::ContextItemType::Tool
                        | arabica_protocol::ContextItemType::McpTool
                )
        });
        let exposed = step.exposed_names.contains(&call.name);
        if run.managed_context && (!context_item.is_some_and(|item| item.enabled) || !exposed) {
            event_log.append(Event::ContextCallRejected {
                call_id: call.call_id.clone(),
                decision_id: run.context.snapshot.decision_id.clone(),
                context_id: context_item.map(|item| item.identity.id.clone()),
            });
            let completed = event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: "context_disabled: capability is not enabled for this request".to_owned(),
                is_error: true,
            });
            step.protected.insert(completed.event_id);
            step.errors = step.errors.saturating_add(1);
            return Ok(());
        }

        let internal = matches!(
            call.name.as_str(),
            context_state::CONTEXT_UNFOLD
                | context_state::CONTEXT_READ
                | RUNTIME_COMPLETE_TOOL_NAME
                | MEMORY_SEARCH_TOOL_NAME
                | MEMORY_READ_TOOL_NAME
        );
        if !internal
            && (!check_loop(&mut run.guard, step, event_log, &call, interaction_kind)?
                || !permitted(run.run_id, control, step, event_log, &call).await?)
        {
            return Ok(());
        }
        if let Some(item) = context_item {
            event_log.append(Event::ContextCallStarted {
                call_id: call.call_id.clone(),
                decision_id: run.context.snapshot.decision_id.clone(),
                context_id: item.identity.id.clone(),
            });
        }

        match call.name.as_str() {
            context_state::CONTEXT_UNFOLD | context_state::CONTEXT_READ => {
                let outcome = if call.name == context_state::CONTEXT_UNFOLD {
                    let changed = run.context.unfold(&call);
                    match &changed {
                        Ok(Some(id)) => {
                            // Expanding run-local context is progress, never validation.
                            step.progress = true;
                            event_log.append(Event::ContextItemUnfolded {
                                call_id: call.call_id.clone(),
                                decision_id: run.context.snapshot.decision_id.clone(),
                                context_id: id.clone(),
                            });
                        }
                        Err(_) => {
                            event_log.append(Event::ContextCallRejected {
                                call_id: call.call_id.clone(),
                                decision_id: run.context.snapshot.decision_id.clone(),
                                context_id: run.context.requested_identity(&call),
                            });
                        }
                        Ok(None) => {}
                    }
                    changed.map(|_| "context_unfolded: normal content is available on the next model request".to_owned())
                } else {
                    run.context.read(&call)
                };
                let (result, is_error) = match outcome {
                    Ok(content) => (content, false),
                    Err(reason) => (reason.to_owned(), true),
                };
                step.errors = step.errors.saturating_add(usize::from(is_error));
                let completed = event_log.append(Event::ToolCallCompleted {
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    result,
                    is_error,
                });
                step.protected.insert(completed.event_id);
            }
            RUNTIME_COMPLETE_TOOL_NAME => return self.complete_tool(run, step, event_log, call),
            MEMORY_SEARCH_TOOL_NAME | MEMORY_READ_TOOL_NAME => {
                let memory = self
                    .long_memory
                    .get(&run.workspace_id)
                    .expect("workspace memory was validated above");
                let tool_result = if call.name == MEMORY_SEARCH_TOOL_NAME {
                    memory_search_result(memory, &call)
                } else {
                    memory_read_result(memory, &call)
                };
                let result_text = tool_result_text(&tool_result);
                if tool_result.is_error {
                    step.errors = step.errors.saturating_add(1);
                }
                let completed = event_log.append(Event::ToolCallCompleted {
                    call_id: call.call_id.clone(),
                    name: call.name,
                    result: result_text,
                    is_error: tool_result.is_error,
                });
                step.protected.insert(completed.event_id);
            }
            CREATE_PLAN_TOOL_NAME | UPDATE_PLAN_TOOL_NAME => {
                return self.plan(run, step, event_log, call).await;
            }
            _ => {
                return self
                    .execute_tool(run, step, event_log, call, interaction_kind)
                    .await;
            }
        }
        Ok(())
    }

    fn complete_tool(
        &self,
        run: &ActiveRun<'_>,
        step: &mut ToolStep,
        event_log: &mut dyn RuntimeEventLog,
        call: ToolCallItem,
    ) -> Result<(), RunEnd> {
        let model_step = run.model_step;
        let completion_required = self.terminal_controller_policy.is_typed()
            && run.terminal == TerminalControllerState::CompletionRequired;
        let completion_eligible = self.terminal_controller_policy
            == TerminalControllerPolicy::AdvisoryV18
            || completion_required;
        let completion = if step.sole_completion && completion_eligible {
            runtime_completion_output(&call)
        } else if !completion_eligible {
            Err("runtime_complete is not eligible until successful validation enters completion-required state".to_owned())
        } else {
            Err("runtime_complete must be the only tool call in a model response; finish any other tool calls first, then submit completion on the next turn".to_owned())
        };
        let (result, completion_output) = match completion {
            Ok(output) => ("runtime completion accepted".to_owned(), Some(output)),
            Err(message) => (message, None),
        };
        let completed = event_log.append(Event::ToolCallCompleted {
            call_id: call.call_id,
            name: call.name,
            result,
            is_error: completion_output.is_none(),
        });
        step.protected.insert(completed.event_id);
        if let Some(output) = completion_output {
            if completion_required {
                event_log.append(Event::TerminalControlTransition {
                    model_step,
                    policy: self.terminal_controller_policy,
                    from: run.terminal,
                    to: TerminalControllerState::Completed,
                    reason: TerminalControllerTransitionReason::CompletionAccepted,
                });
            }
            return Err(RunEnd::Completed(Some(output)));
        }
        step.errors = step.errors.saturating_add(1);

        Ok(())
    }

    async fn plan(
        &mut self,
        run: &ActiveRun<'_>,
        step: &mut ToolStep,
        event_log: &mut dyn RuntimeEventLog,
        call: ToolCallItem,
    ) -> Result<(), RunEnd> {
        let model_step = run.model_step;
        let control = run.control;
        let goal = call
            .arguments
            .get("goal")
            .and_then(serde_json::Value::as_str)
            .filter(|goal| !goal.trim().is_empty());
        let Some(goal) = goal else {
            let completed = event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: "plan tool requires a non-empty goal".to_owned(),
                is_error: true,
            });
            step.protected.insert(completed.event_id);
            step.errors = step.errors.saturating_add(1);
            return Ok(());
        };
        let constraints = call
            .arguments
            .get("constraints")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]));
        let previous_plan = event_log
            .history()
            .iter()
            .rev()
            .find_map(|event| match &event.event {
                Event::PlanUpdated { entries, .. } => Some(entries.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let planner_alias = run
            .policy
            .as_ref()
            .map(|policy| {
                policy
                    .planning_model
                    .as_deref()
                    .unwrap_or(&policy.default_model)
            })
            .or(step.alias.as_deref())
            .unwrap_or_else(|| self.model.model_id().unwrap_or("default"))
            .to_owned();
        let planner_input = serde_json::json!({
            "task": goal,
            "constraints": constraints,
            "operation": if call.name == CREATE_PLAN_TOOL_NAME { "create" } else { "revise" },
            "current_plan": previous_plan,
            "response_format": {"entries": [{"id": "stable-id", "content": "actionable task", "status": "pending|in_progress|completed"}]}
        });
        let mut planner_request = step.request.clone();
        planner_request.input = format!(
            "Produce a concise actionable plan using only the supplied conversation and memory context. Do not call tools. Return only a JSON object with an entries array. Keep stable IDs from current_plan where an item remains the same. Input: {}",
            planner_input
        );
        planner_request.tool_choice = ToolChoice::Auto;
        let started = Instant::now();
        let planned = match control.cancellation.as_ref() {
            Some(cancellation) => tokio::select! {
                biased;
                () = cancellation.cancelled() => None,
                result = self.model.complete_with_model(planner_request, &planner_alias) => Some(result),
            },
            None => Some(
                self.model
                    .complete_with_model(planner_request, &planner_alias)
                    .await,
            ),
        };
        let Some(planned) = planned else {
            event_log.append(Event::PlanDelegationObserved {
                model_step,
                model_alias: planner_alias,
                succeeded: false,
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                usage: None,
            });
            event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: CANCELLED_TOOL_RESULT.to_owned(),
                is_error: true,
            });
            return Err(RunEnd::Cancelled);
        };
        let (plan_entries, failure, usage) = match planned {
            Ok(result) => {
                let usage = result
                    .response
                    .as_ref()
                    .map(|response| response.usage.clone());
                let parsed = result
                    .final_output
                    .as_deref()
                    .and_then(|output| serde_json::from_str::<PlanToolOutput>(output).ok())
                    .ok_or_else(|| {
                        "planning model did not return valid JSON plan entries".to_owned()
                    })
                    .and_then(validate_plan_entries);
                match parsed {
                    Ok(entries) => (Some(entries), None, usage),
                    Err(error) => (None, Some(error), usage),
                }
            }
            Err(error) => (None, Some(format!("planning model failed: {error}")), None),
        };
        event_log.append(Event::PlanDelegationObserved {
            model_step,
            model_alias: planner_alias,
            succeeded: plan_entries.is_some(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            usage,
        });
        if let Some(entries) = plan_entries {
            event_log.append(Event::PlanUpdated {
                plan_id: "current".to_owned(),
                entries: entries.clone(),
            });
            step.progress = true;
            let completed = event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: serde_json::to_string(&entries)
                    .unwrap_or_else(|_| "plan updated".to_owned()),
                is_error: false,
            });
            step.protected.insert(completed.event_id);
        } else {
            let error = failure.unwrap_or_else(|| "plan generation failed".to_owned());
            let completed = event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: error,
                is_error: true,
            });
            step.protected.insert(completed.event_id);
            step.errors = step.errors.saturating_add(1);
        }

        Ok(())
    }

    async fn execute_tool(
        &mut self,
        run: &mut ActiveRun<'_>,
        step: &mut ToolStep,
        event_log: &mut dyn RuntimeEventLog,
        call: ToolCallItem,
        interaction_kind: ToolInteractionKind,
    ) -> Result<(), RunEnd> {
        let run_id = run.run_id;
        let control = run.control;
        let execution_request = ToolExecutionRequest {
            run_id: run_id.clone(),
            call: call.clone(),
        };
        let execution_started = Instant::now();
        let execution = match control.cancellation.as_ref() {
            None => self.runner.execute(execution_request).await,
            Some(cancellation) => {
                let outcome = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => None,
                    execution = self.runner.execute(execution_request) => {
                        Some(execution)
                    }
                };
                match outcome {
                    Some(execution) => execution,
                    None => {
                        event_log.append(Event::ToolExecutionObserved {
                            call_id: call.call_id.clone(),
                            elapsed_ms: u64::try_from(execution_started.elapsed().as_millis())
                                .unwrap_or(u64::MAX),
                            outcome: ModelCallOutcome::Cancelled,
                        });
                        // Dropping the execution kills a
                        // shell call's process group. The call
                        // was requested, so it must complete.
                        event_log.append(Event::ToolCallCompleted {
                            call_id: call.call_id.clone(),
                            name: call.name.clone(),
                            result: CANCELLED_TOOL_RESULT.to_owned(),
                            is_error: true,
                        });
                        return Err(RunEnd::Cancelled);
                    }
                }
            }
        };
        event_log.append(Event::ToolExecutionObserved {
            call_id: call.call_id.clone(),
            elapsed_ms: u64::try_from(execution_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            outcome: if execution.is_ok() {
                ModelCallOutcome::Succeeded
            } else {
                ModelCallOutcome::Failed
            },
        });
        let execution = match execution {
            Ok(execution) => execution,
            Err(error) => {
                return Err(RunEnd::Failed(format!("runner failed: {error}")));
            }
        };
        for output in execution.output {
            let event = match output {
                RunnerOutput::Stdout(chunk) => Event::CommandOutput {
                    stream: OutputStream::Stdout,
                    chunk,
                },
                RunnerOutput::Stderr(chunk) => Event::CommandOutput {
                    stream: OutputStream::Stderr,
                    chunk,
                },
            };
            let output = event_log.append(event);
            step.protected.insert(output.event_id);
        }
        let tool_result = execution.result;
        if tool_result.is_error {
            step.errors = step.errors.saturating_add(1);
        }
        if tool_execution_made_state_progress(interaction_kind, tool_result.is_error) {
            step.progress = true;
        }
        if !tool_result.is_error && tool_interaction_validates_state(interaction_kind) {
            step.validated = true;
        }
        run.guard
            .observe_execution(&call, interaction_kind, &tool_result);
        let result_text = tool_result_text(&tool_result);
        let completed = event_log.append(Event::ToolCallCompleted {
            call_id: call.call_id.clone(),
            name: call.name,
            result: result_text,
            is_error: tool_result.is_error,
        });
        step.protected.insert(completed.event_id);

        Ok(())
    }
}

fn check_loop(
    guard: &mut ToolLoopGuard,
    step: &mut ToolStep,
    event_log: &mut dyn RuntimeEventLog,
    call: &ToolCallItem,
    interaction_kind: ToolInteractionKind,
) -> Result<bool, RunEnd> {
    match guard.evaluate(call, interaction_kind) {
        ToolLoopDecision::Execute => {}
        ToolLoopDecision::Reuse {
            fingerprint,
            source_call_id,
            source_result,
            repeat_count,
        } => {
            let reused = event_log.append(Event::ToolCallReused {
                call_id: call.call_id.clone(),
                source_call_id: source_call_id.clone(),
                fingerprint,
                repeat_count,
            });
            step.protected.insert(reused.event_id);
            let tool_result =
                reused_tool_result(call, &source_call_id, repeat_count, &source_result);
            let result_text = tool_result_text(&tool_result);
            let completed = event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: result_text,
                is_error: false,
            });
            step.protected.insert(completed.event_id);
            if tool_interaction_validates_state(interaction_kind) {
                step.validated = true;
            }
            return Ok(false);
        }
        ToolLoopDecision::Block {
            fingerprint,
            repeat_count,
            terminal,
        } => {
            let blocked = event_log.append(Event::ToolCallLoopBlocked {
                call_id: call.call_id.clone(),
                fingerprint,
                repeat_count,
            });
            step.protected.insert(blocked.event_id);
            let tool_result = blocked_tool_result(call, repeat_count);
            let result_text = tool_result_text(&tool_result);
            let completed = event_log.append(Event::ToolCallCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: result_text,
                is_error: true,
            });
            step.protected.insert(completed.event_id);
            step.errors = step.errors.saturating_add(1);
            if terminal {
                return Err(RunEnd::Failed(format!(
                    "tool_loop_detected: {} repeated the same successful call {} times without a state-changing tool",
                    call.name, repeat_count
                )));
            }
            return Ok(false);
        }
    }

    Ok(true)
}

async fn permitted(
    run_id: &RunId,
    control: &RunControl,
    step: &mut ToolStep,
    event_log: &mut dyn RuntimeEventLog,
    call: &ToolCallItem,
) -> Result<bool, RunEnd> {
    if let Some(gate) = control.permissions.as_ref() {
        let decision = match gate.policy.rule_for(&call.name, &call.arguments) {
            // Allowed calls record nothing, so a host that
            // gates only shell leaves reads untouched.
            ToolPermissionRule::Allow => None,
            ToolPermissionRule::Deny => Some(PermissionDecision {
                outcome: ToolPermissionOutcome::Denied,
                scope: ToolPermissionScope::Once,
                source: ToolPermissionSource::Policy,
            }),
            ToolPermissionRule::Ask => match session_decision(&event_log.history(), &call.name) {
                Some(outcome @ ToolPermissionOutcome::Allowed)
                | Some(outcome @ ToolPermissionOutcome::Denied) => Some(PermissionDecision {
                    outcome,
                    scope: ToolPermissionScope::Session,
                    source: ToolPermissionSource::SessionRule,
                }),
                Some(ToolPermissionOutcome::Cancelled) | None => {
                    let requested = event_log.append(Event::ToolCallPermissionRequested {
                        call_id: call.call_id.clone(),
                    });
                    step.protected.insert(requested.event_id);
                    Some(
                        request_permission(
                            gate.approver.as_ref(),
                            run_id,
                            call,
                            control.cancellation.as_ref(),
                        )
                        .await,
                    )
                }
            },
        };
        if let Some(decision) = decision {
            let resolved = event_log.append(Event::ToolCallPermissionResolved {
                call_id: call.call_id.clone(),
                outcome: decision.outcome,
                scope: decision.scope,
                source: decision.source,
            });
            step.protected.insert(resolved.event_id);
            match decision.outcome {
                ToolPermissionOutcome::Allowed => {}
                ToolPermissionOutcome::Denied => {
                    // The model reads the refusal as an
                    // ordinary failed call and can adapt.
                    let completed = event_log.append(Event::ToolCallCompleted {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        result: permission_denied_result(&call.name, decision.source),
                        is_error: true,
                    });
                    step.protected.insert(completed.event_id);
                    step.errors = step.errors.saturating_add(1);
                    return Ok(false);
                }
                ToolPermissionOutcome::Cancelled => {
                    event_log.append(Event::ToolCallCompleted {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        result: CANCELLED_TOOL_RESULT.to_owned(),
                        is_error: true,
                    });
                    return Err(RunEnd::Cancelled);
                }
            }
        }
    }

    Ok(true)
}
