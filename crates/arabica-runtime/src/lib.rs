//! Headless runtime core.
//!
//! Runtime projects session events into ephemeral short memory, resolves
//! workspace-scoped long memory, orchestrates model/tool turns, and normalizes
//! runner execution output into canonical protocol events. Session identity,
//! scheduling, event persistence,
//! and event sequencing belong to `arabica-session`.

mod blend;
pub use blend::{
    BlendEvaluationReport, BlendModelEvaluation, BlendPolicyEvaluation, BlendRoutingPolicy,
    BlendToolMatcher, BlendToolRoute, evaluate_blend_history,
};
use blend::{BlendRouteReason, capability_eligible_alias, choose_blend_model};
mod compaction;
use compaction::{
    BackgroundFileBackedGcOutcome, ModelStepProjection, PointerGcProjectionPolicy,
    PointerGcRunEconomics, exact_run_continuation, model_run_request_bytes, project_model_step,
    stable_content_hash,
};
pub use compaction::{
    DeterministicCompactionProjection, DeterministicCompactionTiming,
    project_compaction_for_benchmark,
};

mod context;
mod context_report;
mod run;
mod run_evaluation;
pub use run_evaluation::*;
mod scoring;
pub use scoring::*;
mod accounting;
pub use accounting::*;
mod policy_comparison;
pub use policy_comparison::*;
mod policy_lifecycle;
pub use policy_lifecycle::*;
mod evaluation;
pub use evaluation::*;
mod context_state;
pub use context_report::{ContextItemMetrics, ContextReport, context_report};
mod control;
pub use context::{
    ContextPolicy, SkillDefinition, SkillSource, mcp_context_identity, mcp_server_context_id,
    tool_context_identity,
};
mod long_memory;
mod short_memory;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Instant;

use arabica_model::{
    ContentBlock, FinishReason, MemoryBatchKind, MemoryLoadState, MemoryPointer, MessageItem,
    RuntimeItem, RuntimeRole, ShortMemoryEntry, ShortMemoryItem, ToolCallItem, ToolChoice,
    ToolDefinition, ToolResultItem,
};
use arabica_protocol::{
    AgentLoopTerminationReason, Command, ContextEntry, DisclosureLevel, Event, EventEnvelope,
    EventId, ModelCallOutcome, ModelResponseRejectionReason, OutputStream, RunId, SessionId,
    TerminalControllerPolicy, TerminalControllerState, TerminalControllerTransitionReason,
    ToolInteractionKind, ToolPermissionOutcome, ToolPermissionScope, ToolPermissionSource,
    WorkspaceId,
};
use arabica_provider::{ModelProvider, ModelRunRequest};
use arabica_runner::{
    RunnerEnvironment, RunnerOutput, ToolExecutionRequest, read_file_definition,
    write_file_definition,
};
pub use control::{
    PermissionDecision, PermissionRequest, RunCancellation, RunControl, ToolArgumentPermissionRule,
    ToolPermissionGate, ToolPermissionPolicy, ToolPermissionRule,
};
pub use long_memory::{
    ArchivedMemory, FileArchiveStore, LongMemoryError, LongMemoryErrorKind, LongMemoryManager,
    LongMemoryStore, SqliteArchiveStore,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub use short_memory::{
    DecayMatch, DecayRule, EventBatch, EventMemoryTraits, EventTtl, EventVisibilityDecision,
    KeyAdmissionDecision, KeyAdmissionPolicy, KeyAdmissionSummary, MemoryClass,
    ShortMemoryMaterialization, ShortMemoryPolicy, ShortMemoryProjector, exact_transcript_entries,
};

const DEFAULT_MAX_MODEL_STEPS_PER_RUN: usize = 32;
/// Result recorded for a tool call that was requested but never finished
/// because the host cancelled the run.
const CANCELLED_TOOL_RESULT: &str =
    "cancelled: the run was interrupted before this tool call completed";
const MEMORY_READ_TOOL_NAME: &str = "memory_read";
const MEMORY_SEARCH_TOOL_NAME: &str = "memory_search";
pub const RUNTIME_COMPLETE_TOOL_NAME: &str = "runtime_complete";
pub const CREATE_PLAN_TOOL_NAME: &str = "create_plan";
pub const UPDATE_PLAN_TOOL_NAME: &str = "update_plan";
pub const AUTO_COMPLETION_REQUIRED_MESSAGE: &str = "Structure terminal control: validation succeeded. The only valid next action is exactly one runtime_complete tool call with a non-empty summary. Emit no text and call no other tool.";
const DEFAULT_POINTER_GC_CHECKPOINT_BATCHES: usize = 8;
const DEFAULT_POINTER_GC_EFFORT: usize = 1;
const DEFAULT_POINTER_GC_CONTINUATION_BPS: u32 = 7_500;
const DEFAULT_POINTER_GC_CACHED_INPUT_COST_BPS: u32 = 0;
const DEFAULT_POINTER_GC_MIN_REUSE_STEPS: usize = 8;
const MAX_FILE_BACKED_GC_CHECKPOINT_BATCHES: usize = 4;
const POINTER_GC_CACHE_WARMUP_REQUESTS: u64 = 2;
const DEFAULT_PINNED_ERROR_TOOL_BATCHES: usize = 2;
const DEFAULT_PINNED_INSPECTION_TOOL_BATCHES: usize = 2;

pub(crate) fn cached_regex_is_match(pattern: &str, text: &str) -> bool {
    thread_local! {
        static REGEX_CACHE: std::cell::RefCell<HashMap<String, Option<Regex>>> =
            std::cell::RefCell::new(HashMap::new());
    }
    REGEX_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(opt_re) = map.get(pattern) {
            return opt_re.as_ref().is_some_and(|re| re.is_match(text));
        }
        let compiled = Regex::new(pattern).ok();
        let matched = compiled.as_ref().is_some_and(|re| re.is_match(text));
        map.insert(pattern.to_owned(), compiled);
        matched
    })
}
const DEFAULT_AUTO_HYDRATION_MAX_BYTES: usize = 64 * 1024;
const PROBABILITY_SCALE_BPS: u32 = 10_000;
const FALLBACK_BYTES_PER_TOKEN: usize = 4;
const MAX_AUTOMATIC_TOOL_RESULT_REUSES: usize = 1;
const MAX_BLOCKED_TOOL_LOOP_ATTEMPTS: usize = 1;
const DEFAULT_MAX_MODEL_STEPS_WITHOUT_PROGRESS: usize = 12;
const DEFAULT_COMPLETION_ADVISORY_NO_PROGRESS_STEPS: usize = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeErrorKind {
    SessionAlreadyOpen,
    SessionNotOpen,
    TargetSessionAlreadyOpen,
    MissingRunId,
    MismatchedRunId,
    InvalidInput,
    InvalidLongMemory,
    LongMemoryNotFound,
    RunNotActive,
    Cancellation,
    UnsupportedCommand,
    InvalidConfiguration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeError {
    kind: RuntimeErrorKind,
    message: String,
}

impl RuntimeError {
    pub fn new(kind: RuntimeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> RuntimeErrorKind {
        self.kind
    }
}

impl Display for RuntimeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}

impl Error for RuntimeError {}

#[allow(async_fn_in_trait)]
pub trait RuntimeEventLog: Send {
    /// Return the canonical Session history, including events already emitted
    /// by the active run.
    fn snapshot(&self) -> Vec<EventEnvelope>;

    /// Borrow contiguous histories when available.
    fn history(&self) -> std::borrow::Cow<'_, [EventEnvelope]> {
        self.snapshot().into()
    }

    /// Persist one canonical event through Session-owned identity and
    /// sequencing, returning its official envelope.
    fn append(&mut self, event: Event) -> EventEnvelope;
}

