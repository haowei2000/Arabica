use super::*;
use arabica_model::{ShortMemoryEntry, ShortMemoryItem};
use arabica_protocol::{CommandId, DisclosureLevel, EventId, EventMetadata};
use arabica_provider::{EchoModel, ModelProvider, ModelRunRequest, ModelRunResult, ProviderError};
use arabica_runner::{
    NoopRunner, RunnerEnvironment, RunnerError, RunnerOutput, ToolExecutionRequest,
    ToolExecutionResult,
};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug)]
struct RecordingModel {
    request: Option<ModelRunRequest>,
    result: Result<ModelRunResult, ProviderError>,
    cancel_result: Result<bool, ProviderError>,
}

impl RecordingModel {
    fn successful() -> Self {
        Self {
            request: None,
            result: Ok(ModelRunResult {
                final_output: Some("done".to_owned()),
                prepared_request: None,
                response: None,
            }),
            cancel_result: Ok(true),
        }
    }
}

impl ModelProvider for RecordingModel {
    async fn complete(
        &mut self,
        request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        self.request = Some(request);
        self.result.clone()
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
        self.cancel_result.clone()
    }
}

#[derive(Debug)]
struct SequencedModel {
    requests: Vec<ModelRunRequest>,
    results: VecDeque<ModelRunResult>,
}

impl ModelProvider for SequencedModel {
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

#[derive(Debug)]
struct SuccessfulValidationRunner;

impl RunnerEnvironment for SuccessfulValidationRunner {
    fn classify(&self, _call: &ToolCallItem) -> ToolInteractionKind {
        ToolInteractionKind::Validation
    }

    async fn execute(
        &mut self,
        request: ToolExecutionRequest,
    ) -> Result<ToolExecutionResult, RunnerError> {
        Ok(ToolExecutionResult {
            result: ToolResultItem {
                id: None,
                call_id: request.call.call_id,
                name: Some(request.call.name),
                content: vec![ContentBlock::text("validation passed")],
                is_error: false,
            },
            output: Vec::new(),
        })
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
        Ok(false)
    }
}

fn tool_response(call_id: &str, name: &str, arguments: serde_json::Value) -> ModelRunResult {
    ModelRunResult {
        final_output: None,
        prepared_request: None,
        response: Some(arabica_model::RuntimeResponse {
            items: vec![RuntimeItem::ToolCall(ToolCallItem {
                id: None,
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                arguments,
                provider_state: None,
            })],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: arabica_model::RuntimeUsage::default(),
            provider_state: None,
        }),
    }
}

fn text_response(output: &str) -> ModelRunResult {
    ModelRunResult {
        final_output: Some(output.to_owned()),
        prepared_request: None,
        response: Some(arabica_model::RuntimeResponse {
            items: vec![RuntimeItem::Message(arabica_model::MessageItem::text(
                arabica_model::RuntimeRole::Assistant,
                output,
            ))],
            finish_reason: Some(FinishReason::Stop),
            usage: arabica_model::RuntimeUsage::default(),
            provider_state: None,
        }),
    }
}

fn history_event(sequence: u64, event: Event) -> EventEnvelope {
    EventEnvelope::new(
        EventMetadata {
            event_id: EventId::new(format!("event-{sequence}")),
            command_id: CommandId::new("prior-command"),
            workspace_id: WorkspaceId::new("workspace-1"),
            session_id: SessionId::new("session-1"),
            run_id: Some(RunId::new("prior-run")),
            sequence,
            occurred_at_ms: 0,
        },
        event,
    )
}

fn pointer_gc_policy(
    checkpoint_batches: usize,
    effort: usize,
) -> PointerGcProjectionPolicy<'static> {
    PointerGcProjectionPolicy {
        strategy: RuntimeCompactionStrategy::PointerGc,
        allow_new_archive_writes: true,
        ready_archives: None,
        admission_policy: PointerGcAdmissionPolicy::Profitability,
        checkpoint_batches,
        effort,
        model_step: 0,
        max_model_steps: 128,
        continuation_probability_bps: DEFAULT_POINTER_GC_CONTINUATION_BPS,
        cached_input_cost_bps: DEFAULT_POINTER_GC_CACHED_INPUT_COST_BPS,
        minimum_reuse_steps: DEFAULT_POINTER_GC_MIN_REUSE_STEPS,
        economics: PointerGcRunEconomics::default(),
    }
}

struct TestEventLog {
    history: Vec<EventEnvelope>,
    emitted: Vec<Event>,
    next_sequence: u64,
    session_id: SessionId,
    run_id: Option<RunId>,
}

