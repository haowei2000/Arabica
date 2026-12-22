//! `arabica acp`: Agent Client Protocol v1 over stdio.
//!
//! See `docs/runtime_core_architecture.md` Appendix B for the decision
//! record and `crates/arabica-cli/src/host.rs` for the composition this
//! builds on. Every `session/new` gets its own `SessionManager` (plan
//! decision #8: one lock per session, not a single lock serializing every
//! Zed window), and every `session/prompt` runs the turn on a spawned task
//! (`docs/runtime_core_architecture.md` §9) so the JSON-RPC dispatch loop
//! stays free to deliver `session/cancel` and permission responses while a
//! turn is in flight -- see `concepts::ordering` in the `agent-client-protocol`
//! crate for why a handler must never `.await` its own run to completion.

use crate::mcp::auth::CredentialBroker;

#[cfg(test)]
mod configuration_tests;
mod content;
mod evaluation;
mod mapping;
mod mcp_credentials;
mod permission;
mod session_metadata;
mod stdio;
mod stop_reason;
mod time;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    AgentCapabilities, CancelNotification, CloseSessionRequest, CloseSessionResponse,
    Implementation, InitializeRequest, InitializeResponse, ListSessionsRequest,
    ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, McpCapabilities, McpServer,
    NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse,
    ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities, SessionCloseCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionId as AcpSessionId, SessionInfo, SessionListCapabilities, SessionNotification,
    SessionResumeCapabilities, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
};
use agent_client_protocol::{
    Agent, Client, ConnectionTo, Error as AcpError, Responder, Result as AcpResult,
};
#[cfg(test)]
use arabica_adapters::SqliteSessionStore;
use arabica_protocol::{
    Command, CommandEnvelope, CommandId, RunId as StructureRunId, SessionId as StructureSessionId,
    SessionStatus,
};
use arabica_runtime::{BlendRoutingPolicy, RunCancellation, RunControl, ToolPermissionGate};
use arabica_session::{
    DispatchControl, EventVisibility, FanOutObserver, IdAllocator, SessionError,
    SessionEventObserver, SessionManager,
};
use arabica_session::{NewSession, SessionStore, SessionWriter};

use crate::config::{ResolvedCliConfig, SOE_POLICY_ID};
use crate::host::{HostModel, HostRuntime, LocalRunnerPolicy, build_host_runtime_with_blend};
#[cfg(test)]
use arabica_provider::{ApiModelProvider, BlendProvider};
use arabica_provider::{ApiProviderConfig, ApiType};

#[derive(Clone)]
struct AcpProviderSettings {
    overrides: crate::host::HostConfigArgs,
    initial: ApiProviderConfig,
    models: Vec<String>,
    aliases: BTreeMap<String, String>,
    model_configs: BTreeMap<String, ApiProviderConfig>,
    blend_policy: Option<BlendRoutingPolicy>,
    blend_policies: BTreeMap<String, BlendRoutingPolicy>,
}

impl AcpProviderSettings {
    fn from_resolved(
        overrides: crate::host::HostConfigArgs,
        resolved: &ResolvedCliConfig,
    ) -> Result<Self, AcpError> {
        let catalog = resolved.model_catalog();
        let blend_policies = resolved.blend_policies.clone();
        if blend_policies.contains_key(SOE_POLICY_ID) {
            return Err(AcpError::invalid_params().data(
                "soe is reserved for the single-model policy in ACP; rename the configured policy",
            ));
        }
        let provider_config = catalog.provider.clone();
        let aliases = catalog.models.clone();
        let model_configs = catalog.model_configs.clone();
        let blend_policy = catalog.blend_policy.clone();
        let mut models = aliases.keys().cloned().collect::<Vec<_>>();
        let initial_selection = blend_policy
            .as_ref()
            .map(|policy| policy.default_model.clone());
        if !aliases.is_empty() {
            if initial_selection
                .as_ref()
                .is_none_or(|selected| !aliases.contains_key(selected))
            {
                return Err(AcpError::invalid_params()
                    .data("Blend default_model must name a configured model alias"));
            }
        } else if !models.contains(&provider_config.model) {
            models.insert(0, provider_config.model.clone());
        }
        Ok(Self {
            overrides,
            initial: provider_config,
            models,
            aliases,
            model_configs,
            blend_policy,
            blend_policies,
        })
    }

    fn configured_for_workspace(&self, home: &Path, cwd: &Path) -> AcpResult<Self> {
        // Named policies use the file's per-model thinking. Invocation and
        // workspace thinking overrides belong only to ACP's SOE policy.
        let mut overrides = self.overrides.clone();
        overrides.thinking = None;
        overrides.model_alias = None;
        if overrides.policy.as_deref() == Some(SOE_POLICY_ID) {
            overrides.policy = None;
        }
        match crate::config::resolve_cli_acp_config(&overrides, home, cwd, |key| {
            std::env::var(key).ok()
        }) {
            Ok(resolved) => Self::from_resolved(self.overrides.clone(), &resolved),
            Err(error) if home.join("config.toml").exists() => {
                Err(AcpError::invalid_params().data(error.to_string()))
            }
            // Tests can supply an in-memory provider catalog without a user file.
            Err(_) => Ok(self.clone()),
        }
    }

    fn for_workspace(&self, home: &Path, cwd: &Path) -> AcpResult<Self> {
        let mut next = self.configured_for_workspace(home, cwd)?;
        let preferences = crate::config::read_workspace_settings(home, cwd)
            .map_err(|error| AcpError::invalid_params().data(error.to_string()))?;
        let policy_id = self
            .overrides
            .policy
            .as_ref()
            .or(preferences.blend_policy.as_ref());
        if next.aliases.is_empty() || policy_id.is_some_and(|id| id == SOE_POLICY_ID) {
            return next.with_soe_preferences(&preferences);
        }
        if let Some(id) = policy_id {
            next.blend_policy = Some(next.blend_policies.get(id).cloned().ok_or_else(|| {
                AcpError::invalid_params().data(format!("unknown Blend policy {id:?}"))
            })?);
        }
        if let Some(policy) = &next.blend_policy {
            next.initial = next
                .model_configs
                .get(&policy.default_model)
                .cloned()
                .ok_or_else(|| {
                    AcpError::invalid_params().data("policy default model is unavailable")
                })?;
        }
        Ok(next)
    }