#[allow(async_fn_in_trait)]
pub trait RuntimeEngine {
    fn open_session(
        &mut self,
        session_id: &SessionId,
        workspace_id: &WorkspaceId,
    ) -> Result<(), RuntimeError>;
    fn fork_session(
        &mut self,
        source_session_id: &SessionId,
        target_session_id: &SessionId,
    ) -> Result<(), RuntimeError>;
    fn close_session(&mut self, session_id: &SessionId) -> Result<(), RuntimeError>;

    /// Re-establishes runtime-side state for a session
    /// [`arabica-session`]'s `SessionManager::restore_session` is
    /// reconstructing from a replayed Event history, rather than opening
    /// it fresh.
    ///
    /// The default just calls [`Self::open_session`], which suits an
    /// engine with no state beyond what short-memory projection already
    /// derives from the Event Log on every call. `CoreRuntime` overrides
    /// it to also rebuild long memory, which today lives only in memory
    /// (`LongMemoryManager`) and so does not survive a process restart on
    /// its own: `history` is walked for `context.updated`/`context.deleted`
    /// Events, replayed in order into the reopened manager.
    fn restore_session(
        &mut self,
        session_id: &SessionId,
        workspace_id: &WorkspaceId,
        history: &[EventEnvelope],
    ) -> Result<(), RuntimeError> {
        let _ = history;
        self.open_session(session_id, workspace_id)
    }

    async fn handle(
        &mut self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        event_log: &mut dyn RuntimeEventLog,
        command: &Command,
    ) -> Result<(), RuntimeError>;

    /// Handle a Command with host-supplied control for the run it starts.
    ///
    /// The default ignores `control`, which suits an engine without
    /// cancellation points. `CoreRuntime` overrides it.
    async fn handle_with_control(
        &mut self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        event_log: &mut dyn RuntimeEventLog,
        command: &Command,
        control: &RunControl,
    ) -> Result<(), RuntimeError> {
        let _ = control;
        self.handle(session_id, run_id, event_log, command).await
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeSession {
    pub workspace_id: WorkspaceId,
    pub disclosure: DisclosureLevel,
}

/// Runtime-owned context compaction mode.
///
/// `FileBackedGc` is a lossless compact operation: only TTL-expired, closed
/// event batches are eligible; exact canonical events are persisted before
/// their Provider projection is replaced by a recoverable pointer. It never
/// asks the model to summarize evidence.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeCompactionStrategy {
    #[default]
    Disabled,
    PointerGc,
    FileBackedGc,
}

/// How Runtime represents runs OTHER than the one currently executing.
///
/// `Policy` is the existing TTL/batch-projected history every recorded
/// benchmark campaign depends on: a past run's tool batches decay and
/// compact under `ShortMemoryPolicy`. `ExactTranscript` instead reconstructs
/// each past run directly from its own typed model exchange and tool-call
/// Events. A multi-turn chat host needs this: under `Policy`, a still-fresh
/// past tool batch is loaded whole with `LoadAll`, which expands every event
/// in its batch including the `command.output` Event every successful tool
/// call records. That becomes a `system` message sitting between an
/// assistant `tool_calls` message and its matching `tool` result, an
/// ordering most OpenAI-compatible encoders reject outright.
///
/// `ExactTranscript` conflicts with compaction: PointerGC and FileBackedGC
/// both operate on the same TTL/batch projection this mode bypasses for past
/// runs, so `handle_with_control` rejects the combination before a run
/// starts rather than silently ignoring one of the two settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HistoryProjection {
    #[default]
    Policy,
    ExactTranscript,
}

/// Selects whether PointerGC is admitted by the production profitability gate
/// or by the preregistered mechanism-qualification gate. The qualification
/// mode is explicit evidence-generation configuration; it must not be used
/// for economic-effect estimates.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerGcAdmissionPolicy {
    #[default]
    Profitability,
}

impl RuntimeCompactionStrategy {
    fn enabled(self) -> bool {
        self != Self::Disabled
    }
}

/// One cache-aware PointerGC admission decision made before a Provider call.
///
/// Token values are estimates unless they come from
/// `previous_cached_input_tokens`, which is copied from the preceding real
/// Provider response. The configured continuation probability is a prior;
/// the effective probability incorporates continuations already observed in
/// this run. `weighted_remaining_steps_bps` uses 10,000 units per expected
/// call so the decision stays deterministic and float-free.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PointerGcAdmissionObservation {
    pub run_id: RunId,
    pub model_step: usize,
    pub strategy: RuntimeCompactionStrategy,
    #[serde(default)]
    pub admission_policy: PointerGcAdmissionPolicy,
    pub eligible_batches: usize,
    pub checkpointed_batches: usize,
    pub committed_batches: usize,
    pub new_checkpoint_batches: usize,
    pub removable_bytes_per_call: usize,
    pub estimated_total_saved_tokens_per_call: u64,
    /// Estimated reduction in uncached Provider input per reuse call.
    pub estimated_saved_tokens_per_call: u64,
    /// Provider-price-weighted savings used by admission. A zero cached-input
    /// cost makes this equal to fresh savings; 5,000 bps values cached input
    /// at half the price of uncached input.
    pub estimated_economic_saved_tokens_per_call: u64,
    pub cached_input_cost_bps: u32,
    pub previous_request_bytes: usize,
    pub previous_input_tokens: u64,
    pub previous_cached_input_tokens: u64,
    pub observed_input_tokens: u64,
    pub observed_cached_input_tokens: u64,
    pub estimated_cache_reset_tokens: u64,
    pub used_provider_cache_measurement: bool,
    pub remaining_step_budget: usize,
    pub continuation_probability_bps: u32,
    pub observed_continuations: usize,
    pub effective_continuation_probability_bps: u32,
    pub weighted_remaining_steps_bps: u64,
    pub effort: usize,
    pub effective_effort: usize,
    pub prior_admissions: usize,
    pub reset_debt_tokens: u64,
    pub calls_since_last_admission: usize,
    pub minimum_reuse_steps: usize,
    pub blocked_by_reset_debt: bool,
    pub blocked_by_cooldown: bool,
    pub admitted: bool,
}

/// Optional best-effort telemetry sink for incremental PointerGC decisions.
///
/// Implementations must not mutate Runtime state or canonical evidence. The
/// sink is intentionally infallible so metrics I/O cannot fail an agent run.
pub trait PointerGcObservationSink: std::fmt::Debug + Send {
    fn record(&mut self, observation: &PointerGcAdmissionObservation);
}

/// One exact archive read automatically triggered by a repeated tool call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AutoHydrationObservation {
    pub run_id: RunId,
    pub model_step: usize,
    pub trigger_call_id: String,
    pub archive_path: String,
    pub hydrated_bytes: usize,
}