impl TestEventLog {
    fn new(history: &[EventEnvelope], session_id: &SessionId, run_id: Option<&RunId>) -> Self {
        Self {
            history: history.to_vec(),
            emitted: Vec::new(),
            next_sequence: history
                .iter()
                .map(|event| event.sequence)
                .max()
                .unwrap_or_default(),
            session_id: session_id.clone(),
            run_id: run_id.cloned(),
        }
    }
}

impl RuntimeEventLog for TestEventLog {
    fn snapshot(&self) -> Vec<EventEnvelope> {
        self.history.clone()
    }

    fn append(&mut self, event: Event) -> EventEnvelope {
        self.next_sequence += 1;
        let envelope = EventEnvelope::new(
            EventMetadata {
                event_id: EventId::new(format!("event-test-{}", self.next_sequence)),
                command_id: CommandId::new("test-command"),
                workspace_id: WorkspaceId::new("workspace-1"),
                session_id: self.session_id.clone(),
                run_id: self.run_id.clone(),
                sequence: self.next_sequence,
                occurred_at_ms: 0,
            },
            event.clone(),
        );
        self.history.push(envelope.clone());
        self.emitted.push(event);
        envelope
    }
}

async fn handle<M: ModelProvider, R: RunnerEnvironment>(
    runtime: &mut CoreRuntime<M, R>,
    session_id: &SessionId,
    run_id: Option<&RunId>,
    history: &[EventEnvelope],
    command: &Command,
) -> Result<Vec<Event>, RuntimeError> {
    let mut event_log = TestEventLog::new(history, session_id, run_id);
    RuntimeEngine::handle(runtime, session_id, run_id, &mut event_log, command).await?;
    Ok(event_log.emitted)
}

/// Run one Command under host control, failing instead of hanging if a
/// cancellation point is missing.
async fn handle_controlled<M: ModelProvider, R: RunnerEnvironment>(
    runtime: &mut CoreRuntime<M, R>,
    session_id: &SessionId,
    run_id: &RunId,
    control: &RunControl,
    cancel_after: Option<std::time::Duration>,
) -> Vec<Event> {
    let mut event_log = TestEventLog::new(&[], session_id, Some(run_id));
    let command = Command::MessageSend {
        images: Vec::new(),
        content: "do the task".to_owned(),
    };
    let run = RuntimeEngine::handle_with_control(
        runtime,
        session_id,
        Some(run_id),
        &mut event_log,
        &command,
        control,
    );
    let cancel = async {
        if let (Some(delay), Some(cancellation)) = (cancel_after, &control.cancellation) {
            tokio::time::sleep(delay).await;
            cancellation.cancel();
        }
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(run, cancel)
    })
    .await
    .expect("the run must end within five seconds of being cancelled");
    result.expect("the run is handled");
    event_log.emitted
}

