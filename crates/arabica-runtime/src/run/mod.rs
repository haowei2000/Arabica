//! One message run owns its pinned configuration and step-to-step state.
use super::*;
use arabica_model::ImageInput;

mod model;
mod tools;

pub(super) struct ActiveRun<'a> {
    session_id: &'a SessionId,
    run_id: &'a RunId,
    control: &'a RunControl,
    content: &'a str,
    images: &'a [ImageInput],
    workspace_id: WorkspaceId,
    disclosure: DisclosureLevel,
    policy: Option<BlendRoutingPolicy>,
    policy_fingerprint: String,
    catalog_tools: Vec<ToolDefinition>,
    managed_context: bool,
    context: context_state::RunContext,
    protected: HashSet<EventId>,
    economics: PointerGcRunEconomics,
    guard: ToolLoopGuard,
    terminal: TerminalControllerState,
    progress: ProgressWindow,
    model_step: usize,
}

#[derive(Default)]
struct ProgressWindow {
    consecutive: usize,
    steps: usize,
    errors: usize,
    previous_errors: Option<bool>,
}

struct ToolStep {
    request: ModelRunRequest,
    alias: Option<String>,
    exposed_names: BTreeSet<String>,
    protected: HashSet<EventId>,
    sole_completion: bool,
    progress: bool,
    validated: bool,
    errors: usize,
}

// A terminal outcome stops all remaining work in this step. Only execute_run
// writes the final event, after any call-specific observations are recorded.
enum RunEnd {
    Completed(Option<String>),
    Failed(String),
    Cancelled,
    Runtime(RuntimeError),
}