pub fn plan_tool_definitions() -> Vec<ToolDefinition> {
    [CREATE_PLAN_TOOL_NAME, UPDATE_PLAN_TOOL_NAME]
        .into_iter()
        .map(|name| ToolDefinition {
            name: name.to_owned(),
            description: if name == CREATE_PLAN_TOOL_NAME {
                "Ask the planning model to create a structured plan from the current task context."
            } else {
                "Ask the planning model to revise the current structured plan using the current task context."
            }
            .to_owned(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "goal": { "type": "string", "description": "The goal the plan should achieve" },
                    "constraints": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["goal"],
                "additionalProperties": false
            }),
            strict: None,
        })
        .collect()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum RuntimeArchiveStore {
    #[default]
    Memory,
    File {
        root: PathBuf,
    },
    Sqlite {
        path: PathBuf,
    },
}

impl RuntimeArchiveStore {
    fn open_manager(&self) -> Result<LongMemoryManager, RuntimeError> {
        match self {
            Self::Memory => Ok(LongMemoryManager::default()),
            Self::File { root } => {
                LongMemoryManager::with_file_archive(root).map_err(long_memory_error)
            }
            Self::Sqlite { path } => {
                LongMemoryManager::with_sqlite_archive(path).map_err(long_memory_error)
            }
        }
    }
}

#[derive(Debug)]
pub struct CoreRuntime<M, R> {
    sessions: HashMap<SessionId, RuntimeSession>,
    long_memory: HashMap<WorkspaceId, LongMemoryManager>,
    short_memory_policy: ShortMemoryPolicy,
    compaction_strategy: RuntimeCompactionStrategy,
    async_file_backed_gc: bool,
    background_file_backed_gc:
        HashMap<WorkspaceId, JoinHandle<Result<BackgroundFileBackedGcOutcome, RuntimeError>>>,
    ready_file_backed_archives: HashMap<WorkspaceId, HashSet<String>>,
    background_file_backed_gc_error: Option<String>,
    pointer_gc_checkpoint_batches: usize,
    pointer_gc_effort: usize,
    pointer_gc_continuation_probability_bps: u32,
    pointer_gc_cached_input_cost_bps: u32,
    pointer_gc_min_reuse_steps: usize,
    pointer_gc_admission_policy: PointerGcAdmissionPolicy,
    pointer_gc_admission_observations: Vec<PointerGcAdmissionObservation>,
    auto_hydration_observations: Vec<AutoHydrationObservation>,
    pointer_gc_observation_sink: Option<Box<dyn PointerGcObservationSink>>,
    max_model_steps_per_run: usize,
    max_model_steps_without_progress: usize,
    terminal_controller_policy: TerminalControllerPolicy,
    tools: Vec<ToolDefinition>,
    context_policy: Option<ContextPolicy>,
    skills: Vec<SkillDefinition>,
    skill_source: Option<Box<dyn SkillSource>>,
    context_identities: std::collections::BTreeMap<String, arabica_protocol::ContextIdentity>,
    archive_store: RuntimeArchiveStore,
    history_projection: HistoryProjection,
    system_instructions: Vec<String>,
    blend_policy: Option<BlendRoutingPolicy>,
    model: M,
    runner: R,
}

impl<M, R> CoreRuntime<M, R> {
    pub fn new(model: M, runner: R) -> Self {
        Self {
            sessions: HashMap::new(),
            long_memory: HashMap::new(),
            short_memory_policy: ShortMemoryPolicy::default(),
            compaction_strategy: RuntimeCompactionStrategy::Disabled,
            async_file_backed_gc: false,
            background_file_backed_gc: HashMap::new(),
            ready_file_backed_archives: HashMap::new(),
            background_file_backed_gc_error: None,
            pointer_gc_checkpoint_batches: DEFAULT_POINTER_GC_CHECKPOINT_BATCHES,
            pointer_gc_effort: DEFAULT_POINTER_GC_EFFORT,
            pointer_gc_continuation_probability_bps: DEFAULT_POINTER_GC_CONTINUATION_BPS,
            pointer_gc_cached_input_cost_bps: DEFAULT_POINTER_GC_CACHED_INPUT_COST_BPS,
            pointer_gc_min_reuse_steps: DEFAULT_POINTER_GC_MIN_REUSE_STEPS,
            pointer_gc_admission_policy: PointerGcAdmissionPolicy::Profitability,
            pointer_gc_admission_observations: Vec::new(),
            auto_hydration_observations: Vec::new(),
            pointer_gc_observation_sink: None,
            max_model_steps_per_run: DEFAULT_MAX_MODEL_STEPS_PER_RUN,
            max_model_steps_without_progress: DEFAULT_MAX_MODEL_STEPS_WITHOUT_PROGRESS,
            terminal_controller_policy: TerminalControllerPolicy::AdvisoryV18,
            tools: default_tool_definitions(),
            context_policy: None,
            skills: Vec::new(),
            skill_source: None,
            context_identities: std::collections::BTreeMap::new(),
            archive_store: RuntimeArchiveStore::Memory,
            history_projection: HistoryProjection::default(),
            system_instructions: Vec::new(),
            blend_policy: None,
            model,
            runner,
        }
    }

    pub fn with_short_memory_policy(
        model: M,
        runner: R,
        short_memory_policy: ShortMemoryPolicy,
    ) -> Self {
        Self {
            sessions: HashMap::new(),
            long_memory: HashMap::new(),
            short_memory_policy,
            compaction_strategy: RuntimeCompactionStrategy::Disabled,
            async_file_backed_gc: false,
            background_file_backed_gc: HashMap::new(),
            ready_file_backed_archives: HashMap::new(),
            background_file_backed_gc_error: None,
            pointer_gc_checkpoint_batches: DEFAULT_POINTER_GC_CHECKPOINT_BATCHES,
            pointer_gc_effort: DEFAULT_POINTER_GC_EFFORT,
            pointer_gc_continuation_probability_bps: DEFAULT_POINTER_GC_CONTINUATION_BPS,
            pointer_gc_cached_input_cost_bps: DEFAULT_POINTER_GC_CACHED_INPUT_COST_BPS,
            pointer_gc_min_reuse_steps: DEFAULT_POINTER_GC_MIN_REUSE_STEPS,
            pointer_gc_admission_policy: PointerGcAdmissionPolicy::Profitability,
            pointer_gc_admission_observations: Vec::new(),
            auto_hydration_observations: Vec::new(),
            pointer_gc_observation_sink: None,
            max_model_steps_per_run: DEFAULT_MAX_MODEL_STEPS_PER_RUN,
            max_model_steps_without_progress: DEFAULT_MAX_MODEL_STEPS_WITHOUT_PROGRESS,
            terminal_controller_policy: TerminalControllerPolicy::AdvisoryV18,
            tools: default_tool_definitions(),
            context_policy: None,
            skills: Vec::new(),
            skill_source: None,
            context_identities: std::collections::BTreeMap::new(),
            archive_store: RuntimeArchiveStore::Memory,
            history_projection: HistoryProjection::default(),
            system_instructions: Vec::new(),
            blend_policy: None,
            model,
            runner,
        }
    }

