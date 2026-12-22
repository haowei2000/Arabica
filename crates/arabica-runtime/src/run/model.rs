use super::*;
use arabica_provider::ModelRunResult;

impl<M: ModelProvider, R: RunnerEnvironment> CoreRuntime<M, R> {
    pub(super) async fn model_step(
        &mut self,
        run: &mut ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
    ) -> Result<(ToolStep, Vec<ToolCallItem>), RunEnd> {
        let model_step = run.model_step;
        let completion_required = self.terminal_controller_policy.is_typed()
            && run.terminal == TerminalControllerState::CompletionRequired;
        let history = event_log.history();
        let projection = self.project_history(run, &history)?;
        let (mut request, unfolded_ids, folded_ids) =
            self.prepare_request(run, &history, projection, completion_required);
        let route = run.policy.as_ref().map(|policy| {
            (
                policy,
                choose_blend_model(
                    policy,
                    &history,
                    run.run_id,
                    run.progress.consecutive,
                    model_step,
                ),
            )
        });
        drop(history);
        let alias = self.select_route(run, event_log, route, &request)?;
        let exposed_names = request.tools.iter().map(|tool| tool.name.clone()).collect();
        event_log.append(Event::ContextRequestExposed {
            model_step,
            decision_id: run.context.snapshot.decision_id.clone(),
            context_ids: unfolded_ids,
            folded_ids,
        });
        // The planner reuses memory and instructions, but supplies its own input and no tools.
        let model_request = ModelRunRequest {
            input: std::mem::take(&mut request.input),
            tools: std::mem::take(&mut request.tools),
            continuation: std::mem::take(&mut request.continuation),
            ..request.clone()
        };
        let (result, protected) = self
            .invoke_model(run, event_log, model_request, alias.as_deref())
            .await?;
        let calls = self.validate_response(run, event_log, result, completion_required)?;
        let step = ToolStep {
            request,
            alias,
            exposed_names,
            protected,
            sole_completion: calls.len() == 1 && calls[0].name == RUNTIME_COMPLETE_TOOL_NAME,
            progress: false,
            validated: false,
            errors: 0,
        };
        Ok((step, calls))
    }