/// Every requested tool call must be answered, or the next model request
/// would carry an orphan call that providers reject.
fn assert_every_requested_call_completed(events: &[Event]) {
    let requested = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCallRequested { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let completed = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCallCompleted { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(requested, completed, "requested and completed calls differ");
}

fn opened<M: ModelProvider, R: RunnerEnvironment>(
    model: M,
    runner: R,
    session_id: &SessionId,
) -> CoreRuntime<M, R> {
    let mut runtime = CoreRuntime::new(model, runner);
    runtime
        .open_session(session_id, &WorkspaceId::new("workspace-1"))
        .expect("runtime session opens");
    runtime
}

#[derive(Debug, Default)]
struct HangingModel {
    cancelled: bool,
}

impl ModelProvider for HangingModel {
    async fn complete(
        &mut self,
        _request: ModelRunRequest,
    ) -> Result<ModelRunResult, ProviderError> {
        std::future::pending().await
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, ProviderError> {
        self.cancelled = true;
        Ok(true)
    }
}

#[derive(Debug, Default)]
struct HangingRunner {
    cancelled: bool,
}

impl RunnerEnvironment for HangingRunner {
    async fn execute(
        &mut self,
        _request: ToolExecutionRequest,
    ) -> Result<ToolExecutionResult, RunnerError> {
        std::future::pending().await
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
        self.cancelled = true;
        Ok(true)
    }
}

/// Cancels the run while it executes the first call, then succeeds.
#[derive(Debug)]
struct CancellingRunner {
    cancellation: RunCancellation,
    executed: Vec<String>,
}

impl RunnerEnvironment for CancellingRunner {
    async fn execute(
        &mut self,
        request: ToolExecutionRequest,
    ) -> Result<ToolExecutionResult, RunnerError> {
        self.executed.push(request.call.call_id.clone());
        self.cancellation.cancel();
        Ok(ToolExecutionResult {
            result: ToolResultItem {
                id: None,
                call_id: request.call.call_id,
                name: Some(request.call.name),
                content: vec![ContentBlock::text("inspected")],
                is_error: false,
            },
            output: Vec::new(),
        })
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
        Ok(false)
    }
}

#[derive(Debug, Default)]
struct CountingRunner {
    executed: Vec<String>,
}

impl RunnerEnvironment for CountingRunner {
    async fn execute(
        &mut self,
        request: ToolExecutionRequest,
    ) -> Result<ToolExecutionResult, RunnerError> {
        self.executed.push(request.call.call_id.clone());
        Ok(ToolExecutionResult {
            result: ToolResultItem {
                id: None,
                call_id: request.call.call_id,
                name: Some(request.call.name),
                content: vec![ContentBlock::text("done")],
                is_error: false,
            },
            output: Vec::new(),
        })
    }

    async fn cancel(&mut self, _run_id: &RunId) -> Result<bool, RunnerError> {
        Ok(false)
    }
}

/// Reply to every request the same way, recording how many arrived.
fn fixed_approver(
    decision: PermissionDecision,
) -> tokio::sync::mpsc::UnboundedSender<PermissionRequest> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<PermissionRequest>();
    tokio::spawn(async move {
        while let Some(request) = receiver.recv().await {
            let _ = request.reply.send(decision);
        }
    });
    sender
}

/// Answer the first request, then never answer again: exercises the
/// session-wide allow path, which must not ask a second time.
fn approver_answering_once(
    decision: PermissionDecision,
) -> (
    tokio::sync::mpsc::UnboundedSender<PermissionRequest>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<PermissionRequest>();
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = asked.clone();
    tokio::spawn(async move {
        if let Some(request) = receiver.recv().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = request.reply.send(decision);
        }
        // Hold the receiver open but silent: a second request would hang
        // forever rather than be answered, so the count above is the
        // proof a repeated ask did not happen.
        while receiver.recv().await.is_some() {}
    });
    (sender, asked)
}

/// An approver that receives the request and answers nothing, keeping the
/// reply channel open so a pending decision can be raced against
/// cancellation instead of resolving as a dropped reply.
fn silent_approver() -> tokio::sync::mpsc::UnboundedSender<PermissionRequest> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<PermissionRequest>();
    tokio::spawn(async move {
        let Some(request) = receiver.recv().await else {
            return;
        };
        std::future::pending::<()>().await;
        drop(request);
    });
    sender
}

fn tool_call_message(names: &[&str]) -> ModelRunResult {
    ModelRunResult {
        final_output: None,
        prepared_request: None,
        response: Some(arabica_model::RuntimeResponse {
            items: names
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    RuntimeItem::ToolCall(ToolCallItem {
                        id: None,
                        call_id: format!("call-{}", index + 1),
                        name: (*name).to_owned(),
                        arguments: serde_json::json!({}),
                        provider_state: None,
                    })
                })
                .collect(),
            finish_reason: Some(FinishReason::ToolCalls),
            usage: arabica_model::RuntimeUsage::default(),
            provider_state: None,
        }),
    }
}

fn permission_events(events: &[Event]) -> Vec<&Event> {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::ToolCallPermissionRequested { .. }
                    | Event::ToolCallPermissionResolved { .. }
            )
        })
        .collect()
}

#[tokio::test]
async fn runtime_owns_long_memory_but_not_event_envelopes() {
    let session_id = SessionId::new("session-1");
    let workspace_id = WorkspaceId::new("workspace-1");
    let mut runtime = CoreRuntime::new(EchoModel::default(), NoopRunner);
    runtime
        .open_session(&session_id, &workspace_id)
        .expect("runtime session opens");

    let events = handle(
        &mut runtime,
        &session_id,
        None,
        &[],
        &Command::ContextUpdate {
            path: "memory/preference".to_owned(),
            content: "concise".to_owned(),
        },
    )
    .await
    .expect("context update succeeds");

    assert!(matches!(events.as_slice(), [Event::ContextUpdated { .. }]));
    assert_eq!(
        runtime
            .long_memory(&workspace_id)
            .expect("long memory exists")
            .read("memory/preference", DisclosureLevel::Detail)
            .expect("valid context path"),
        Some(ContextEntry {
            path: "memory/preference".to_owned(),
            content: "concise".to_owned(),
        })
    );

    handle(
        &mut runtime,
        &session_id,
        None,
        &[],
        &Command::ContextSetDisclosure {
            level: DisclosureLevel::Detail,
        },
    )
    .await
    .expect("disclosure update succeeds");
    assert_eq!(
        runtime
            .session(&session_id)
            .expect("runtime session exists")
            .disclosure,
        DisclosureLevel::Detail
    );
}

use crate::blend::*;
use crate::compaction::*;
mod archives;
mod cancellation;
mod completion;
mod context_access;
mod economics;
mod lifecycle;
mod permissions;
mod projection;
mod routing;
mod tools;