    pub fn with_memory_configuration(
        model: M,
        runner: R,
        short_memory_policy: ShortMemoryPolicy,
        pointer_gc_enabled: bool,
        archive_store: RuntimeArchiveStore,
    ) -> Self {
        Self {
            sessions: HashMap::new(),
            long_memory: HashMap::new(),
            short_memory_policy,
            compaction_strategy: if pointer_gc_enabled {
                RuntimeCompactionStrategy::PointerGc
            } else {
                RuntimeCompactionStrategy::Disabled
            },
            async_file_backed_gc: false,
            background_file_backed_gc: HashMap::new(),
            ready_file_backed_archives: HashMap::new(),
            background_file_backed_gc_error: None,
            pointer_gc_checkpoint_batches: DEFAULT_POINTER_GC_CHECKPOINT_BATCHES,
            pointer_gc_effort: DEFAULT_POINTER_GC_EFFORT,
            pointer_gc_continuation_probability_bps: DEFAULT_POINTER_GC_CONTINUATION_BPS,
            pointer_gc_cached_input_cost_bps: DEFAULT_POINTER_GC_CACHED_INPUT_COST_BPS,
            pointer_gc_min_reuse_steps: DEFAULT_POINTER_GC_MIN_REUSE_STEPS,
            pointer_gc_admission_policy: PointerGcAdmissionPolicy::Profitability,
            pointer_gc_admission_observations: Vec::new(),
            auto_hydration_observations: Vec::new(),
            pointer_gc_observation_sink: None,
            max_model_steps_per_run: DEFAULT_MAX_MODEL_STEPS_PER_RUN,
            max_model_steps_without_progress: DEFAULT_MAX_MODEL_STEPS_WITHOUT_PROGRESS,
            terminal_controller_policy: TerminalControllerPolicy::AdvisoryV18,
            tools: default_tool_definitions(),
            context_policy: None,
            skills: Vec::new(),
            skill_source: None,
            context_identities: std::collections::BTreeMap::new(),
            archive_store,
            history_projection: HistoryProjection::default(),
            system_instructions: Vec::new(),
            blend_policy: None,
            model,
            runner,
        }
    }

    pub fn pointer_gc_enabled(&self) -> bool {
        self.compaction_strategy.enabled()
    }

    pub fn compaction_strategy(&self) -> RuntimeCompactionStrategy {
        self.compaction_strategy
    }

    pub fn set_compaction_strategy(&mut self, strategy: RuntimeCompactionStrategy) {
        self.compaction_strategy = strategy;
    }

    /// Prepare new file-backed archives on a worker while model calls proceed.
    /// A request may use an archive only after it has been fully persisted.
    /// Memory and SQLite stores keep their existing synchronous behavior.
    pub fn set_async_file_backed_gc(&mut self, enabled: bool) {
        self.async_file_backed_gc = enabled;
    }

    pub fn async_file_backed_gc_pending(&self) -> bool {
        self.background_file_backed_gc
            .values()
            .any(|task| !task.is_finished())
    }

    pub fn async_file_backed_gc_completed(&self) -> bool {
        self.background_file_backed_gc
            .values()
            .any(JoinHandle::is_finished)
    }

    pub fn async_file_backed_gc_error(&self) -> Option<&str> {
        self.background_file_backed_gc_error.as_deref()
    }

    fn async_file_backed_gc_active(&self) -> bool {
        self.async_file_backed_gc
            && self.compaction_strategy == RuntimeCompactionStrategy::FileBackedGc
            && matches!(self.archive_store, RuntimeArchiveStore::File { .. })
    }

    fn collect_completed_file_backed_gc(
        &mut self,
        current_workspace: &WorkspaceId,
        current_run_id: &RunId,
        economics: &mut PointerGcRunEconomics,
    ) {
        let mut finished = self
            .background_file_backed_gc
            .iter()
            .filter(|(_, task)| task.is_finished())
            .map(|(workspace, _)| workspace.clone())
            .collect::<Vec<_>>();
        finished.sort();
        for workspace in finished {
            let task = self
                .background_file_backed_gc
                .remove(&workspace)
                .expect("completed archive task exists");
            match task.join() {
                Ok(Ok(outcome)) => {
                    self.ready_file_backed_archives
                        .entry(workspace.clone())
                        .or_default()
                        .extend(outcome.committed_archive_ids);
                    if let Some(observation) = outcome.observation {
                        if observation.admitted
                            && workspace == *current_workspace
                            && observation.run_id == *current_run_id
                        {
                            economics.observe_admission(&observation);
                        }
                        if let Some(sink) = &mut self.pointer_gc_observation_sink {
                            sink.record(&observation);
                        }
                        self.pointer_gc_admission_observations.push(observation);
                    }
                    self.background_file_backed_gc_error = None;
                }
                Ok(Err(error)) => {
                    self.background_file_backed_gc_error = Some(error.to_string());
                }
                Err(_) => {
                    self.background_file_backed_gc_error =
                        Some("background archive worker panicked".to_owned());
                }
            }
        }
    }

    pub fn history_projection(&self) -> HistoryProjection {
        self.history_projection
    }

    /// Set how past runs are represented to the model. Does not itself
    /// validate against `compaction_strategy`; the combination is rejected
    /// when a run actually starts, in `handle_with_control`.
    pub fn set_history_projection(&mut self, projection: HistoryProjection) {
        self.history_projection = projection;
    }

    /// Persistent instructions appended once per turn, after the base system
    /// prompt, as their own system message: for example project or user
    /// configuration such as a discovered `AGENTS.md`. Distinct from the
    /// completion-control text `handle_with_control` places in
    /// `continuation`, which is turn-scoped Runtime control language, not
    /// standing configuration.
    pub fn set_system_instructions(&mut self, instructions: Vec<String>) {
        self.system_instructions = instructions;
    }

    pub fn system_instructions(&self) -> &[String] {
        &self.system_instructions
    }

    pub fn archive_store(&self) -> &RuntimeArchiveStore {
        &self.archive_store
    }

    pub fn set_pointer_gc_checkpoint_batches(&mut self, batches: usize) {
        self.pointer_gc_checkpoint_batches = batches.max(1);
    }

    pub fn pointer_gc_effort(&self) -> usize {
        self.pointer_gc_effort
    }

    pub fn set_pointer_gc_effort(&mut self, effort: usize) {
        self.pointer_gc_effort = effort.max(1);
    }

    pub fn pointer_gc_continuation_probability_bps(&self) -> u32 {
        self.pointer_gc_continuation_probability_bps
    }

    pub fn set_pointer_gc_continuation_probability_bps(&mut self, probability_bps: u32) {
        self.pointer_gc_continuation_probability_bps = probability_bps.min(PROBABILITY_SCALE_BPS);
    }

    pub fn pointer_gc_cached_input_cost_bps(&self) -> u32 {
        self.pointer_gc_cached_input_cost_bps
    }

    pub fn set_pointer_gc_cached_input_cost_bps(&mut self, cost_bps: u32) {
        self.pointer_gc_cached_input_cost_bps = cost_bps.min(PROBABILITY_SCALE_BPS);
    }

    pub fn pointer_gc_min_reuse_steps(&self) -> usize {
        self.pointer_gc_min_reuse_steps
    }

    pub fn set_pointer_gc_min_reuse_steps(&mut self, steps: usize) {
        self.pointer_gc_min_reuse_steps = steps.max(1);
    }

    pub fn pointer_gc_admission_policy(&self) -> PointerGcAdmissionPolicy {
        self.pointer_gc_admission_policy
    }

    pub fn set_pointer_gc_admission_policy(&mut self, policy: PointerGcAdmissionPolicy) {
        self.pointer_gc_admission_policy = policy;
    }

    pub fn pointer_gc_admission_observations(&self) -> &[PointerGcAdmissionObservation] {
        &self.pointer_gc_admission_observations
    }

    pub fn auto_hydration_observations(&self) -> &[AutoHydrationObservation] {
        &self.auto_hydration_observations
    }