    fn with_soe_preferences(
        mut self,
        preferences: &crate::config::WorkspaceSettings,
    ) -> AcpResult<Self> {
        if !self.aliases.is_empty() {
            let alias = self
                .overrides
                .model_alias
                .clone()
                .or_else(|| preferences.model_alias.clone())
                .or_else(|| {
                    self.blend_policy
                        .as_ref()
                        .map(|policy| policy.default_model.clone())
                })
                .ok_or_else(|| AcpError::invalid_params().data("SOE model is unavailable"))?;
            if !self.aliases.contains_key(&alias) {
                return Err(
                    AcpError::invalid_params().data(format!("unknown model alias {alias:?}"))
                );
            }
            for (alias, thinking) in &preferences.model_thinking {
                if let Some(config) = self.model_configs.get_mut(alias) {
                    crate::config::set_thinking(config, thinking)
                        .map_err(|error| AcpError::invalid_params().data(error))?;
                }
            }
            let selected = self
                .model_configs
                .get_mut(&alias)
                .ok_or_else(|| AcpError::invalid_params().data("SOE model is unavailable"))?;
            if let Some(model) = self
                .overrides
                .model
                .clone()
                .or_else(|| preferences.model.clone())
            {
                selected.model = model;
            }
            if let Some(thinking) = self.overrides.thinking.as_ref().or_else(|| {
                (!preferences.model_thinking.contains_key(&alias))
                    .then_some(preferences.thinking.as_ref())
                    .flatten()
            }) {
                crate::config::set_thinking(selected, thinking)
                    .map_err(|error| AcpError::invalid_params().data(error))?;
            }
            self.initial = selected.clone();
            self.blend_policy = Some(crate::config::soe_policy(alias));
        } else {
            if let Some(model) = self
                .overrides
                .model
                .clone()
                .or_else(|| preferences.model.clone())
            {
                self.initial.model = model;
            }
            if let Some(thinking) = self
                .overrides
                .thinking
                .as_ref()
                .or(preferences.thinking.as_ref())
            {
                crate::config::set_thinking(&mut self.initial, thinking)
                    .map_err(|error| AcpError::invalid_params().data(error))?;
            }
            self.blend_policy = None;
        }
        Ok(self)
    }

    fn is_soe(&self, policy: Option<&BlendRoutingPolicy>) -> bool {
        self.aliases.is_empty() || policy.is_some_and(|policy| policy.policy_id == SOE_POLICY_ID)
    }

    fn build_model(&self) -> AcpResult<HostModel> {
        crate::host::HostModelCatalog {
            provider: self.initial.clone(),
            models: self.aliases.clone(),
            blend_policy: self.blend_policy.clone(),
            model_configs: self.model_configs.clone(),
        }
        .build_model()
        .map_err(provider_error)
    }

    fn options(
        &self,
        config: &ApiProviderConfig,
        policy: Option<&BlendRoutingPolicy>,
    ) -> Vec<SessionConfigOption> {
        let mut policies = vec![SessionConfigSelectOption::new(SOE_POLICY_ID, "SOE")];
        policies.extend(
            self.blend_policies
                .keys()
                .map(|id| SessionConfigSelectOption::new(id.clone(), id.clone())),
        );
        let selected_policy = match policy {
            Some(policy) if !self.is_soe(Some(policy)) => {
                crate::config::policy_selection_key(&self.blend_policies, policy).to_owned()
            }
            _ => SOE_POLICY_ID.to_owned(),
        };
        let mut options = vec![
            SessionConfigOption::select("blend.policy", "Policy", selected_policy, policies)
                .category(SessionConfigOptionCategory::ModelConfig),
        ];
        if !self.is_soe(policy) {
            return options;
        }
        let selected_model = policy
            .map(|policy| policy.default_model.as_str())
            .unwrap_or(&config.model);
        let models = self
            .models
            .iter()
            .map(|model| {
                SessionConfigSelectOption::new(
                    model.clone(),
                    if model == selected_model && self.aliases.contains_key(model) {
                        format!("{model} · {}", config.model)
                    } else {
                        self.model_configs.get(model).map_or_else(
                            || model.clone(),
                            |config| format!("{model} · {}", config.model),
                        )
                    },
                )
            })
            .collect::<Vec<_>>();
        options.push(
            SessionConfigOption::select("model", "Model", selected_model.to_owned(), models)
                .category(SessionConfigOptionCategory::Model),
        );
        if !matches!(
            config.api_type,
            ApiType::OpenAiChatCompletions | ApiType::OpenAiResponses
        ) {
            return options;
        }
        let levels = crate::config::thinking_levels(config.api_type);
        let current = crate::config::thinking_level(config);
        options.push(
            SessionConfigOption::select(
                "thinking",
                "Thinking",
                current.to_owned(),
                levels
                    .iter()
                    .copied()
                    .map(|level| SessionConfigSelectOption::new(level, level))
                    .collect::<Vec<_>>(),
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        );
        options
    }
}

/// Structure's own session/run ids only need to be unique within one
/// `SessionManager`, but this host runs one `SessionManager` per ACP
/// session, and every session's ids end up in the same log stream (stderr,
/// and eventually a shared session store per Phase 2). Sequential ids would
/// make every session's first run "run-1"; UUIDv7 keeps them distinguishable
/// and, being time-ordered, still sort the way a human skimming a log
/// expects.
#[derive(Debug, Default)]
struct UuidIds;

impl IdAllocator for UuidIds {
    fn session_id(&mut self) -> StructureSessionId {
        StructureSessionId::new(uuid::Uuid::now_v7().to_string())
    }