    fn project_history(
        &mut self,
        run: &mut ActiveRun<'_>,
        history: &[EventEnvelope],
    ) -> Result<ModelStepProjection, RuntimeError> {
        let async_fbgc = self.async_file_backed_gc_active();
        let model_step = run.model_step;
        let session_id = run.session_id;
        let run_id = run.run_id;
        let workspace_id = &run.workspace_id;
        let protected_event_ids = &run.protected;
        if !self.background_file_backed_gc.is_empty() {
            self.collect_completed_file_backed_gc(workspace_id, run_id, &mut run.economics);
        }
        let ready_archives = async_fbgc.then(|| {
            self.ready_file_backed_archives
                .get(workspace_id)
                .cloned()
                .unwrap_or_default()
        });
        let projection_policy = PointerGcProjectionPolicy {
            strategy: self.compaction_strategy,
            allow_new_archive_writes: !async_fbgc,
            ready_archives: ready_archives.as_ref(),
            admission_policy: self.pointer_gc_admission_policy,
            checkpoint_batches: self.pointer_gc_checkpoint_batches,
            effort: self.pointer_gc_effort,
            model_step,
            max_model_steps: self.max_model_steps_per_run,
            continuation_probability_bps: self.pointer_gc_continuation_probability_bps,
            cached_input_cost_bps: self.pointer_gc_cached_input_cost_bps,
            minimum_reuse_steps: self.pointer_gc_min_reuse_steps,
            economics: run.economics,
        };
        let projection = {
            let memory = self.long_memory.get_mut(workspace_id).ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorKind::SessionNotOpen,
                    format!(
                        "workspace long memory {workspace_id} is not open for session {session_id}"
                    ),
                )
            })?;
            project_model_step(
                history,
                run_id,
                protected_event_ids,
                &self.short_memory_policy,
                projection_policy,
                self.history_projection,
                memory,
            )?
        };
        if !async_fbgc && let Some(observation) = projection.pointer_gc_admission.clone() {
            if observation.admitted {
                run.economics.observe_admission(&observation);
            }
            if let Some(sink) = &mut self.pointer_gc_observation_sink {
                sink.record(&observation);
            }
            self.pointer_gc_admission_observations.push(observation);
        }
        if async_fbgc && !self.background_file_backed_gc.contains_key(workspace_id) {
            let history = history.to_vec();
            let run_id = run_id.clone();
            let protected_event_ids = protected_event_ids.clone();
            let policy = self.short_memory_policy.clone();
            let archive_store = self.archive_store.clone();
            let history_projection = self.history_projection;
            let background_policy = PointerGcProjectionPolicy {
                allow_new_archive_writes: true,
                ready_archives: None,
                ..projection_policy
            };
            let task = std::thread::Builder::new()
                .name("structure-file-backed-gc".to_owned())
                .spawn(move || {
                    let mut memory = archive_store.open_manager()?;
                    let projection = project_model_step(
                        &history,
                        &run_id,
                        &protected_event_ids,
                        &policy,
                        background_policy,
                        history_projection,
                        &mut memory,
                    )?;
                    Ok(BackgroundFileBackedGcOutcome {
                        observation: projection.pointer_gc_admission,
                        committed_archive_ids: projection.committed_archive_ids,
                    })
                });
            match task {
                Ok(task) => {
                    self.background_file_backed_gc
                        .insert(workspace_id.clone(), task);
                }
                Err(error) => {
                    self.background_file_backed_gc_error = Some(error.to_string());
                }
            }
        }
        if let Some(observation) = projection.auto_hydration.clone() {
            self.auto_hydration_observations.push(observation);
        }

        Ok(projection)
    }

    fn prepare_request(
        &self,
        run: &mut ActiveRun<'_>,
        history: &[EventEnvelope],
        projection: ModelStepProjection,
        completion_required: bool,
    ) -> (ModelRunRequest, Vec<String>, Vec<String>) {
        let disclosure = run.disclosure;
        let run_id = run.run_id;
        let long_memory = self
            .long_memory
            .get(&run.workspace_id)
            .expect("workspace memory was validated above")
            .entries(disclosure);
        let continuation =
            exact_run_continuation(history, run_id, &projection.continuation_substitution);
        let run_memory = projection
            .run_memory
            .into_iter()
            .filter(|entry| {
                continuation.is_empty()
                    || !matches!(
                        &entry.item,
                        ShortMemoryItem::ProviderMessage(_)
                            | ShortMemoryItem::Reasoning(_)
                            | ShortMemoryItem::ToolCall(_)
                            | ShortMemoryItem::ToolResult(_)
                    )
            })
            .collect();
        let mut continuation = continuation;
        if completion_required
            && matches!(
                self.terminal_controller_policy,
                TerminalControllerPolicy::TypedCompletionAutoV1
                    | TerminalControllerPolicy::TypedCompletionAutoV2
            )
        {
            continuation.push(RuntimeItem::Message(MessageItem::text(
                RuntimeRole::System,
                AUTO_COMPLETION_REQUIRED_MESSAGE,
            )));
        }
        let request_context = run.context.prepare(
            &run.catalog_tools,
            &self.system_instructions,
            completion_required,
        );
        let request = ModelRunRequest {
            images: run.images.to_vec(),
            session_id: run.session_id.clone(),
            run_id: run_id.clone(),
            input: run.content.to_owned(),
            short_memory: projection.short_memory,
            run_memory,
            long_memory,
            tools: request_context.tools,
            tool_choice: if completion_required
                && self.terminal_controller_policy == TerminalControllerPolicy::TypedCompletionV1
            {
                ToolChoice::Specific {
                    name: RUNTIME_COMPLETE_TOOL_NAME.to_owned(),
                }
            } else {
                ToolChoice::Auto
            },
            continuation,
            disclosure,
            system_instructions: request_context.instructions,
        };

        (
            request,
            request_context.unfolded_ids,
            request_context.folded_ids,
        )
    }

    fn select_route(
        &self,
        run: &ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
        route: Option<(&BlendRoutingPolicy, crate::blend::BlendRouteDecision)>,
        request: &ModelRunRequest,
    ) -> Result<Option<String>, RunEnd> {
        let model_step = run.model_step;
        let run_id = run.run_id;

        let requires_tool_calling = !request.tools.is_empty();
        let requires_typed_completion = matches!(
            &request.tool_choice,
            ToolChoice::Specific { name } if name == RUNTIME_COMPLETE_TOOL_NAME
        );
        let route = if let Some((policy, mut decision)) = route {
            let Some(alias) = capability_eligible_alias(
                policy,
                &decision.model_alias,
                requires_tool_calling,
                requires_typed_completion,
            ) else {
                return Err(RunEnd::Failed(format!(
                    "Blend has no configured model certified for required capabilities (tool_calling={requires_tool_calling}, typed_completion={requires_typed_completion})"
                )));
            };
            let fallback_reason = (alias != decision.model_alias).then(|| {
                decision.reason = BlendRouteReason::CapabilityFallback;
                format!(
                    "model {:?} is not certified for this request",
                    decision.model_alias
                )
            });
            Some((alias, decision, fallback_reason))
        } else {
            None
        };
        event_log.append(Event::ModelRouteSelected {
            model_step,
            decision_id: format!("{run_id}:{model_step}"),
            policy_id: run.policy.as_ref().map_or_else(
                || "single_model".to_owned(),
                |policy| policy.policy_id.clone(),
            ),
            policy_version: run.policy.as_ref().map_or(1, |policy| policy.version),
            policy_fingerprint: run.policy_fingerprint.clone(),
            model_registry_snapshot: self.model.model_registry_snapshot(),
            model_alias: route
                .as_ref()
                .map(|(alias, ..)| alias.clone())
                .or_else(|| self.model.model_id().map(str::to_owned)),
            reason: route.as_ref().map_or_else(
                || "configured_single_model".to_owned(),
                |(_, decision, _)| decision.reason.as_str().to_owned(),
            ),
        });
        Ok(route.map(|(alias, decision, fallback_reason)| {
            event_log.append(Event::ModelRouteExplained {
                model_step,
                desired_model_alias: decision.model_alias,
                selected_model_alias: alias.clone(),
                rule_id: decision.rule_id,
                reason: decision.reason.as_str().to_owned(),
                fallback_reason,
            });
            alias
        }))
    }

    async fn invoke_model(
        &mut self,
        run: &mut ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
        request: ModelRunRequest,
        alias: Option<&str>,
    ) -> Result<(ModelRunResult, HashSet<EventId>), RunEnd> {
        let model_step = run.model_step;
        let decision_id = format!("{}:{model_step}", run.run_id);
        let request_bytes = model_run_request_bytes(&request);
        let control = run.control;
        let model_call_started = Instant::now();
        let completion = async {
            match alias {
                Some(alias) => self.model.complete_with_model(request, alias).await,
                None => self.model.complete(request).await,
            }
        };
        let result = match control.cancellation.as_ref() {
            None => completion.await,
            Some(cancellation) => {
                let outcome = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => None,
                    result = completion => Some(result),
                };
                match outcome {
                    Some(result) => result,
                    // Dropping the call aborts the provider request.
                    None => {
                        event_log.append(Event::ModelCallObserved {
                            model_step,
                            decision_id: decision_id.clone(),
                            elapsed_ms: u64::try_from(model_call_started.elapsed().as_millis())
                                .unwrap_or(u64::MAX),
                            provider_succeeded: false,
                            outcome: ModelCallOutcome::Cancelled,
                            usage: None,
                        });
                        return Err(RunEnd::Cancelled);
                    }
                }
            }
        };
        let mut result = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(request) = error.prepared_request() {
                    event_log.append(Event::ModelRequestPrepared {
                        model_step,
                        request: request.clone(),
                    });
                }
                event_log.append(Event::ModelCallObserved {
                    model_step,
                    decision_id: decision_id.clone(),
                    elapsed_ms: u64::try_from(model_call_started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                    provider_succeeded: false,
                    outcome: ModelCallOutcome::Failed,
                    usage: None,
                });
                if self.terminal_controller_policy.is_typed() {
                    event_log.append(Event::TerminalControlTransition {
                        model_step,
                        policy: self.terminal_controller_policy,
                        from: run.terminal,
                        to: TerminalControllerState::Failed,
                        reason: TerminalControllerTransitionReason::ProviderError,
                    });
                }
                return Err(RunEnd::Failed(format!("model provider failed: {error}")));
            }
        };
        if let Some(request) = result.prepared_request.take() {
            event_log.append(Event::ModelRequestPrepared {
                model_step,
                request,
            });
        }
        let mut model_response_event_ids = HashSet::new();
        if let Some(response) = result.response.as_ref() {
            for (item_index, item) in response.items.iter().enumerate() {
                model_response_event_ids.insert(
                    event_log
                        .append(Event::ModelResponseItem {
                            model_step,
                            item_index,
                            item: item.clone(),
                        })
                        .event_id,
                );
            }
            model_response_event_ids.insert(
                event_log
                    .append(Event::ModelResponseCompleted {
                        model_step,
                        finish_reason: response.finish_reason.clone(),
                        usage: response.usage.clone(),
                        provider_state: response.provider_state.clone(),
                    })
                    .event_id,
            );
        }
        event_log.append(Event::ModelCallObserved {
            model_step,
            decision_id,
            elapsed_ms: u64::try_from(model_call_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            provider_succeeded: true,
            outcome: ModelCallOutcome::Succeeded,
            usage: result
                .response
                .as_ref()
                .map(|response| response.usage.clone()),
        });
        run.economics.observe(request_bytes, &result);

        Ok((result, model_response_event_ids))
    }

    fn validate_response(
        &self,
        run: &ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
        result: ModelRunResult,
        completion_required: bool,
    ) -> Result<Vec<ToolCallItem>, RunEnd> {
        let model_step = run.model_step;
        let response_items = result
            .response
            .as_ref()
            .map(|response| response.items.as_slice())
            .unwrap_or_default();
        let tool_calls: Vec<_> = response_items
            .iter()
            .filter_map(|item| match item {
                RuntimeItem::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect();
        let sole_runtime_completion_call =
            tool_calls.len() == 1 && tool_calls[0].name == RUNTIME_COMPLETE_TOOL_NAME;
        let mixed_assistant_text = result
            .final_output
            .as_deref()
            .is_some_and(|output| !output.trim().is_empty())
            || response_has_nonempty_assistant_text(response_items);
        let permits_mixed_assistant_text =
            self.terminal_controller_policy == TerminalControllerPolicy::TypedCompletionAutoV2;
        let completion_shape_valid = sole_runtime_completion_call
            && (!mixed_assistant_text || permits_mixed_assistant_text)
            && runtime_completion_output(&tool_calls[0]).is_ok();
        if completion_required && !completion_shape_valid {
            event_log.append(Event::TerminalControlTransition {
                model_step,
                policy: self.terminal_controller_policy,
                from: run.terminal,
                to: TerminalControllerState::Failed,
                reason: TerminalControllerTransitionReason::CompletionViolation,
            });
            event_log.append(Event::ModelResponseRejected {
                model_step,
                reason: ModelResponseRejectionReason::TerminalControllerViolation,
                finish_reason: result
                    .response
                    .as_ref()
                    .and_then(|response| response.finish_reason.clone()),
                tool_call_count: tool_calls.len(),
                final_output_present: result
                    .final_output
                    .as_deref()
                    .is_some_and(|output| !output.trim().is_empty()),
            });
            return Err(RunEnd::Failed(
                "typed terminal controller required a sole runtime_complete call".to_owned(),
            ));
        }
        if completion_required
            && completion_shape_valid
            && mixed_assistant_text
            && permits_mixed_assistant_text
        {
            event_log.append(Event::ModelResponseNormalized {
                model_step,
                policy: self.terminal_controller_policy,
                ignored_assistant_text: true,
            });
        }
        if let Some(rejection) = invalid_terminal_response(
            result
                .response
                .as_ref()
                .and_then(|response| response.finish_reason.as_ref()),
            tool_calls.len(),
            result.final_output.as_deref(),
        ) {
            event_log.append(Event::ModelResponseRejected {
                model_step,
                reason: rejection,
                finish_reason: result
                    .response
                    .as_ref()
                    .and_then(|response| response.finish_reason.clone()),
                tool_call_count: tool_calls.len(),
                final_output_present: result
                    .final_output
                    .as_deref()
                    .is_some_and(|output| !output.trim().is_empty()),
            });
            return Err(RunEnd::Failed(
                model_response_rejection_message(rejection).to_owned(),
            ));
        }
        if tool_calls.is_empty() {
            if self.terminal_controller_policy.is_typed() {
                event_log.append(Event::TerminalControlTransition {
                    model_step,
                    policy: self.terminal_controller_policy,
                    from: run.terminal,
                    to: TerminalControllerState::Failed,
                    reason: TerminalControllerTransitionReason::CompletionViolation,
                });
                event_log.append(Event::ModelResponseRejected {
                    model_step,
                    reason: ModelResponseRejectionReason::TerminalControllerViolation,
                    finish_reason: result
                        .response
                        .as_ref()
                        .and_then(|response| response.finish_reason.clone()),
                    tool_call_count: 0,
                    final_output_present: result
                        .final_output
                        .as_deref()
                        .is_some_and(|output| !output.trim().is_empty()),
                });
                return Err(RunEnd::Failed("typed terminal controller requires successful validation followed by runtime_complete".to_owned()));
            }
            return Err(RunEnd::Completed(result.final_output));
        }

        Ok(tool_calls)
    }
}