    pub fn set_pointer_gc_observation_sink(
        &mut self,
        sink: impl PointerGcObservationSink + 'static,
    ) {
        self.pointer_gc_observation_sink = Some(Box::new(sink));
    }

    pub fn max_model_steps_per_run(&self) -> usize {
        self.max_model_steps_per_run
    }

    pub fn set_max_model_steps_per_run(&mut self, steps: usize) {
        self.max_model_steps_per_run = steps.max(1);
    }

    pub fn max_model_steps_without_progress(&self) -> usize {
        self.max_model_steps_without_progress
    }

    pub fn set_max_model_steps_without_progress(&mut self, steps: usize) {
        self.max_model_steps_without_progress = steps.max(1);
    }

    pub fn terminal_controller_policy(&self) -> TerminalControllerPolicy {
        self.terminal_controller_policy
    }

    pub fn set_terminal_controller_policy(&mut self, policy: TerminalControllerPolicy) {
        self.terminal_controller_policy = policy;
    }

    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }

    pub fn set_tools(&mut self, tools: Vec<ToolDefinition>) {
        self.tools = tools;
    }

    /// Set a policy for future runs; absence retains legacy availability.
    pub fn set_context_policy(
        &mut self,
        policy: Option<ContextPolicy>,
    ) -> Result<(), RuntimeError> {
        if let Some(policy) = &policy {
            policy.validate()?;
        }
        self.context_policy = policy;
        Ok(())
    }

    pub fn set_skill_source(&mut self, source: Box<dyn SkillSource>) {
        self.skill_source = Some(source);
    }

    pub fn set_skills(&mut self, skills: Vec<SkillDefinition>) {
        self.skills = skills;
    }

    /// Hosts supply stable identities before constructing a run snapshot.
    pub fn set_context_identities(
        &mut self,
        identities: std::collections::BTreeMap<String, arabica_protocol::ContextIdentity>,
    ) {
        self.context_identities = identities;
    }

    pub fn short_memory_policy(&self) -> &ShortMemoryPolicy {
        &self.short_memory_policy
    }

    pub fn set_short_memory_policy(&mut self, policy: ShortMemoryPolicy) {
        self.short_memory_policy = policy;
    }

    pub fn session(&self, session_id: &SessionId) -> Option<&RuntimeSession> {
        self.sessions.get(session_id)
    }

    pub fn long_memory(&self, workspace_id: &WorkspaceId) -> Option<&LongMemoryManager> {
        self.long_memory.get(workspace_id)
    }

    pub fn model(&self) -> &M {
        &self.model
    }

    pub fn model_mut(&mut self) -> &mut M {
        &mut self.model
    }

    pub fn runner(&self) -> &R {
        &self.runner
    }

    pub fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }

    pub fn is_session_open(&self, session_id: &SessionId) -> bool {
        self.sessions.contains_key(session_id)
    }

    fn session_mut(&mut self, session_id: &SessionId) -> Result<&mut RuntimeSession, RuntimeError> {
        self.sessions
            .get_mut(session_id)
            .ok_or_else(|| session_not_open(session_id))
    }

    fn session_ref(&self, session_id: &SessionId) -> Result<&RuntimeSession, RuntimeError> {
        self.sessions
            .get(session_id)
            .ok_or_else(|| session_not_open(session_id))
    }

    fn session_memory(
        &self,
        session_id: &SessionId,
    ) -> Result<(&LongMemoryManager, DisclosureLevel), RuntimeError> {
        let session = self.session_ref(session_id)?;
        let memory = self.long_memory.get(&session.workspace_id).ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorKind::SessionNotOpen,
                format!(
                    "workspace long memory {} is not open for session {session_id}",
                    session.workspace_id
                ),
            )
        })?;
        Ok((memory, session.disclosure))
    }

    fn session_memory_mut(
        &mut self,
        session_id: &SessionId,
    ) -> Result<&mut LongMemoryManager, RuntimeError> {
        let workspace_id = self.session_ref(session_id)?.workspace_id.clone();
        self.long_memory.get_mut(&workspace_id).ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorKind::SessionNotOpen,
                format!(
                    "workspace long memory {workspace_id} is not open for session {session_id}"
                ),
            )
        })
    }
}

/// Ask the host's approver about one call, failing closed.
///
/// A missing approver, a closed channel, or a dropped reply all deny the call
/// as `approver_unavailable`. If the run is cancelled while the decision is
/// pending, the decision is `cancelled` and the host's late answer is ignored.
async fn request_permission(
    approver: Option<&tokio::sync::mpsc::UnboundedSender<PermissionRequest>>,
    run_id: &RunId,
    call: &ToolCallItem,
    cancellation: Option<&RunCancellation>,
) -> PermissionDecision {
    let Some(approver) = approver else {
        return PermissionDecision::approver_unavailable();
    };
    let (reply, answer) = tokio::sync::oneshot::channel();
    let request = PermissionRequest {
        run_id: run_id.clone(),
        call: call.clone(),
        reply,
    };
    if approver.send(request).is_err() {
        return PermissionDecision::approver_unavailable();
    }
    let answer = match cancellation {
        None => answer.await,
        Some(cancellation) => tokio::select! {
            biased;
            () = cancellation.cancelled() => return PermissionDecision::cancelled(),
            answer = answer => answer,
        },
    };
    answer.unwrap_or_else(|_| PermissionDecision::approver_unavailable())
}

/// Whether an earlier Session-scoped allowance covers this tool.
///
/// "Allow for this Session" is derived from the canonical log rather than held
/// by the host, so it behaves the same under every host and survives a Session
/// restored from disk. Call ids can repeat across runs, so each decision is
/// matched to the most recent request with its id.
/// The Session-scoped decision already on record for `tool`, if a person
/// resolved one earlier in this run's history. `Allow` and `Deny` are each
/// checked by the caller as their own gate arm; a tool never carries both
/// within one Session, since once either is on record this function makes
/// the gate stop asking, so no later resolution can be recorded for it.
fn session_decision(history: &[EventEnvelope], tool: &str) -> Option<ToolPermissionOutcome> {
    let mut tool_by_call = HashMap::new();
    for envelope in history {
        match &envelope.event {
            Event::ToolCallRequested { call_id, name, .. } => {
                tool_by_call.insert(call_id.as_str(), name.as_str());
            }
            Event::ToolCallPermissionResolved {
                call_id,
                outcome: outcome @ (ToolPermissionOutcome::Allowed | ToolPermissionOutcome::Denied),
                scope: ToolPermissionScope::Session,
                ..
            } if tool_by_call.get(call_id.as_str()) == Some(&tool) => return Some(*outcome),
            _ => {}
        }
    }
    None
}

/// What the model reads when the gate refuses a call.
fn permission_denied_result(tool: &str, source: ToolPermissionSource) -> String {
    match source {
        ToolPermissionSource::Policy => {
            format!("permission denied: the host's policy does not allow {tool}")
        }
        ToolPermissionSource::ApproverUnavailable => {
            format!("permission denied: nobody was available to approve {tool}, so it did not run")
        }
        ToolPermissionSource::User | ToolPermissionSource::SessionRule => format!(
            "permission denied: the user declined to run {tool}; choose another approach or ask the user"
        ),
    }
}