    fn run_id(&mut self) -> StructureRunId {
        StructureRunId::new(uuid::Uuid::now_v7().to_string())
    }
}

struct SessionEntry {
    manager: Arc<tokio::sync::Mutex<SessionManager<HostRuntime>>>,
    arabica_session_id: StructureSessionId,
    cwd: PathBuf,
    /// The in-flight run's cancellation handle, if any. `session/cancel`
    /// reads this; `session/prompt` sets it for the run it starts and
    /// clears it when that run ends.
    current_run: Mutex<Option<RunCancellation>>,
    /// Persists every Event for this session across its whole ACP
    /// connection lifetime (every `session/prompt`, not just one), unlike
    /// `print.rs`'s `run_task`, which builds a fresh store for one run and
    /// drops it. `Arc` because `handle_prompt` shares it into a
    /// per-call `FanOutObserver` alongside the live `AcpObserver`.
    store: Arc<dyn SessionWriter>,
    provider_config: Option<Mutex<ApiProviderConfig>>,
    model_configs: Option<Mutex<BTreeMap<String, ApiProviderConfig>>>,
    blend_policy: Option<Mutex<BlendRoutingPolicy>>,
}

/// Builds one fresh [`HostModel`] per `session/new`: every ACP session gets
/// its own model instance (`HostModel` holds per-connection state and is not
/// `Clone`), all built from the same resolved configuration. Boxed so tests
/// can substitute a `Scripted` model without touching a real provider.
type ModelFactory = dyn Fn() -> Result<HostModel, AcpError> + Send + Sync;

#[derive(Clone)]
struct AcpState {
    model_factory: Arc<ModelFactory>,
    tool_policy: LocalRunnerPolicy,
    permission_policy: arabica_runtime::ToolPermissionPolicy,
    arabica_home: PathBuf,
    session_store: Arc<dyn SessionStore>,
    sessions: Arc<Mutex<HashMap<AcpSessionId, Arc<SessionEntry>>>>,
    provider_settings: Option<Arc<AcpProviderSettings>>,
}

impl AcpState {
    fn new(
        model_factory: Arc<ModelFactory>,
        tool_policy: LocalRunnerPolicy,
        arabica_home: PathBuf,
    ) -> Self {
        Self {
            model_factory,
            tool_policy,
            permission_policy: permission::default_policy(),
            session_store: crate::host::session_store(&arabica_home),
            arabica_home,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            provider_settings: None,
        }
    }

    fn with_provider_settings(mut self, settings: AcpProviderSettings) -> Self {
        self.provider_settings = Some(Arc::new(settings));
        self
    }

    fn with_permission_policy(mut self, policy: arabica_runtime::ToolPermissionPolicy) -> Self {
        self.permission_policy = policy;
        self
    }

    fn config_options(settings: Option<&AcpProviderSettings>) -> Option<Vec<SessionConfigOption>> {
        settings.map(|settings| settings.options(&settings.initial, settings.blend_policy.as_ref()))
    }

    fn build_runtime(
        &self,
        model: HostModel,
        cwd: &Path,
        mcp: crate::mcp::McpTools,
        settings: Option<&AcpProviderSettings>,
    ) -> Result<HostRuntime, AcpError> {
        build_host_runtime_with_blend(
            model,
            cwd,
            self.tool_policy.clone(),
            &self.arabica_home,
            mcp,
            settings.and_then(|settings| settings.blend_policy.clone()),
        )
        .map_err(runtime_error)
    }

    fn entry(&self, session_id: &AcpSessionId) -> Option<Arc<SessionEntry>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(session_id)
            .cloned()
    }

    async fn activate_restored_session(
        manager: &mut SessionManager<HostRuntime>,
        session_id: &StructureSessionId,
        store: &Arc<dyn SessionWriter>,
    ) -> AcpResult<()> {
        let status = manager
            .session(session_id)
            .ok_or_else(|| AcpError::internal_error().data("restored session is missing"))?
            .status;
        match status {
            SessionStatus::Active => Ok(()),
            SessionStatus::Suspended => {
                manager
                    .dispatch(
                        CommandEnvelope::new(
                            CommandId::new(uuid::Uuid::now_v7().to_string()),
                            Some(session_id.clone()),
                            Command::SessionResume,
                        ),
                        DispatchControl {
                            run: RunControl::default(),
                            observer: Some(Arc::clone(store) as Arc<dyn SessionEventObserver>),
                        },
                    )
                    .await
                    .map_err(session_error)?;
                Ok(())
            }
            SessionStatus::Closed => Err(AcpError::invalid_params()
                .data(format!("session {session_id} is permanently closed"))),
        }
    }

    async fn new_session(
        &self,
        request: NewSessionRequest,
        broker: Option<Arc<dyn CredentialBroker>>,
    ) -> AcpResult<NewSessionResponse> {
        if !request.cwd.is_absolute() {
            return Err(AcpError::invalid_params()
                .data(format!("cwd must be absolute: {}", request.cwd.display())));
        }
        let workspace_id = crate::host::workspace_id_for(&request.cwd);
        let session_settings = self
            .provider_settings
            .as_ref()
            .map(|settings| settings.for_workspace(&self.arabica_home, &request.cwd))
            .transpose()?;
        let model = match &session_settings {
            Some(settings) => settings.build_model()?,
            None => (self.model_factory)()?,
        };
        let mcp = connect_session_mcp(
            request.mcp_servers,
            &request.cwd,
            &self.arabica_home,
            broker,
        )
        .await?;
        let runtime = self.build_runtime(model, &request.cwd, mcp, session_settings.as_ref())?;
        let mut manager = SessionManager::with_ids(runtime, Box::new(UuidIds));
        let instructions_sha256 =
            crate::instructions::sha256(manager.runtime().system_instructions());
        let envelope = CommandEnvelope::new(
            CommandId::new(uuid::Uuid::now_v7().to_string()),
            None,
            Command::SessionCreate {
                workspace_id: workspace_id.clone(),
            },
        );
        let events = manager
            .dispatch(envelope, DispatchControl::default())
            .await
            .map_err(session_error)?;
        // dispatch's own return value always carries the produced Events
        // regardless of whether an observer was attached, which is the only
        // way to get at session.created here at all: the store below needs
        // this session's id to name its file, but that id is allocated
        // *inside* this very dispatch call, so the store cannot exist yet to
        // observe it live. `store.observe` a few lines down closes that gap
        // by hand (the same pattern `print.rs`'s `run_task` uses).
        let session_created = events
            .first()
            .ok_or_else(|| AcpError::internal_error().data("session.create produced no Events"))?;
        let arabica_session_id = session_created.session_id.clone();
        let acp_session_id = AcpSessionId::new(arabica_session_id.to_string());

        let store = self
            .session_store
            .create(NewSession {
                session_id: &arabica_session_id,
                workspace_id: &workspace_id,
                cwd: &request.cwd,
                profile: None,
                instructions_sha256: Some(&instructions_sha256),
            })
            .map_err(|error| AcpError::internal_error().data(error.to_string()))?;
        store.observe(session_created, EventVisibility::Client);

        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .insert(
                acp_session_id.clone(),
                Arc::new(SessionEntry {
                    manager: Arc::new(tokio::sync::Mutex::new(manager)),
                    arabica_session_id,
                    cwd: request.cwd,
                    current_run: Mutex::new(None),
                    store,
                    provider_config: session_settings
                        .as_ref()
                        .map(|settings| Mutex::new(settings.initial.clone())),
                    model_configs: session_settings
                        .as_ref()
                        .map(|settings| Mutex::new(settings.model_configs.clone())),
                    blend_policy: session_settings
                        .as_ref()
                        .and_then(|settings| settings.blend_policy.clone())
                        .map(Mutex::new),
                }),
            );
        Ok(NewSessionResponse::new(acp_session_id)
            .config_options(Self::config_options(session_settings.as_ref())))
    }