impl From<RuntimeError> for RunEnd {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}
impl<M: ModelProvider, R: RunnerEnvironment> CoreRuntime<M, R> {
    pub(super) fn start_run<'a>(
        &self,
        session_id: &'a SessionId,
        run_id: &'a RunId,
        control: &'a RunControl,
        content: &'a str,
        images: &'a [ImageInput],
        event_log: &mut dyn RuntimeEventLog,
    ) -> Result<ActiveRun<'a>, RuntimeError> {
        if content.trim().is_empty() && images.is_empty() {
            return Err(RuntimeError::new(
                RuntimeErrorKind::InvalidInput,
                "message.send content must not be empty",
            ));
        }
        if self.history_projection == HistoryProjection::ExactTranscript
            && self.compaction_strategy != RuntimeCompactionStrategy::Disabled
        {
            return Err(RuntimeError::new(
                RuntimeErrorKind::InvalidConfiguration,
                "HistoryProjection::ExactTranscript cannot be combined with a compaction strategy other than Disabled",
            ));
        }
        if images.len() > arabica_model::ImageInput::MAX_IMAGES {
            return Err(RuntimeError::new(
                RuntimeErrorKind::InvalidInput,
                "At most 4 images are allowed per message",
            ));
        }
        for image in images {
            image
                .validate()
                .map_err(|message| RuntimeError::new(RuntimeErrorKind::InvalidInput, message))?;
        }
        let (workspace_id, disclosure) = {
            let session = self.session_ref(session_id)?;
            (session.workspace_id.clone(), session.disclosure)
        };
        event_log.append(Event::RunStarted);
        event_log.append(Event::MessageAccepted {
            images: images.to_vec(),
            content: content.to_owned(),
        });
        // A run keeps one immutable routing recipe even if the host
        // changes the session's default model while this run awaits.
        let pinned_blend_policy = self.blend_policy.clone();
        let policy_fingerprint = pinned_blend_policy.as_ref().map_or_else(
            || "single_model".to_owned(),
            |policy| {
                let bytes = serde_json::to_vec(policy).unwrap_or_default();
                hex::encode(Sha256::digest(bytes))
            },
        );
        let pinned_context_policy = self.context_policy.clone();
        let mut catalog_tools = self.tools.clone();
        // Typed completion synthesizes this schema in its final request.
        if self.terminal_controller_policy.is_typed()
            && !catalog_tools
                .iter()
                .any(|tool| tool.name == RUNTIME_COMPLETE_TOOL_NAME)
        {
            catalog_tools.push(runtime_complete_tool_definition());
        }
        let pinned_skills = match &self.skill_source {
            Some(source) => source.load()?,
            None => self.skills.clone(),
        };
        let managed_context = pinned_context_policy.is_some() || !pinned_skills.is_empty();
        if managed_context {
            if catalog_tools.iter().any(|tool| {
                matches!(
                    tool.name.as_str(),
                    context_state::CONTEXT_UNFOLD | context_state::CONTEXT_READ
                )
            }) {
                return Err(RuntimeError::new(
                    RuntimeErrorKind::InvalidConfiguration,
                    "context control tool names are reserved",
                ));
            }
            catalog_tools.push(context_state::control_definition(
                context_state::CONTEXT_UNFOLD,
            ));
            if !pinned_skills.is_empty() {
                catalog_tools.push(context_state::control_definition(
                    context_state::CONTEXT_READ,
                ));
            }
        }
        let context_snapshot = context::resolve_catalog(
            &catalog_tools,
            &self.context_identities,
            &pinned_skills,
            pinned_context_policy.as_ref(),
            format!("{run_id}:context"),
        )?;
        if self.terminal_controller_policy.is_typed()
            && !context_snapshot.items.iter().any(|item| {
                item.enabled
                    && item.exposed_name == RUNTIME_COMPLETE_TOOL_NAME
                    && item.identity.kind == arabica_protocol::ContextSourceKind::Tool
            })
        {
            return Err(RuntimeError::new(
                RuntimeErrorKind::InvalidConfiguration,
                "context policy must enable runtime_complete for typed completion",
            ));
        }
        let run_context = context_state::RunContext::new(context_snapshot.clone(), pinned_skills);
        event_log.append(Event::ContextRunResolved {
            snapshot: context_snapshot,
        });

        Ok(ActiveRun {
            session_id,
            run_id,
            control,
            content,
            images,
            workspace_id,
            disclosure,
            policy: pinned_blend_policy,
            policy_fingerprint,
            catalog_tools,
            managed_context,
            context: run_context,
            protected: HashSet::new(),
            economics: PointerGcRunEconomics::default(),
            guard: ToolLoopGuard::default(),
            terminal: TerminalControllerState::Working,
            progress: ProgressWindow::default(),
            model_step: 0,
        })
    }

    pub(super) async fn execute_run(
        &mut self,
        mut run: ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
    ) -> Result<(), RuntimeError> {
        let outcome = loop {
            if run.model_step >= self.max_model_steps_per_run {
                break self.hard_stop(
                    &run,
                    event_log,
                    AgentLoopTerminationReason::ModelStepLimit,
                    format!(
                        "agent loop exceeded {} model steps",
                        self.max_model_steps_per_run
                    ),
                );
            }
            if run.control.is_cancelled() {
                break RunEnd::Cancelled;
            }
            if let Err(end) = self.advance_step(&mut run, event_log).await {
                break end;
            }
            run.model_step += 1;
        };
        let event = match outcome {
            RunEnd::Cancelled => return self.finish_cancelled(run.run_id, event_log).await,
            RunEnd::Failed(message) => Event::RunFailed { message },
            RunEnd::Completed(output) => Event::RunCompleted { output },
            RunEnd::Runtime(error) => return Err(error),
        };
        event_log.append(event);
        Ok(())
    }

    async fn advance_step(
        &mut self,
        run: &mut ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
    ) -> Result<(), RunEnd> {
        let (mut step, calls) = self.model_step(run, event_log).await?;
        for call in calls {
            self.handle_tool(run, &mut step, event_log, call).await?;
        }
        self.finish_step(run, step, event_log)
    }

    fn hard_stop(
        &self,
        run: &ActiveRun<'_>,
        event_log: &mut dyn RuntimeEventLog,
        reason: AgentLoopTerminationReason,
        message: String,
    ) -> RunEnd {
        let model_step = run.model_step;
        let consecutive_no_progress_steps = run.progress.consecutive;
        event_log.append(Event::AgentLoopTerminated {
            model_step,
            reason,
            consecutive_no_progress_steps,
        });
        if self.terminal_controller_policy.is_typed() {
            event_log.append(Event::TerminalControlTransition {
                model_step,
                policy: self.terminal_controller_policy,
                from: run.terminal,
                to: TerminalControllerState::Failed,
                reason: TerminalControllerTransitionReason::DeterministicHardStop,
            });
        }

        RunEnd::Failed(message)
    }

    fn finish_step(
        &self,
        run: &mut ActiveRun<'_>,
        mut step: ToolStep,
        event_log: &mut dyn RuntimeEventLog,
    ) -> Result<(), RunEnd> {
        let model_step = run.model_step;
        if self.terminal_controller_policy.is_typed() {
            let transition = if step.errors > 0 {
                Some((
                    TerminalControllerState::Working,
                    TerminalControllerTransitionReason::ToolError,
                ))
            } else if step.validated {
                Some((
                    TerminalControllerState::CompletionRequired,
                    TerminalControllerTransitionReason::ValidationSucceeded,
                ))
            } else if step.progress {
                Some((
                    TerminalControllerState::Working,
                    TerminalControllerTransitionReason::StateProgress,
                ))
            } else {
                None
            };
            if let Some((next_state, reason)) = transition
                && run.terminal != next_state
            {
                event_log.append(Event::TerminalControlTransition {
                    model_step,
                    policy: self.terminal_controller_policy,
                    from: run.terminal,
                    to: next_state,
                    reason,
                });
                run.terminal = next_state;
            }
        }

        let window = &mut run.progress;
        if step.progress {
            window.consecutive = 0;
            window.steps = 0;
            window.errors = 0;
            window.previous_errors = None;
        } else {
            window.consecutive = window.consecutive.saturating_add(1);
            window.steps = window.steps.saturating_add(1);
            window.errors = window.errors.saturating_add(step.errors);
        }
        let mut recovered_clean_window = false;
        if window.steps >= DEFAULT_COMPLETION_ADVISORY_NO_PROGRESS_STEPS {
            let window_had_errors = window.errors > 0;
            recovered_clean_window = window.previous_errors == Some(true) && !window_had_errors;
            if window.previous_errors != Some(window_had_errors) {
                let advisory = event_log.append(Event::AgentProgressAdvisory {
                    model_step,
                    consecutive_no_progress_steps: window.consecutive,
                    message: completion_advisory_message(
                        window.consecutive,
                        window.steps,
                        window.errors,
                    ),
                });
                step.protected.insert(advisory.event_id);
            }
            window.previous_errors = Some(window_had_errors);
            window.steps = 0;
            window.errors = 0;
        }

        let consecutive_no_progress_steps = window.consecutive;
        if consecutive_no_progress_steps >= self.max_model_steps_without_progress
            && !recovered_clean_window
        {
            let message = format!(
                "agent_no_progress: no successful state-changing tool completed in {consecutive_no_progress_steps} consecutive model steps"
            );
            return Err(self.hard_stop(
                run,
                event_log,
                AgentLoopTerminationReason::NoStateProgress,
                message,
            ));
        }
        run.protected = step.protected;
        Ok(())
    }
}