impl<M: ModelProvider, R: RunnerEnvironment> CoreRuntime<M, R> {
    /// End a run the host cancelled while it executed.
    ///
    /// Provider and runner cleanup is best effort: dropping the in-flight
    /// future is what stops the work, and the outcome is recorded either way.
    /// No terminal-controller transition is emitted because the protocol has
    /// no cancellation reason for one.
    async fn finish_cancelled(
        &mut self,
        run_id: &RunId,
        event_log: &mut dyn RuntimeEventLog,
    ) -> Result<(), RuntimeError> {
        let _ = self.model.cancel(run_id).await;
        let _ = self.runner.cancel(run_id).await;
        event_log.append(Event::RunCancelled);
        Ok(())
    }
}

impl<M: ModelProvider, R: RunnerEnvironment> RuntimeEngine for CoreRuntime<M, R> {
    fn open_session(
        &mut self,
        session_id: &SessionId,
        workspace_id: &WorkspaceId,
    ) -> Result<(), RuntimeError> {
        if self.sessions.contains_key(session_id) {
            return Err(RuntimeError::new(
                RuntimeErrorKind::SessionAlreadyOpen,
                format!("runtime session {session_id} is already open"),
            ));
        }
        if !self.long_memory.contains_key(workspace_id) {
            let memory = self.archive_store.open_manager()?;
            self.long_memory.insert(workspace_id.clone(), memory);
        }
        self.sessions.insert(
            session_id.clone(),
            RuntimeSession {
                workspace_id: workspace_id.clone(),
                disclosure: DisclosureLevel::Overview,
            },
        );
        Ok(())
    }