    /// `session/load`: only reachable once `initialize` has advertised
    /// `agentCapabilities.loadSession` (set unconditionally in `serve` below,
    /// since this handler exists). Replay-then-respond is the client's
    /// contract (`agent_client_protocol::session::RestoreSessionBuilder`'s
    /// own doc comment: "replay notifications sent before the response are
    /// available"), so nothing is sent to the client until the session is
    /// known-restorable -- a `session/load` that fails must not have already
    /// shown the client a history for a session it cannot actually resume.
    async fn load_session(
        &self,
        request: LoadSessionRequest,
        connection: &ConnectionTo<Client>,
    ) -> AcpResult<LoadSessionResponse> {
        if !request.cwd.is_absolute() {
            return Err(AcpError::invalid_params()
                .data(format!("cwd must be absolute: {}", request.cwd.display())));
        }
        let workspace_id = crate::host::workspace_id_for(&request.cwd);
        let arabica_session_id = StructureSessionId::new(request.session_id.to_string());

        let stored = self
            .session_store
            .read(&workspace_id, &arabica_session_id)
            .map_err(|error| {
                AcpError::invalid_params().data(format!(
                    "cannot load session {}: {error}",
                    request.session_id
                ))
            })?;
        let original_events = stored.events.clone();

        let store = self
            .session_store
            .open(&workspace_id, &arabica_session_id)
            .map_err(|error| AcpError::internal_error().data(error.to_string()))?;

        let session_settings = self
            .provider_settings
            .as_ref()
            .map(|settings| settings.for_workspace(&self.arabica_home, &request.cwd))
            .transpose()?;
        let model = match &session_settings {
            Some(settings) => settings.build_model()?,
            None => (self.model_factory)()?,
        };
        let mcp = connect_session_mcp(
            request.mcp_servers,
            &request.cwd,
            &self.arabica_home,
            Some(Arc::new(mcp_credentials::AcpCredentialBroker::new(
                connection.clone(),
            ))),
        )
        .await?;
        let runtime = self.build_runtime(model, &request.cwd, mcp, session_settings.as_ref())?;
        let mut manager = SessionManager::with_ids(runtime, Box::new(UuidIds));
        let restore_report = manager
            .restore_session(
                stored.into_snapshot(),
                CommandId::new(uuid::Uuid::now_v7().to_string()),
                Some(store.as_ref() as &dyn SessionEventObserver),
            )
            .map_err(session_error)?;
        Self::activate_restored_session(&mut manager, &arabica_session_id, &store).await?;

        let acp_session_id = AcpSessionId::new(arabica_session_id.to_string());
        // Original history first, then any repair Events restore_session
        // synthesized for a run the previous connection never got to finish
        // (dangling tool calls, then run.failed) -- the repairs are new
        // Events appended after the stored history, not part of it, so they
        // belong after it in replay order too.
        let mut open_calls = mapping::OpenToolCalls::default();
        for envelope in original_events
            .iter()
            .chain(restore_report.repaired_events.iter())
        {
            let mut updates =
                mapping::replay_updates_for(&envelope.event, &envelope.run_id, &request.cwd);
            updates.extend(open_calls.track(&envelope.event, &envelope.run_id));
            for update in updates {
                if let Err(error) = connection
                    .send_notification(SessionNotification::new(acp_session_id.clone(), update))
                {
                    eprintln!(
                        "structure acp: dropped a session/update during session/load replay: {error}"
                    );
                }
            }
        }

        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .insert(
                acp_session_id,
                Arc::new(SessionEntry {
                    manager: Arc::new(tokio::sync::Mutex::new(manager)),
                    arabica_session_id,
                    cwd: request.cwd,
                    current_run: Mutex::new(None),
                    store,
                    provider_config: session_settings
                        .as_ref()
                        .map(|settings| Mutex::new(settings.initial.clone())),
                    model_configs: session_settings
                        .as_ref()
                        .map(|settings| Mutex::new(settings.model_configs.clone())),
                    blend_policy: session_settings
                        .as_ref()
                        .and_then(|settings| settings.blend_policy.clone())
                        .map(Mutex::new),
                }),
            );

        Ok(LoadSessionResponse::new()
            .config_options(Self::config_options(session_settings.as_ref())))
    }

    /// `session/resume`: only reachable once `initialize` has advertised
    /// `agentCapabilities.sessionCapabilities.resume`. The restore half of
    /// `load_session`, without the replay half -- "resume without returning
    /// previous messages" is the method's own documented contract, not a
    /// shortcut taken here. Deliberately a near-twin of `load_session`
    /// rather than a shared helper: the two methods differ in exactly one
    /// self-contained slice (the replay loop and its `connection` parameter)
    /// bracketed by identical restore logic on both sides, and factoring
    /// that out would cost more in indirection than it would save in lines.
    async fn resume_session(
        &self,
        request: ResumeSessionRequest,
        broker: Option<Arc<dyn CredentialBroker>>,
    ) -> AcpResult<ResumeSessionResponse> {
        if !request.cwd.is_absolute() {
            return Err(AcpError::invalid_params()
                .data(format!("cwd must be absolute: {}", request.cwd.display())));
        }
        let workspace_id = crate::host::workspace_id_for(&request.cwd);
        let arabica_session_id = StructureSessionId::new(request.session_id.to_string());

        let stored = self
            .session_store
            .read(&workspace_id, &arabica_session_id)
            .map_err(|error| {
                AcpError::invalid_params().data(format!(
                    "cannot resume session {}: {error}",
                    request.session_id
                ))
            })?;

        let store = self
            .session_store
            .open(&workspace_id, &arabica_session_id)
            .map_err(|error| AcpError::internal_error().data(error.to_string()))?;

        let session_settings = self
            .provider_settings
            .as_ref()
            .map(|settings| settings.for_workspace(&self.arabica_home, &request.cwd))
            .transpose()?;
        let model = match &session_settings {
            Some(settings) => settings.build_model()?,
            None => (self.model_factory)()?,
        };
        let mcp = connect_session_mcp(
            request.mcp_servers,
            &request.cwd,
            &self.arabica_home,
            broker,
        )
        .await?;
        let runtime = self.build_runtime(model, &request.cwd, mcp, session_settings.as_ref())?;
        let mut manager = SessionManager::with_ids(runtime, Box::new(UuidIds));
        manager
            .restore_session(
                stored.into_snapshot(),
                CommandId::new(uuid::Uuid::now_v7().to_string()),
                Some(store.as_ref() as &dyn SessionEventObserver),
            )
            .map_err(session_error)?;
        Self::activate_restored_session(&mut manager, &arabica_session_id, &store).await?;

        let acp_session_id = AcpSessionId::new(arabica_session_id.to_string());
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .insert(
                acp_session_id,
                Arc::new(SessionEntry {
                    manager: Arc::new(tokio::sync::Mutex::new(manager)),
                    arabica_session_id,
                    cwd: request.cwd,
                    current_run: Mutex::new(None),
                    store,
                    provider_config: session_settings
                        .as_ref()
                        .map(|settings| Mutex::new(settings.initial.clone())),
                    model_configs: session_settings
                        .as_ref()
                        .map(|settings| Mutex::new(settings.model_configs.clone())),
                    blend_policy: session_settings
                        .as_ref()
                        .and_then(|settings| settings.blend_policy.clone())
                        .map(Mutex::new),
                }),
            );

        Ok(ResumeSessionResponse::new()
            .config_options(Self::config_options(session_settings.as_ref())))
    }