    fn restore_session(
        &mut self,
        session_id: &SessionId,
        workspace_id: &WorkspaceId,
        history: &[EventEnvelope],
    ) -> Result<(), RuntimeError> {
        self.open_session(session_id, workspace_id)?;
        // `open_session` just inserted a manager for this workspace if none
        // existed; if one already did (another session in the same
        // workspace opened first), replaying into it here would double-apply
        // updates already live from that session's own commands. Long memory
        // is workspace-scoped, not session-scoped, so only the workspace's
        // first restore in this process should replay its own history.
        if self
            .sessions
            .values()
            .filter(|session| session.workspace_id == *workspace_id)
            .count()
            > 1
        {
            return Ok(());
        }
        let Some(memory) = self.long_memory.get_mut(workspace_id) else {
            return Ok(());
        };
        for envelope in history {
            match &envelope.event {
                Event::ContextUpdated { entry } => {
                    let _ = memory.update(entry.path.clone(), entry.content.clone());
                }
                Event::ContextDeleted { path } => {
                    let _ = memory.delete(path);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn fork_session(
        &mut self,
        source_session_id: &SessionId,
        target_session_id: &SessionId,
    ) -> Result<(), RuntimeError> {
        if self.sessions.contains_key(target_session_id) {
            return Err(RuntimeError::new(
                RuntimeErrorKind::TargetSessionAlreadyOpen,
                format!("runtime target session {target_session_id} is already open"),
            ));
        }
        let session = self
            .sessions
            .get(source_session_id)
            .cloned()
            .ok_or_else(|| session_not_open(source_session_id))?;
        self.sessions.insert(target_session_id.clone(), session);
        Ok(())
    }

    fn close_session(&mut self, session_id: &SessionId) -> Result<(), RuntimeError> {
        self.sessions
            .remove(session_id)
            .map(|_| ())
            .ok_or_else(|| session_not_open(session_id))
    }

    async fn handle(
        &mut self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        event_log: &mut dyn RuntimeEventLog,
        command: &Command,
    ) -> Result<(), RuntimeError> {
        self.handle_with_control(
            session_id,
            run_id,
            event_log,
            command,
            &RunControl::default(),
        )
        .await
    }

    async fn handle_with_control(
        &mut self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        event_log: &mut dyn RuntimeEventLog,
        command: &Command,
        control: &RunControl,
    ) -> Result<(), RuntimeError> {
        self.session_ref(session_id)?;
        match command {
            Command::MessageSend { content, images } => {
                let run_id = run_id.ok_or_else(|| {
                    RuntimeError::new(
                        RuntimeErrorKind::MissingRunId,
                        "message.send requires a scheduled run identifier",
                    )
                })?;
                let run =
                    self.start_run(session_id, run_id, control, content, images, event_log)?;
                self.execute_run(run, event_log).await
            }
            Command::RunCancel {
                run_id: command_run_id,
            } => {
                let envelope_run_id = run_id.ok_or_else(|| {
                    RuntimeError::new(
                        RuntimeErrorKind::MissingRunId,
                        "run.cancel requires an envelope run identifier",
                    )
                })?;
                if envelope_run_id != command_run_id {
                    return Err(RuntimeError::new(
                        RuntimeErrorKind::MismatchedRunId,
                        format!(
                            "run.cancel target {command_run_id} does not match envelope run {envelope_run_id}"
                        ),
                    ));
                }
                let model_cancelled = self.model.cancel(command_run_id).await.map_err(|error| {
                    RuntimeError::new(
                        RuntimeErrorKind::Cancellation,
                        format!("model cancellation failed: {error}"),
                    )
                })?;
                let runner_cancelled =
                    self.runner.cancel(command_run_id).await.map_err(|error| {
                        RuntimeError::new(
                            RuntimeErrorKind::Cancellation,
                            format!("runner cancellation failed: {error}"),
                        )
                    })?;
                if !model_cancelled && !runner_cancelled {
                    return Err(RuntimeError::new(
                        RuntimeErrorKind::RunNotActive,
                        format!("no model provider or runner has active run {command_run_id}"),
                    ));
                }
                event_log.append(Event::RunCancelled);
                Ok(())
            }
            Command::ContextRead { path } => {
                let (memory, disclosure) = self.session_memory(session_id)?;
                let entry = memory
                    .read(path, disclosure)
                    .map_err(long_memory_error)?
                    .ok_or_else(|| {
                        RuntimeError::new(
                            RuntimeErrorKind::LongMemoryNotFound,
                            format!("context path not found: {path}"),
                        )
                    })?;
                event_log.append(Event::ContextRead { entry });
                Ok(())
            }
            Command::ContextSearch { query } => {
                let (memory, disclosure) = self.session_memory(session_id)?;
                let entries = memory.search(query, disclosure);
                event_log.append(Event::ContextSearchResult { entries });
                Ok(())
            }
            Command::ContextUpdate { path, content } => {
                let entry: ContextEntry = self
                    .session_memory_mut(session_id)?
                    .update(path.clone(), content.clone())
                    .map_err(long_memory_error)?;
                event_log.append(Event::ContextUpdated { entry });
                Ok(())
            }
            Command::ContextDelete { path } => {
                let deleted_path = self
                    .session_memory_mut(session_id)?
                    .delete(path)
                    .map_err(long_memory_error)?
                    .ok_or_else(|| {
                        RuntimeError::new(
                            RuntimeErrorKind::LongMemoryNotFound,
                            format!("context path not found: {path}"),
                        )
                    })?;
                event_log.append(Event::ContextDeleted { path: deleted_path });
                Ok(())
            }
            Command::ContextSetDisclosure { level } => {
                self.session_mut(session_id)?.disclosure = *level;
                event_log.append(Event::ContextDisclosureSet { level: *level });
                Ok(())
            }
            Command::SessionCreate { .. }
            | Command::SessionFork { .. }
            | Command::SessionResume
            | Command::SessionSuspend
            | Command::SessionClose => Err(RuntimeError::new(
                RuntimeErrorKind::UnsupportedCommand,
                "session lifecycle commands must be handled by session management",
            )),
        }
    }
}

fn completion_advisory_message(
    consecutive_no_progress_steps: usize,
    window_steps: usize,
    window_tool_errors: usize,
) -> String {
    if window_tool_errors > 0 {
        return format!(
            "runtime_progress_advisory: no successful state-changing tool completed in {consecutive_no_progress_steps} consecutive model steps, and the latest {window_steps}-step window contained {window_tool_errors} tool errors. The task is not yet validated: stop varying optional checks, address one concrete failure with a corrective mutation, dependency, or build action, then rerun the required validation. Do not call runtime_complete while required validation is failing. Take active corrective steps to fix the errors."
        );
    }
    format!(
        "runtime_progress_advisory: no successful state-changing tool completed in {consecutive_no_progress_steps} consecutive model steps and no tool errors occurred in the latest {window_steps}-step window. If all task requirements and validation are already satisfied, call runtime_complete now. Otherwise choose one action that changes task state; do not continue optional investigation."
    )
}

fn invalid_terminal_response(
    finish_reason: Option<&FinishReason>,
    tool_call_count: usize,
    final_output: Option<&str>,
) -> Option<ModelResponseRejectionReason> {
    match finish_reason {
        Some(FinishReason::Length) => Some(ModelResponseRejectionReason::OutputLength),
        Some(FinishReason::ContentFilter) => Some(ModelResponseRejectionReason::ContentFilter),
        Some(FinishReason::ToolCalls) if tool_call_count == 0 => {
            Some(ModelResponseRejectionReason::ToolCallsWithoutItem)
        }
        Some(FinishReason::Stop) if tool_call_count > 0 => {
            Some(ModelResponseRejectionReason::StopWithToolCall)
        }
        _ if tool_call_count == 0 && final_output.is_none_or(|output| output.trim().is_empty()) => {
            Some(ModelResponseRejectionReason::EmptyOutput)
        }
        _ => None,
    }
}

const fn model_response_rejection_message(reason: ModelResponseRejectionReason) -> &'static str {
    match reason {
        ModelResponseRejectionReason::OutputLength => {
            "model_output_truncated: provider reached the output token limit before producing a complete response"
        }
        ModelResponseRejectionReason::ContentFilter => {
            "model_output_filtered: provider blocked the response before task completion"
        }
        ModelResponseRejectionReason::ToolCallsWithoutItem => {
            "model_protocol_error: provider reported tool_calls without a tool call item"
        }
        ModelResponseRejectionReason::StopWithToolCall => {
            "model_protocol_error: provider reported stop while returning tool call items"
        }
        ModelResponseRejectionReason::EmptyOutput => {
            "model_output_empty: provider ended without a usable final output"
        }
        ModelResponseRejectionReason::TerminalControllerViolation => {
            "model_protocol_error: typed terminal controller required a sole runtime_complete call"
        }
    }
}

#[derive(Clone, Debug)]
struct SuccessfulToolOutcome {
    source_call_id: String,
    result: ToolResultItem,
    repeat_count: usize,
}

#[derive(Debug, Default)]
struct ToolLoopGuard {
    workspace_epoch: u64,
    successful_outcomes: HashMap<(u64, String), SuccessfulToolOutcome>,
}

#[derive(Clone, Debug)]
enum ToolLoopDecision {
    Execute,
    Reuse {
        fingerprint: String,
        source_call_id: String,
        source_result: ToolResultItem,
        repeat_count: usize,
    },
    Block {
        fingerprint: String,
        repeat_count: usize,
        terminal: bool,
    },
}

impl ToolLoopGuard {
    fn evaluate(
        &mut self,
        call: &ToolCallItem,
        interaction_kind: ToolInteractionKind,
    ) -> ToolLoopDecision {
        if !tool_result_is_reusable(interaction_kind) {
            return ToolLoopDecision::Execute;
        }
        let fingerprint = semantic_tool_fingerprint(&call.name, &call.arguments);
        let key = (self.workspace_epoch, fingerprint.clone());
        let Some(outcome) = self.successful_outcomes.get_mut(&key) else {
            return ToolLoopDecision::Execute;
        };
        outcome.repeat_count = outcome.repeat_count.saturating_add(1);
        if outcome.repeat_count <= MAX_AUTOMATIC_TOOL_RESULT_REUSES {
            return ToolLoopDecision::Reuse {
                fingerprint,
                source_call_id: outcome.source_call_id.clone(),
                source_result: outcome.result.clone(),
                repeat_count: outcome.repeat_count,
            };
        }
        let blocked_attempts = outcome
            .repeat_count
            .saturating_sub(MAX_AUTOMATIC_TOOL_RESULT_REUSES);
        ToolLoopDecision::Block {
            fingerprint,
            repeat_count: outcome.repeat_count,
            terminal: blocked_attempts > MAX_BLOCKED_TOOL_LOOP_ATTEMPTS,
        }
    }

    fn observe_execution(
        &mut self,
        call: &ToolCallItem,
        interaction_kind: ToolInteractionKind,
        result: &ToolResultItem,
    ) {
        if tool_interaction_may_change_state(interaction_kind) {
            self.workspace_epoch = self.workspace_epoch.saturating_add(1);
            self.successful_outcomes.clear();
            return;
        }
        if result.is_error || !tool_result_is_reusable(interaction_kind) {
            return;
        }
        let fingerprint = semantic_tool_fingerprint(&call.name, &call.arguments);
        self.successful_outcomes
            .entry((self.workspace_epoch, fingerprint))
            .or_insert_with(|| SuccessfulToolOutcome {
                source_call_id: call.call_id.clone(),
                result: result.clone(),
                repeat_count: 0,
            });
    }
}

fn tool_result_is_reusable(kind: ToolInteractionKind) -> bool {
    matches!(
        kind,
        ToolInteractionKind::Inspection | ToolInteractionKind::Validation
    )
}

#[derive(Deserialize)]
struct PlanToolOutput {
    entries: Vec<arabica_protocol::PlanEntry>,
}

fn validate_plan_entries(
    output: PlanToolOutput,
) -> Result<Vec<arabica_protocol::PlanEntry>, String> {
    let mut ids = HashSet::new();
    if output.entries.is_empty() {
        return Err("planning model returned an empty plan".to_owned());
    }
    for entry in &output.entries {
        if entry.id.trim().is_empty()
            || entry.content.trim().is_empty()
            || !ids.insert(entry.id.as_str())
        {
            return Err("planning model returned an empty or duplicate plan entry".to_owned());
        }
    }
    Ok(output.entries)
}

fn tool_interaction_validates_state(kind: ToolInteractionKind) -> bool {
    matches!(
        kind,
        ToolInteractionKind::Validation | ToolInteractionKind::MutationWithValidation
    )
}

fn tool_interaction_may_change_state(kind: ToolInteractionKind) -> bool {
    matches!(
        kind,
        ToolInteractionKind::Plan
            | ToolInteractionKind::Mutation
            | ToolInteractionKind::MutationWithValidation
            | ToolInteractionKind::Build
            | ToolInteractionKind::Dependency
            | ToolInteractionKind::Generic
    )
}

fn tool_execution_made_state_progress(kind: ToolInteractionKind, is_error: bool) -> bool {
    tool_interaction_may_change_state(kind)
        && (!is_error
            || matches!(
                kind,
                ToolInteractionKind::Mutation | ToolInteractionKind::MutationWithValidation
            ))
}

fn semantic_tool_fingerprint(name: &str, arguments: &serde_json::Value) -> String {
    let mut canonical_arguments = String::new();
    write_canonical_json(arguments, &mut canonical_arguments);
    let mut hash = Sha256::new();
    hash.update(name.as_bytes());
    hash.update([0]);
    hash.update(canonical_arguments.as_bytes());
    format!("sha256:{}", hex::encode(hash.finalize()))
}

fn write_canonical_json(value: &serde_json::Value, output: &mut String) {
    match value {
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {
            output.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned()));
        }
        serde_json::Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical_json(value, output);
            }
            output.push(']');
        }
        serde_json::Value::Object(values) => {
            output.push('{');
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "null".to_owned()));
                output.push(':');
                write_canonical_json(&values[key], output);
            }
            output.push('}');
        }
    }
}