    fn set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
    ) -> AcpResult<SetSessionConfigOptionResponse> {
        let initial_settings = self.provider_settings.as_ref().ok_or_else(|| {
            AcpError::invalid_request().data("provider configuration is unavailable")
        })?;
        let entry = self.entry(&request.session_id).ok_or_else(|| {
            AcpError::invalid_params().data(format!("unknown session {}", request.session_id))
        })?;
        let settings = initial_settings.configured_for_workspace(&self.arabica_home, &entry.cwd)?;
        let config_lock = entry.provider_config.as_ref().ok_or_else(|| {
            AcpError::invalid_request().data("provider configuration is unavailable")
        })?;
        let mut manager = entry.manager.try_lock().map_err(|_| {
            AcpError::invalid_request().data("a prompt is already in progress for this session")
        })?;
        let mut config = config_lock.lock().expect("provider config lock poisoned");
        let value = request
            .value
            .as_value_id()
            .ok_or_else(|| AcpError::invalid_params().data("expected a select value"))?
            .to_string();
        let config_id = request.config_id.to_string();
        if config_id == "blend.policy" {
            let mut next = if value == SOE_POLICY_ID {
                let preferences =
                    crate::config::read_workspace_settings(&self.arabica_home, &entry.cwd)
                        .map_err(|error| AcpError::invalid_params().data(error.to_string()))?;
                settings.with_soe_preferences(&preferences)?
            } else {
                let policy = settings
                    .blend_policies
                    .get(&value)
                    .cloned()
                    .ok_or_else(|| AcpError::invalid_params().data("unknown Blend policy"))?;
                let mut next = settings;
                next.initial = next
                    .model_configs
                    .get(&policy.default_model)
                    .cloned()
                    .ok_or_else(|| {
                        AcpError::invalid_params().data("policy default model is unavailable")
                    })?;
                next.blend_policy = Some(policy);
                next
            };
            // No-alias API hosts have intrinsic SOE without Blend routing.
            if next.aliases.is_empty() {
                next.blend_policy = None;
            }
            let selected_alias = next
                .blend_policy
                .as_ref()
                .map(|policy| policy.default_model.clone());
            return self.apply_provider_settings(
                &entry,
                manager.runtime_mut(),
                &mut config,
                next,
                |preferences| {
                    preferences.blend_policy = Some(value.clone());
                    if value == SOE_POLICY_ID
                        && let Some(alias) = selected_alias
                    {
                        preferences.model_alias = Some(alias);
                    }
                    // SOE's remembered model and thinking remain available when
                    // visiting a named policy, but do not affect its providers.
                },
            );
        }
        let current_policy = entry
            .blend_policy
            .as_ref()
            .map(|lock| lock.lock().expect("Blend policy lock poisoned").clone());
        if !settings.is_soe(current_policy.as_ref())
            && matches!(config_id.as_str(), "model" | "thinking")
        {
            return Err(AcpError::invalid_params().data(
                "model and thinking can be changed only under SOE; edit the configuration file for named policies",
            ));
        }
        let mut next = settings;
        next.initial = config.clone();
        next.blend_policy = current_policy;
        next.model_configs = entry
            .model_configs
            .as_ref()
            .map(|configs| configs.lock().expect("model configs lock poisoned").clone())
            .unwrap_or_else(|| next.model_configs.clone());
        let mut selected_alias = None;
        match config_id.as_str() {
            "model" if next.aliases.contains_key(&value) => {
                next.initial = next.model_configs.get(&value).cloned().ok_or_else(|| {
                    AcpError::invalid_params().data("selected model is unavailable")
                })?;
                next.blend_policy = Some(crate::config::soe_policy(value.clone()));
                selected_alias = Some(value.clone());
            }
            "model" if next.models.contains(&value) => next.initial.model = value.clone(),
            "thinking" => crate::config::set_thinking(&mut next.initial, &value)
                .map_err(|error| AcpError::invalid_params().data(error))?,
            "model" => {
                return Err(AcpError::invalid_params()
                    .data("model is not a configured model or Blend alias"));
            }
            _ => return Err(AcpError::invalid_params().data("unknown configuration option")),
        }
        let active_alias = next
            .blend_policy
            .as_ref()
            .map(|policy| policy.default_model.clone());
        if let Some(alias) = &active_alias {
            next.model_configs
                .insert(alias.clone(), next.initial.clone());
        }
        let selected_model = next.initial.model.clone();
        self.apply_provider_settings(
            &entry,
            manager.runtime_mut(),
            &mut config,
            next,
            |preferences| {
                preferences.blend_policy = Some(SOE_POLICY_ID.to_owned());
                if config_id == "thinking" {
                    if let Some(alias) = &active_alias {
                        preferences.thinking = None;
                        preferences
                            .model_thinking
                            .insert(alias.clone(), value.clone());
                    } else {
                        preferences.thinking = Some(value.clone());
                    }
                } else if let Some(alias) = &selected_alias {
                    preferences.model = None;
                    preferences.model_alias = Some(alias.clone());
                    preferences.thinking = None;
                } else {
                    preferences.model = Some(selected_model);
                }
            },
        )
    }

    fn apply_provider_settings(
        &self,
        entry: &SessionEntry,
        runtime: &mut HostRuntime,
        config: &mut ApiProviderConfig,
        next: AcpProviderSettings,
        edit_preferences: impl FnOnce(&mut crate::config::WorkspaceSettings),
    ) -> AcpResult<SetSessionConfigOptionResponse> {
        let model = next.build_model()?;
        let previous_policy = entry
            .blend_policy
            .as_ref()
            .map(|lock| lock.lock().expect("Blend policy lock poisoned").clone());
        let previous_model = std::mem::replace(runtime.model_mut(), model);
        if let Err(error) = runtime.set_blend_policy(next.blend_policy.clone()) {
            *runtime.model_mut() = previous_model;
            return Err(runtime_error(error));
        }
        if let Err(error) =
            crate::config::save_workspace_settings(&self.arabica_home, &entry.cwd, edit_preferences)
        {
            *runtime.model_mut() = previous_model;
            runtime
                .set_blend_policy(previous_policy)
                .map_err(runtime_error)?;
            return Err(AcpError::internal_error().data(error.to_string()));
        }
        *config = next.initial.clone();
        if let Some(lock) = &entry.blend_policy
            && let Some(policy) = &next.blend_policy
        {
            *lock.lock().expect("Blend policy lock poisoned") = policy.clone();
        }
        if let Some(configs) = &entry.model_configs {
            *configs.lock().expect("model configs lock poisoned") = next.model_configs.clone();
        }
        Ok(SetSessionConfigOptionResponse::new(
            next.options(config, next.blend_policy.as_ref()),
        ))
    }

    /// `session/list`: only reachable once `initialize` has advertised
    /// `agentCapabilities.sessionCapabilities.list` (set unconditionally in
    /// `serve` below, since this handler exists). Synchronous: unlike
    /// `new_session`/`load_session`, nothing here touches a runtime or a
    /// model, only `$ARABICA_HOME` on disk.
    fn list_sessions(&self, request: ListSessionsRequest) -> AcpResult<ListSessionsResponse> {
        if let Some(cwd) = &request.cwd
            && !cwd.is_absolute()
        {
            return Err(
                AcpError::invalid_params().data(format!("cwd must be absolute: {}", cwd.display()))
            );
        }
        // No cwd filter means every workspace, the same "cwd absent" ->
        // "no workspace scope" mapping print mode's `structure sessions
        // list --all` uses (`SessionStore::list`'s own
        // `workspace_id: Option<&WorkspaceId>` parameter).
        let workspace_id = request
            .cwd
            .as_ref()
            .map(|cwd| crate::host::workspace_id_for(cwd));
        let listings = self
            .session_store
            .list(workspace_id.as_ref())
            .map_err(|error| AcpError::internal_error().data(error.to_string()))?;
        let sessions = listings
            .into_iter()
            .map(|listing| {
                let mut info = SessionInfo::new(
                    AcpSessionId::new(listing.header.id.to_string()),
                    listing.header.cwd,
                );
                if let Some(title) = listing.header.title {
                    info = info.title(title);
                }
                if let Some(modified_at_ms) = listing.updated_at_ms {
                    info = info.updated_at(time::to_iso8601(modified_at_ms));
                }
                info
            })
            .collect();
        Ok(ListSessionsResponse::new(sessions))
    }

    fn cancel(&self, session_id: &AcpSessionId) {
        let Some(entry) = self.entry(session_id) else {
            return;
        };
        if let Some(cancellation) = entry
            .current_run
            .lock()
            .expect("current_run lock poisoned")
            .as_ref()
        {
            cancellation.cancel();
        }
    }

    /// `session/close`: only reachable once `initialize` has advertised
    /// `agentCapabilities.sessionCapabilities.close`. Maps to
    /// `Command::SessionSuspend`, not `Command::SessionClose` -- Structure's
    /// own `session.close` is a terminal state no further Command can move a
    /// session out of, but ACP's `session/close` only means "this
    /// connection is done with the session for now," and the same session
    /// can still come back later through `session/load`/`session/resume`.
    /// Any in-flight run is cancelled first (the same non-blocking signal
    /// `session/cancel` sends) before waiting on the session's own lock, so
    /// this does not hang waiting for a run that would otherwise keep going
    /// on its own; removed from `self.sessions` only once the suspend
    /// itself has actually succeeded, so a rejected suspend leaves the
    /// session exactly as promptable as it was before this call.
    async fn close_session(&self, request: CloseSessionRequest) -> AcpResult<CloseSessionResponse> {
        let Some(entry) = self.entry(&request.session_id) else {
            return Err(
                AcpError::invalid_params().data(format!("unknown session {}", request.session_id))
            );
        };
        self.cancel(&request.session_id);

        let envelope = CommandEnvelope::new(
            CommandId::new(uuid::Uuid::now_v7().to_string()),
            Some(entry.arabica_session_id.clone()),
            Command::SessionSuspend,
        );
        let control = DispatchControl {
            run: RunControl::default(),
            observer: Some(Arc::clone(&entry.store) as Arc<dyn SessionEventObserver>),
        };
        let mut guard = entry.manager.lock().await;
        guard
            .dispatch(envelope, control)
            .await
            .map_err(session_error)?;
        drop(guard);

        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .remove(&request.session_id);

        Ok(CloseSessionResponse::new())
    }
}

fn provider_error(error: arabica_provider::ProviderError) -> AcpError {
    AcpError::internal_error().data(error.to_string())
}

fn runtime_error(error: arabica_runtime::RuntimeError) -> AcpError {
    AcpError::internal_error().data(error.to_string())
}

fn session_error(error: SessionError) -> AcpError {
    match error.code {
        arabica_protocol::ErrorCode::SessionNotFound
        | arabica_protocol::ErrorCode::InvalidCommand
        | arabica_protocol::ErrorCode::InvalidSessionState
        | arabica_protocol::ErrorCode::ProtocolVersionMismatch => {
            AcpError::invalid_params().data(error.message)
        }
        _ => AcpError::internal_error().data(error.message),
    }
}

/// Runs `arabica acp` to completion (until stdin closes). Every prompt
/// turn asks the ACP client for permission through `permission::bridge` and
/// streams progress through `mapping::AcpObserver`; neither ever writes to
/// stdout, which carries only this connection's own JSON-RPC frames.
pub async fn run(resolved: ResolvedCliConfig, tool_policy: LocalRunnerPolicy) -> AcpResult<()> {
    let arabica_home = arabica_adapters::default_arabica_home()
        .map_err(|error| AcpError::internal_error().data(error.to_string()))?;
    let settings = AcpProviderSettings::from_resolved(resolved.invocation.clone(), &resolved)?;
    let permission_policy = resolved.permission_policy.clone();
    let model_catalog = resolved.model_catalog();
    let model_factory: Arc<ModelFactory> =
        Arc::new(move || model_catalog.build_model().map_err(provider_error));
    let (transport, stdin_closed) = stdio::transport();
    stdio::serve_until_shutdown(
        serve(
            AcpState::new(model_factory, tool_policy, arabica_home)
                .with_provider_settings(settings)
                .with_permission_policy(permission_policy),
            transport,
        ),
        stdin_closed,
        stdio::SHUTDOWN_GRACE,
    )
    .await
}