fn reused_tool_result(
    call: &ToolCallItem,
    source_call_id: &str,
    repeat_count: usize,
    source_result: &ToolResultItem,
) -> ToolResultItem {
    let mut content = vec![ContentBlock::text(format!(
        "reused_successful_tool_result: source_call_id={source_call_id} repeat_count={repeat_count}; no state-changing tool has run since that result. Do not repeat this call again unless task state changes.\n"
    ))];
    content.extend(source_result.content.clone());
    ToolResultItem {
        id: None,
        call_id: call.call_id.clone(),
        name: Some(call.name.clone()),
        content,
        is_error: false,
    }
}

fn blocked_tool_result(call: &ToolCallItem, repeat_count: usize) -> ToolResultItem {
    ToolResultItem {
        id: None,
        call_id: call.call_id.clone(),
        name: Some(call.name.clone()),
        content: vec![ContentBlock::text(format!(
            "duplicate_tool_call_blocked: this successful inspection or validation has already been reused and was requested {repeat_count} more times without a state-changing tool. You are in a read-only loop. To proceed: (1) if code changes are needed, apply them now using mutation tools (such as edit_files or write_file); (2) if previous work is done and verified, submit completion or report your final answer; (3) do not repeat read-only inspections without intervening mutations."
        ))],
        is_error: true,
    }
}

fn session_not_open(session_id: &SessionId) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorKind::SessionNotOpen,
        format!("runtime session {session_id} is not open"),
    )
}

fn long_memory_error(error: LongMemoryError) -> RuntimeError {
    RuntimeError::new(RuntimeErrorKind::InvalidLongMemory, error.to_string())
}

fn default_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        read_file_definition(),
        write_file_definition(),
        memory_search_definition(),
        memory_read_definition(),
        runtime_complete_tool_definition(),
    ]
}

pub fn runtime_complete_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: RUNTIME_COMPLETE_TOOL_NAME.to_owned(),
        description: "End the active run successfully after all task requirements and validation are complete. Call this alone, with no other tool calls in the same response.".to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Concise final status describing the completed work and validation"
                }
            },
            "required": ["summary"],
            "additionalProperties": false
        }),
        strict: Some(true),
    }
}

fn runtime_completion_output(call: &ToolCallItem) -> Result<String, String> {
    let summary = call
        .arguments
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
        .ok_or_else(|| "runtime_complete requires a non-empty string summary".to_owned())?;
    let normalized = summary.to_ascii_lowercase();
    if matches!(normalized.as_str(), "placeholder" | "incomplete" | "todo")
        || normalized.contains("not complete")
        || normalized.contains("not completed")
    {
        return Err("runtime_complete summary must affirm completed work".to_owned());
    }
    Ok(summary.to_owned())
}

fn response_has_nonempty_assistant_text(items: &[RuntimeItem]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            RuntimeItem::Message(message)
                if message.role == RuntimeRole::Assistant
                    && message.content.iter().any(|block| matches!(
                        block,
                        ContentBlock::Text { text } if !text.trim().is_empty()
                    ))
        )
    })
}

pub fn memory_read_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_READ_TOOL_NAME.to_owned(),
        description: "Recover the exact archived runtime events referenced by a short-memory pointer. Use only when the pointer's compact metadata is insufficient for the current task.".to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Exact relative path copied from a recoverable short-memory pointer"
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        strict: Some(true),
    }
}

pub fn memory_search_definition() -> ToolDefinition {
    ToolDefinition {
        name: MEMORY_SEARCH_TOOL_NAME.to_owned(),
        description: "Search archived runtime evidence when exact older tool results, arguments, failures, or decisions may be relevant. Returns relative paths for memory_read without injecting the archive into the prompt.".to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Tool name, path, error fragment, identifier, or other evidence text"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 10
                }
            },
            "required": ["query", "limit"],
            "additionalProperties": false
        }),
        strict: Some(true),
    }
}

fn memory_search_result(memory: &impl LongMemoryStore, call: &ToolCallItem) -> ToolResultItem {
    let result = call
        .arguments
        .get("query")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "memory_search requires a string query".to_owned())
        .and_then(|query| {
            let limit = call
                .arguments
                .get("limit")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(5)
                .clamp(1, 10) as usize;
            memory
                .search_archives(query, limit)
                .map_err(|error| error.to_string())
        })
        .and_then(|matches| {
            serde_json::to_string(&serde_json::json!({
                "matches": matches
                    .into_iter()
                    .map(|archive| serde_json::json!({"path": archive.memory_id}))
                    .collect::<Vec<_>>()
            }))
            .map_err(|error| format!("failed to encode memory search result: {error}"))
        });
    let (content, is_error) = match result {
        Ok(content) => (content, false),
        Err(message) => (message, true),
    };
    ToolResultItem {
        id: None,
        call_id: call.call_id.clone(),
        name: Some(MEMORY_SEARCH_TOOL_NAME.to_owned()),
        content: vec![ContentBlock::text(content)],
        is_error,
    }
}

fn memory_read_result(memory: &impl LongMemoryStore, call: &ToolCallItem) -> ToolResultItem {
    let result = call
        .arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "memory_read requires a string path".to_owned())
        .and_then(|memory_id| {
            memory
                .get_archive(memory_id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("archived runtime memory not found: {memory_id}"))
        })
        .and_then(|archive| {
            let actual_hash = stable_content_hash(&archive.content);
            if actual_hash != archive.content_hash {
                return Err(format!(
                    "archived runtime memory failed integrity verification: {}",
                    archive.memory_id
                ));
            }
            Ok(archive.content)
        });
    let (content, is_error) = match result {
        Ok(content) => (content, false),
        Err(message) => (message, true),
    };
    ToolResultItem {
        id: None,
        call_id: call.call_id.clone(),
        name: Some(MEMORY_READ_TOOL_NAME.to_owned()),
        content: vec![ContentBlock::text(content)],
        is_error,
    }
}

fn tool_result_text(result: &ToolResultItem) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod default_tool_golden {
    /// The benchmark campaigns advertise these exact definitions to the model,
    /// and their bytes are part of every frozen campaign's provider request.
    /// Changing them changes recorded wire bytes, so the drift must be
    /// deliberate: update the golden file in the same commit and say why.
    #[test]
    fn default_tool_definitions_match_the_golden_file() {
        let actual = serde_json::to_string_pretty(&super::default_tool_definitions())
            .expect("definitions serialize");
        let expected = include_str!("default_tools.golden.json");
        assert_eq!(format!("{actual}\n"), expected);
    }
}