/// The handler chain, generic over the transport so tests can drive it
/// through an in-memory [`agent_client_protocol::Channel`] instead of real
/// stdio.
async fn serve(
    state: AcpState,
    transport: impl agent_client_protocol::ConnectTo<Agent>,
) -> AcpResult<()> {
    Agent
        .builder()
        .name("arabica")
        .on_receive_request(
            async move |request: InitializeRequest,
                        responder: Responder<InitializeResponse>,
                        _connection: ConnectionTo<Client>| {
                let _ = request.protocol_version;
                responder.respond(
                    InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .prompt_capabilities(PromptCapabilities::new().image(true))
                                .load_session(true)
                                .mcp_capabilities(McpCapabilities::new().http(true))
                                .session_capabilities(
                                    SessionCapabilities::new()
                                        .list(SessionListCapabilities::new())
                                        .resume(SessionResumeCapabilities::new())
                                        .close(SessionCloseCapabilities::new()),
                                ),
                        )
                        .agent_info(Implementation::new("arabica", env!("CARGO_PKG_VERSION")))
                        .meta(serde_json::Map::from_iter([
                            (
                                "arabica.evaluation".into(),
                                serde_json::json!({
                                    "schemaVersion": 1,
                                    "get": "_arabica/evaluation/get",
                                    "refresh": "_arabica/evaluation/refresh",
                                    "policyAction": "_arabica/evaluation/policy/action",
                                    "score": "_arabica/evaluation/score",
                                    "asynchronous": true
                                }),
                            ),
                            (
                                "arabica.mcpAuth".into(),
                                serde_json::json!({
                                    "schemaVersion": 1,
                                    "metaKey": crate::mcp::auth::META_KEY,
                                    "modes": ["broker", "oauth"],
                                    "credential": crate::mcp::auth::CREDENTIAL_METHOD
                                }),
                            ),
                            (
                                "arabica.session".into(),
                                serde_json::json!({
                                    "schemaVersion": 1,
                                    "rename": session_metadata::RENAME_METHOD,
                                    "maxTitleLength": session_metadata::MAX_TITLE_LENGTH
                                }),
                            ),
                        ])),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    // Session setup may ask the client for MCP credentials,
                    // so it runs off the dispatch loop that delivers the reply.
                    let state = state.clone();
                    let broker: Arc<dyn CredentialBroker> = Arc::new(
                        mcp_credentials::AcpCredentialBroker::new(connection.clone()),
                    );
                    connection.spawn(async move {
                        match state.new_session(request, Some(broker)).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: PromptRequest,
                            responder: Responder<PromptResponse>,
                            connection: ConnectionTo<Client>| {
                    handle_prompt(state.clone(), request, responder, connection)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: SetSessionConfigOptionRequest,
                            responder: Responder<SetSessionConfigOptionResponse>,
                            _connection: ConnectionTo<Client>| {
                    match state.set_config_option(request) {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: LoadSessionRequest,
                            responder: Responder<LoadSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let state = state.clone();
                    let task_connection = connection.clone();
                    connection.spawn(async move {
                        match state.load_session(request, &task_connection).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: ListSessionsRequest,
                            responder: Responder<ListSessionsResponse>,
                            _connection: ConnectionTo<Client>| {
                    match state.list_sessions(request) {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: ResumeSessionRequest,
                            responder: Responder<ResumeSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let state = state.clone();
                    let broker: Arc<dyn CredentialBroker> = Arc::new(
                        mcp_credentials::AcpCredentialBroker::new(connection.clone()),
                    );
                    connection.spawn(async move {
                        match state.resume_session(request, Some(broker)).await {
                            Ok(response) => responder.respond(response),
                            Err(error) => responder.respond_with_error(error),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: CloseSessionRequest,
                            responder: Responder<CloseSessionResponse>,
                            _connection: ConnectionTo<Client>| {
                    match state.close_session(request).await {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: session_metadata::RenameSessionRequest,
                            responder: Responder<session_metadata::RenameSessionResponse>,
                            _connection: ConnectionTo<Client>| {
                    match session_metadata::rename(&state, request) {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: evaluation::GetEvaluationRequest,
                            responder: Responder<serde_json::Value>,
                            _connection: ConnectionTo<Client>| {
                    match evaluation::query(&state, &request.session_id, false) {
                        Ok(view) => responder.respond(view),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: evaluation::RefreshEvaluationRequest,
                            responder: Responder<serde_json::Value>,
                            _connection: ConnectionTo<Client>| {
                    match evaluation::query(&state, &request.session_id, true) {
                        Ok(view) => responder.respond(view),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: evaluation::PolicyActionRequest,
                            responder: Responder<serde_json::Value>,
                            _connection: ConnectionTo<Client>| {
                    match evaluation::policy_action(&state, &request) {
                        Ok(view) => responder.respond(view),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: evaluation::ScoreRunRequest,
                            responder: Responder<serde_json::Value>,
                            _connection: ConnectionTo<Client>| {
                    match evaluation::score_run(&state, &request) {
                        Ok(view) => responder.respond(view),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = state.clone();
                async move |notification: CancelNotification, _connection: ConnectionTo<Client>| {
                    state.cancel(&notification.session_id);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await
}

/// Connect an ACP request's client-supplied MCP servers, then the ones
/// declared in the user config file behind them; when both declare the same
/// name the client's entry wins, because the editor is the more specific
/// configuration. A client-supplied server that fails to connect fails the
/// request (the client asked for it); a user-config server that fails is
/// reported on stderr and skipped, so one broken entry in the config file
/// cannot take the session down.
async fn connect_session_mcp(
    client_servers: Vec<McpServer>,
    cwd: &Path,
    arabica_home: &Path,
    broker: Option<Arc<dyn CredentialBroker>>,
) -> AcpResult<crate::mcp::McpTools> {
    let environment = crate::mcp::auth::AuthEnvironment {
        arabica_home: Some(arabica_home.to_path_buf()),
        broker,
    };
    let client_names: HashSet<String> = client_servers
        .iter()
        .map(crate::mcp::server_name)
        .map(str::to_owned)
        .collect();
    let mut tools = crate::mcp::McpTools::connect(client_servers, cwd, &environment)
        .await
        .map_err(|error| AcpError::invalid_params().data(error))?;
    let configured = crate::config::user_config_mcp(arabica_home)
        .map_err(|error| AcpError::internal_error().data(error.to_string()))?;
    let not_supplied_by_client = configured
        .into_iter()
        .filter(|server| !client_names.contains(crate::mcp::server_name(server)))
        .collect::<Vec<_>>();
    let (extra, diagnostics) =
        crate::mcp::McpTools::connect_lenient(not_supplied_by_client, cwd, &environment).await;
    for diagnostic in diagnostics {
        eprintln!("structure: {diagnostic}");
    }
    tools
        .extend(extra)
        .map_err(|error| AcpError::invalid_params().data(error))?;
    Ok(tools)
}

/// The `session/prompt` handler proper, split out of the closure only for
/// readability: look up the session and claim its manager synchronously (so
/// a concurrent second prompt on the same session is rejected immediately,
/// not queued), then hand the actual turn to a spawned task and return.
fn handle_prompt(
    state: AcpState,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
    connection: ConnectionTo<Client>,
) -> AcpResult<()> {
    let Some(entry) = state.entry(&request.session_id) else {
        return responder.respond_with_error(
            AcpError::invalid_params().data(format!("unknown session {}", request.session_id)),
        );
    };
    let Ok(mut guard) = Arc::clone(&entry.manager).try_lock_owned() else {
        return responder.respond_with_error(
            AcpError::invalid_request().data("a prompt is already in progress for this session"),
        );
    };

    let images = match content::prompt_images(&request.prompt) {
        Ok(images) => images,
        Err(message) => {
            return responder.respond_with_error(AcpError::invalid_params().data(message));
        }
    };
    let content = content::prompt_text(&request.prompt);
    let envelope = CommandEnvelope::new(
        CommandId::new(uuid::Uuid::now_v7().to_string()),
        Some(entry.arabica_session_id.clone()),
        Command::MessageSend { content, images },
    );
    let cancellation = RunCancellation::new();
    *entry.current_run.lock().expect("current_run lock poisoned") = Some(cancellation.clone());

    let (permission_tx, permission_rx) = tokio::sync::mpsc::unbounded_channel();
    let acp_observer = Arc::new(mapping::AcpObserver::new(
        connection.clone(),
        request.session_id.clone(),
        entry.cwd.clone(),
    ));
    let progress = acp_observer.progress_sink();
    // Re-read the workspace `AGENTS.md` files so a file edited mid-session
    // reaches this turn's model request, matching terminal chat's per-turn
    // refresh.
    guard
        .runtime_mut()
        .set_system_instructions(crate::host::system_instructions(&entry.cwd));
    let model = guard.runtime_mut().model_mut();
    match model {
        HostModel::Api(_) => {
            let old = std::mem::replace(
                model,
                HostModel::Scripted(crate::host::ScriptedModel::default()),
            );
            if let HostModel::Api(provider) = old {
                *model = HostModel::StreamingApi(provider, progress);
            }
        }
        HostModel::StreamingApi(_, sink) => *sink = progress,
        HostModel::Blend(_) => {}
        HostModel::Scripted(_) => {}
    }
    let mut observers: Vec<Arc<dyn SessionEventObserver>> = vec![
        Arc::clone(&entry.store) as Arc<dyn SessionEventObserver>,
        acp_observer as Arc<dyn SessionEventObserver>,
    ];
    crate::evaluation::attach(&mut observers, &state.arabica_home);
    let observer: Arc<dyn SessionEventObserver> = Arc::new(FanOutObserver::new(observers));
    let control = DispatchControl {
        run: RunControl {
            cancellation: Some(cancellation),
            permissions: Some(ToolPermissionGate {
                policy: state.permission_policy.clone(),
                approver: Some(permission_tx),
            }),
        },
        observer: Some(observer),
    };

    let session_id = request.session_id.clone();
    let permission_connection = connection.clone();
    let permission_cwd = entry.cwd.clone();
    connection.spawn(async move {
        tokio::spawn(permission::bridge(
            permission_rx,
            permission_connection,
            session_id,
            permission_cwd,
        ));
        let mut guard = guard;
        let result = guard.dispatch(envelope, control).await;
        drop(guard);
        *entry.current_run.lock().expect("current_run lock poisoned") = None;

        let response = match result {
            Ok(events) => match stop_reason::classify(&events) {
                stop_reason::PromptOutcome::Stopped(reason) => {
                    responder.respond(PromptResponse::new(reason))
                }
                stop_reason::PromptOutcome::Failed(message) => {
                    responder.respond_with_error(AcpError::internal_error().data(message))
                }
            },
            Err(error) => responder.respond_with_error(session_error(error)),
        };
        if let Err(error) = response {
            eprintln!("structure acp: failed to send a session/prompt response: {error}");
        }
        Ok(())
    })
}

#[cfg(test)]
mod round_trip;
