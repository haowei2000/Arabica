//! Drives `serve` over an in-memory `Channel::duplex()` with a real
//! `Client` builder standing in for the editor, so the concurrency this
//! module depends on (`cx.spawn`, the live observer, the permission
//! bridge) is exercised for real rather than assumed from reading the
//! code. A fuller scenario matrix (cancellation mid-run, step limits,
//! provider errors, a real `arabica acp` binary against a mock HTTP
//! server) is T9's job; this is the minimum that must work for T7 to be
//! trustworthy at all.

use std::path::Path;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use agent_client_protocol::schema::v1::SessionConfigKind;
use agent_client_protocol::schema::v1::{
    CloseSessionRequest as AcpCloseSessionRequest, ContentBlock as AcpContentBlock, EnvVariable,
    InitializeRequest as AcpInitializeRequest, ListSessionsRequest as AcpListSessionsRequest,
    LoadSessionRequest as AcpLoadSessionRequest, McpServer, McpServerStdio,
    NewSessionRequest as AcpNewSessionRequest, PermissionOptionKind,
    PromptRequest as AcpPromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, ResumeSessionRequest as AcpResumeSessionRequest,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, StopReason, ToolCallStatus,
};
use agent_client_protocol::{Channel, Client as ClientRole, Responder};
use arabica_model::{
    FinishReason, MessageItem, RuntimeItem, RuntimeResponse, RuntimeRole, RuntimeUsage,
    ToolCallItem,
};
use arabica_provider::{ModelProvider, ModelRunResult};

use super::*;
use crate::host::ScriptedModel;

fn text_result(text: &str) -> ModelRunResult {
    ModelRunResult {
        final_output: Some(text.to_owned()),
        prepared_request: None,
        response: Some(RuntimeResponse {
            items: vec![RuntimeItem::Message(MessageItem::text(
                RuntimeRole::Assistant,
                text,
            ))],
            finish_reason: Some(FinishReason::Stop),
            usage: RuntimeUsage::default(),
            provider_state: None,
        }),
    }
}

fn tool_call_result(name: &str, arguments: serde_json::Value) -> ModelRunResult {
    ModelRunResult {
        final_output: None,
        prepared_request: None,
        response: Some(RuntimeResponse {
            items: vec![RuntimeItem::ToolCall(ToolCallItem {
                id: None,
                call_id: "call-1".to_owned(),
                name: name.to_owned(),
                arguments,
                provider_state: None,
            })],
            finish_reason: Some(FinishReason::ToolCalls),
            usage: RuntimeUsage::default(),
            provider_state: None,
        }),
    }
}

fn temp_root(label: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is valid")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("structure-acp-round-trip-{label}-{unique}"));
    std::fs::create_dir_all(&root).expect("test root is created");
    root
}

fn scripted_state(
    results: Vec<ModelRunResult>,
    tool_policy: LocalRunnerPolicy,
    arabica_home: &Path,
) -> AcpState {
    let results = StdMutex::new(Some(results));
    let model_factory: Arc<ModelFactory> = Arc::new(move || {
        Ok(HostModel::Scripted(ScriptedModel::new(
            results
                .lock()
                .expect("results lock poisoned")
                .take()
                .unwrap_or_default(),
        )))
    });
    AcpState::new(model_factory, tool_policy, arabica_home.to_path_buf())
}

/// The exact policy `main.rs` builds for `arabica acp` (`coding()`
/// plus `shell`, opted in at the policy layer and gated by the
/// permission bridge): tests that exercise the shell tool use this so a
/// policy drift between the real binary and its own tests fails loudly.
fn acp_tool_policy() -> LocalRunnerPolicy {
    LocalRunnerPolicy::coding().with_tool(arabica_runner::LocalTool::Shell)
}

/// Runs the agent side on a background task and returns its `JoinHandle`
/// alongside the client-role `ConnectionTo` half of an in-memory
/// channel pair. Callers drive the client through `client`.
fn spawn_agent(state: AcpState) -> (tokio::task::JoinHandle<AcpResult<()>>, Channel) {
    let (agent_channel, client_channel) = Channel::duplex();
    (tokio::spawn(serve(state, agent_channel)), client_channel)
}

#[tokio::test]
async fn streaming_chat_updates_reach_acp_once() {
    use axum::Json;
    use axum::routing::post;
    use axum::{Router, serve};
    async fn completion(
        Json(body): Json<serde_json::Value>,
    ) -> ([(axum::http::HeaderName, &'static str); 1], String) {
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"]["type"], "enabled");
        let chunks = [
            serde_json::json!({"choices":[{"delta":{"reasoning_content":"reason "}}]}),
            serde_json::json!({"choices":[{"delta":{"reasoning_content":"here","content":"hello "}}]}),
            serde_json::json!({"choices":[{"delta":{"content":"there"},"finish_reason":"stop"}]}),
        ];
        let body = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect::<String>()
            + "data: [DONE]\n\n";
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            body,
        )
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        serve(
            listener,
            Router::new().route("/v1/chat/completions", post(completion)),
        )
        .await
        .unwrap();
    });
    let config = ApiProviderConfig::new(
        ApiType::OpenAiChatCompletions,
        "test-key",
        format!("http://{address}/v1"),
        "mock-model",
    );
    let initial = config.clone();
    let factory: Arc<ModelFactory> = Arc::new(move || {
        ApiModelProvider::new(config.clone())
            .map(HostModel::Api)
            .map_err(provider_error)
    });
    let root = temp_root("streaming");
    let home = temp_root("streaming-home");
    let state = AcpState::new(factory, LocalRunnerPolicy::coding(), home.clone())
        .with_provider_settings(AcpProviderSettings {
            overrides: Default::default(),
            initial,
            models: vec!["mock-model".to_owned()],
            aliases: BTreeMap::new(),
            model_configs: BTreeMap::new(),
            blend_policy: None,
            blend_policies: BTreeMap::new(),
        });
    let (server, channel) = spawn_agent(state);
    let updates = Arc::new(StdMutex::new(Vec::<SessionUpdate>::new()));
    let received = Arc::clone(&updates);
    let outcome = ClientRole
        .builder()
        .name("stream-client")
        .on_receive_notification(
            async move |notification: SessionNotification, _connection| {
                received.lock().unwrap().push(notification.update);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(channel, async move |cx| {
            cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(AcpNewSessionRequest::new(root.clone()))
                .block_task()
                .await?;
            assert_eq!(session.config_options.as_ref().map(Vec::len), Some(3));
            let changed = cx
                .send_request(SetSessionConfigOptionRequest::new(
                    session.session_id.clone(),
                    "thinking",
                    "on",
                ))
                .block_task()
                .await?;
            assert_eq!(changed.config_options.len(), 3);
            let result = cx
                .send_request(AcpPromptRequest::new(
                    session.session_id,
                    vec![AcpContentBlock::from("hello")],
                ))
                .block_task()
                .await?;
            Ok(result.stop_reason)
        })
        .await
        .expect("ACP stream succeeds");
    assert_eq!(outcome, StopReason::EndTurn);
    let updates = updates.lock().unwrap();
    let mut message = String::new();
    let mut thought = String::new();
    for update in updates.iter() {
        let target = match update {
            SessionUpdate::AgentMessageChunk(_) => &mut message,
            SessionUpdate::AgentThoughtChunk(_) => &mut thought,
            _ => continue,
        };
        let chunk = match update {
            SessionUpdate::AgentMessageChunk(chunk) | SessionUpdate::AgentThoughtChunk(chunk) => {
                chunk
            }
            _ => unreachable!(),
        };
        if let agent_client_protocol::schema::v1::ContentBlock::Text(text) = &chunk.content {
            target.push_str(&text.text);
        }
    }
    assert_eq!(message, "hello there");
    assert_eq!(thought, "reason here");
    drop(updates);
    server.abort();
    std::fs::remove_dir_all(home).ok();
}

#[tokio::test]
async fn acp_config_switches_model_and_thinking_for_the_next_turn() {
    let root = temp_root("config");
    let arabica_home = temp_root("config-home");
    let initial = ApiProviderConfig::new(
        ApiType::OpenAiChatCompletions,
        "test-key",
        "http://127.0.0.1:9/v1",
        "first-model",
    );
    let factory_config = initial.clone();
    let model_factory: Arc<ModelFactory> = Arc::new(move || {
        ApiModelProvider::new(factory_config.clone())
            .map(HostModel::Api)
            .map_err(provider_error)
    });
    let state = AcpState::new(
        model_factory,
        LocalRunnerPolicy::coding(),
        arabica_home.clone(),
    )
    .with_provider_settings(AcpProviderSettings {
        overrides: Default::default(),
        initial,
        models: vec!["first-model".to_owned(), "second-model".to_owned()],
        aliases: BTreeMap::new(),
        model_configs: BTreeMap::new(),
        blend_policy: None,
        blend_policies: BTreeMap::new(),
    });
    let session = state
        .new_session(NewSessionRequest::new(root.clone()), None)
        .await
        .unwrap();
    assert_eq!(session.config_options.as_ref().unwrap().len(), 3);
    let response = state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "model",
            "second-model",
        ))
        .unwrap();
    assert_eq!(response.config_options.len(), 3);
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "thinking",
            "on",
        ))
        .unwrap();
    let entry = state.entry(&session.session_id).unwrap();
    let manager = entry.manager.lock().await;
    let HostModel::Api(ApiModelProvider::OpenAiChatCompletions(provider)) =
        manager.runtime().model()
    else {
        panic!("expected Chat Completions provider");
    };
    assert_eq!(provider.config().model, "second-model");
    assert!(provider.config().thinking_enabled);
    drop(manager);
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn acp_soe_model_thinking_survive_named_policy_visits_and_resume() {
    let root = temp_root("blend-config");
    let arabica_home = temp_root("blend-config-home");
    let initial = ApiProviderConfig::new(
        ApiType::OpenAiResponses,
        "test-key",
        "http://127.0.0.1:9/v1",
        "model-fast",
    );
    let aliases = BTreeMap::from([
        ("fast".to_owned(), "model-fast".to_owned()),
        ("strong".to_owned(), "model-strong".to_owned()),
    ]);
    let model_configs = aliases
        .iter()
        .map(|(alias, model_id)| {
            let mut config = initial.clone();
            config.model = model_id.clone();
            (alias.clone(), config)
        })
        .collect::<BTreeMap<_, _>>();
    let policy = BlendRoutingPolicy {
        policy_id: "acp-test".to_owned(),
        version: 1,
        default_model: "fast".to_owned(),
        after_tool_success: Some("fast".to_owned()),
        after_tool_error: Some("strong".to_owned()),
        recovery_model: Some("strong".to_owned()),
        planning_model: None,
        tool_routes: Vec::new(),
        recovery_after_no_progress_steps: 2,
        minimum_model_dwell_steps: 1,
        tool_call_capable_models: Default::default(),
        typed_completion_capable_models: Default::default(),
    };
    let factory_config = initial.clone();
    let factory_aliases = aliases.clone();
    let factory_policy = policy.clone();
    let model_factory: Arc<ModelFactory> = Arc::new(move || {
        BlendProvider::from_shared_config(
            factory_config.clone(),
            &factory_policy.default_model,
            factory_aliases.clone(),
        )
        .map(HostModel::Blend)
        .map_err(provider_error)
    });
    let alternate_policy = BlendRoutingPolicy {
        policy_id: "simple".to_owned(),
        version: 1,
        default_model: "strong".to_owned(),
        after_tool_success: None,
        after_tool_error: None,
        recovery_model: None,
        planning_model: None,
        tool_routes: Vec::new(),
        recovery_after_no_progress_steps: 2,
        minimum_model_dwell_steps: 1,
        tool_call_capable_models: Default::default(),
        typed_completion_capable_models: Default::default(),
    };
    let blend_policies = BTreeMap::from([
        (policy.policy_id.clone(), policy.clone()),
        (alternate_policy.policy_id.clone(), alternate_policy),
    ]);
    let state = AcpState::new(
        model_factory,
        LocalRunnerPolicy::coding(),
        arabica_home.clone(),
    )
    .with_provider_settings(AcpProviderSettings {
        overrides: Default::default(),
        initial,
        models: aliases.keys().cloned().collect(),
        aliases,
        model_configs,
        blend_policy: Some(policy),
        blend_policies,
    });
    let session = state
        .new_session(NewSessionRequest::new(root.clone()), None)
        .await
        .unwrap();
    let options = session.config_options.as_ref().unwrap();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].id.to_string(), "blend.policy");
    let SessionConfigKind::Select(policy_select) = &options[0].kind else {
        panic!("policy option should be a select");
    };
    assert_eq!(policy_select.current_value.to_string(), "acp-test");
    for (option, value) in [("model", "strong"), ("thinking", "max")] {
        assert!(
            state
                .set_config_option(SetSessionConfigOptionRequest::new(
                    session.session_id.clone(),
                    option,
                    value,
                ))
                .is_err()
        );
    }
    assert!(
        crate::config::read_workspace_settings(&arabica_home, &root)
            .unwrap()
            .blend_policy
            .is_none()
    );
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "blend.policy",
            SOE_POLICY_ID,
        ))
        .unwrap();
    let response = state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "model",
            "strong",
        ))
        .unwrap();
    let updated_option = response
        .config_options
        .iter()
        .find(|option| option.id.to_string() == "model")
        .unwrap();
    let SessionConfigKind::Select(updated_select) = &updated_option.kind else {
        panic!("model option should be a select");
    };
    assert_eq!(updated_select.current_value.to_string(), "strong");
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "thinking",
            "max",
        ))
        .unwrap();
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "model",
            "fast",
        ))
        .unwrap();
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "thinking",
            "low",
        ))
        .unwrap();
    let entry = state.entry(&session.session_id).unwrap();
    let policy_response = state
        .set_config_option(SetSessionConfigOptionRequest::new(
            session.session_id.clone(),
            "blend.policy",
            "simple",
        ))
        .unwrap();
    let updated_policy_option = policy_response
        .config_options
        .iter()
        .find(|option| option.id.to_string() == "blend.policy")
        .unwrap();
    let SessionConfigKind::Select(updated_policy_select) = &updated_policy_option.kind else {
        panic!("policy option should be a select");
    };
    assert_eq!(updated_policy_select.current_value.to_string(), "simple");
    {
        let policy = entry.blend_policy.as_ref().unwrap().lock().unwrap();
        assert_eq!(policy.policy_id, "simple");
        assert_eq!(policy.default_model, "strong");
        assert_eq!(policy.after_tool_error, None);
    }
    let manager = entry.manager.lock().await;
    assert_eq!(manager.runtime().model().model_id(), Some("model-strong"));
    assert!(manager.runtime().model().supports_model_alias("fast"));
    assert_eq!(
        entry
            .blend_policy
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .default_model,
        "strong"
    );
    drop(manager);
    let saved = crate::config::read_workspace_settings(&arabica_home, &root).unwrap();
    assert_eq!(saved.blend_policy.as_deref(), Some("simple"));
    assert_eq!(saved.model_alias.as_deref(), Some("fast"));
    assert_eq!(saved.model_thinking["strong"], "max");
    assert_eq!(saved.model_thinking["fast"], "low");
    let restored = state
        .new_session(NewSessionRequest::new(root.clone()), None)
        .await
        .unwrap();
    let restored_entry = state.entry(&restored.session_id).unwrap();
    assert_eq!(
        restored_entry
            .blend_policy
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .policy_id,
        "simple"
    );
    assert_eq!(
        restored_entry
            .provider_config
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .reasoning_effort
            .as_deref(),
        None
    );
    let other_root = temp_root("blend-other-workspace");
    let isolated = state
        .new_session(NewSessionRequest::new(other_root.clone()), None)
        .await
        .unwrap();
    let isolated_entry = state.entry(&isolated.session_id).unwrap();
    assert_eq!(
        isolated_entry
            .blend_policy
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .default_model,
        "fast"
    );
    assert!(
        !isolated_entry
            .provider_config
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .thinking_enabled
    );
    let active = restored_entry.manager.lock().await;
    assert!(
        state
            .set_config_option(SetSessionConfigOptionRequest::new(
                restored.session_id.clone(),
                "blend.policy",
                SOE_POLICY_ID,
            ))
            .is_err()
    );
    drop(active);
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            restored.session_id.clone(),
            "blend.policy",
            SOE_POLICY_ID,
        ))
        .unwrap();
    assert_eq!(
        restored_entry
            .blend_policy
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .default_model,
        "fast"
    );
    assert_eq!(
        crate::config::thinking_level(
            &restored_entry
                .provider_config
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
        ),
        "low"
    );
    state
        .set_config_option(SetSessionConfigOptionRequest::new(
            restored.session_id.clone(),
            "model",
            "strong",
        ))
        .unwrap();
    assert_eq!(
        crate::config::thinking_level(
            &restored_entry
                .provider_config
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
        ),
        "max"
    );
    // Release the test's retained writer before reopening the same session.
    drop(restored_entry);
    state
        .close_session(CloseSessionRequest::new(restored.session_id.clone()))
        .await
        .unwrap();
    let resumed = state
        .resume_session(
            ResumeSessionRequest::new(restored.session_id.clone(), root.clone()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.config_options.as_ref().unwrap().len(), 3);
    let resumed_entry = state.entry(&restored.session_id).unwrap();
    assert_eq!(
        resumed_entry
            .blend_policy
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .policy_id,
        SOE_POLICY_ID
    );
    assert_eq!(
        resumed_entry
            .blend_policy
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .default_model,
        "strong"
    );
    assert_eq!(
        crate::config::thinking_level(
            &resumed_entry
                .provider_config
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
        ),
        "max"
    );
    std::fs::remove_dir_all(other_root).ok();
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn client_supplied_stdio_mcp_tool_is_discovered_approved_and_executed() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_server.rs");
    let root = temp_root("mcp-tool");
    let server_binary = root.join(format!("mcp-server{}", std::env::consts::EXE_SUFFIX));
    let compile = std::process::Command::new("rustc")
        .args(["--edition=2024", "-o"])
        .arg(&server_binary)
        .arg(&fixture)
        .output()
        .expect("rustc is available to compile the MCP fixture");
    assert!(
        compile.status.success(),
        "MCP fixture compilation failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let marker = root.join("mcp-result.txt");
    let arabica_home = temp_root("mcp-tool-home");
    let state = scripted_state(
        vec![
            tool_call_result("mcp__fixture__echo", serde_json::json!({"value": "worked"})),
            text_result("done"),
        ],
        acp_tool_policy(),
        &arabica_home,
    );
    let (server, client_channel) = spawn_agent(state);
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mcp_server = McpServer::Stdio(McpServerStdio::new("fixture", server_binary).env(vec![
        EnvVariable::new("MCP_TEST_MARKER", marker.display().to_string()),
    ]));
    let outcome = tokio::time::timeout(Duration::from_secs(20), {
        let asked = asked.clone();
        let root = root.clone();
        ClientRole
            .builder()
            .name("test-client")
            .on_receive_request(
                async move |request: RequestPermissionRequest,
                            responder: Responder<RequestPermissionResponse>,
                            _connection| {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let allow_once = request
                        .options
                        .iter()
                        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
                        .expect("allow once is offered")
                        .option_id
                        .clone();
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            allow_once,
                        )),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_channel, async move |cx| {
                let initialize = cx
                    .send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert!(initialize.agent_capabilities.mcp_capabilities.http);
                let session = cx
                    .send_request(AcpNewSessionRequest::new(root).mcp_servers(vec![mcp_server]))
                    .block_task()
                    .await?;
                let prompt = cx
                    .send_request(AcpPromptRequest::new(
                        session.session_id,
                        vec![AcpContentBlock::from("echo worked")],
                    ))
                    .block_task()
                    .await?;
                Ok(prompt.stop_reason)
            })
    })
    .await
    .expect("MCP round trip timed out")
    .expect("MCP round trip succeeded");
    assert_eq!(outcome, StopReason::EndTurn);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(&marker).expect("MCP tool ran"),
        "worked"
    );
    server.abort();
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

fn named_tool_call(call_id: &str, name: &str, arguments: serde_json::Value) -> ModelRunResult {
    let mut result = tool_call_result(name, arguments);
    if let Some(RuntimeResponse { items, .. }) = &mut result.response
        && let Some(RuntimeItem::ToolCall(call)) = items.first_mut()
    {
        call.call_id = call_id.to_owned();
    }
    result
}

#[tokio::test]
async fn broker_credentials_rotate_within_one_acp_session_and_stay_per_binding() {
    use crate::mcp::auth::{BrokerRequest, McpAuth, ProvidedCredential};
    use crate::mcp::auth_tests::{Fixture, Lifecycle};
    use agent_client_protocol::schema::v1::McpServerHttp;

    let fixture = Fixture::start(Lifecycle::Modern, true, &["a-1", "b-1"]).await;
    let root = temp_root("mcp-broker");
    let arabica_home = temp_root("mcp-broker-home");
    let state = scripted_state(
        vec![
            named_tool_call("call-a", "mcp__a__echo", serde_json::json!({"value": "a"})),
            named_tool_call("call-b", "mcp__b__echo", serde_json::json!({"value": "b"})),
            text_result("first turn"),
            named_tool_call(
                "call-a2",
                "mcp__a__echo",
                serde_json::json!({"value": "a-rotated"}),
            ),
            text_result("second turn"),
        ],
        acp_tool_policy(),
        &arabica_home,
    );
    let (server, client_channel) = spawn_agent(state);
    // The platform's view of each account's current token.
    let current = Arc::new(StdMutex::new(HashMap::from([
        ("account-a".to_owned(), "a-1".to_owned()),
        ("account-b".to_owned(), "b-1".to_owned()),
    ])));
    let asked = Arc::new(StdMutex::new(Vec::<(String, String)>::new()));
    let declare = |name: &str, binding: &str| {
        McpServer::Http(
            McpServerHttp::new(name, fixture.url.clone()).meta(
                McpAuth::Broker {
                    binding: binding.to_owned(),
                }
                .to_meta(),
            ),
        )
    };
    let servers = vec![declare("a", "account-a"), declare("b", "account-b")];
    let result = tokio::time::timeout(Duration::from_secs(20), {
        let current = current.clone();
        let asked = asked.clone();
        let root = root.clone();
        let fixture = &fixture;
        ClientRole
            .builder()
            .name("test-client")
            .on_receive_request(
                {
                    let current = current.clone();
                    async move |request: BrokerRequest,
                                responder: Responder<ProvidedCredential>,
                                _connection| {
                        asked.lock().unwrap().push((
                            request.binding.clone(),
                            serde_json::to_value(request.reason)
                                .unwrap()
                                .as_str()
                                .unwrap()
                                .to_owned(),
                        ));
                        let token = current.lock().unwrap().get(&request.binding).cloned();
                        responder.respond(match token {
                            Some(access_token) => ProvidedCredential::Granted {
                                access_token,
                                expires_in_seconds: Some(3600),
                            },
                            None => ProvidedCredential::NeedsAuthorization { message: None },
                        })
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest,
                            responder: Responder<RequestPermissionResponse>,
                            _connection| {
                    let allow_once = request
                        .options
                        .iter()
                        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
                        .expect("allow once is offered")
                        .option_id
                        .clone();
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            allow_once,
                        )),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_channel, async move |cx| {
                let initialize = cx
                    .send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let advertised = &initialize.meta.as_ref().unwrap()["arabica.mcpAuth"];
                assert_eq!(advertised["credential"], "_arabica/mcp/credential");
                assert_eq!(advertised["metaKey"], "arabica.auth");
                let session = cx
                    .send_request(AcpNewSessionRequest::new(root).mcp_servers(servers))
                    .block_task()
                    .await?;
                let first = cx
                    .send_request(AcpPromptRequest::new(
                        session.session_id.clone(),
                        vec![AcpContentBlock::from("use both accounts")],
                    ))
                    .block_task()
                    .await?;
                // The platform rotates account A; the agent session and
                // its MCP connections stay as they are.
                fixture.rotate("a-1", "a-2");
                current
                    .lock()
                    .unwrap()
                    .insert("account-a".to_owned(), "a-2".to_owned());
                let second = cx
                    .send_request(AcpPromptRequest::new(
                        session.session_id,
                        vec![AcpContentBlock::from("use account A again")],
                    ))
                    .block_task()
                    .await?;
                Ok((first.stop_reason, second.stop_reason))
            })
    })
    .await
    .expect("broker round trip timed out")
    .expect("broker round trip succeeded");
    assert_eq!(result, (StopReason::EndTurn, StopReason::EndTurn));
    assert_eq!(
        *asked.lock().unwrap(),
        [
            ("account-a".to_owned(), "initial".to_owned()),
            ("account-b".to_owned(), "initial".to_owned()),
            ("account-a".to_owned(), "rejected".to_owned()),
        ]
    );
    let calls = fixture
        .observed()
        .into_iter()
        .filter(|request| request.rpc_method == "tools/call")
        .map(|request| request.authorization.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        ["Bearer a-1", "Bearer b-1", "Bearer a-1", "Bearer a-2"]
    );
    server.abort();
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn evaluation_extensions_work_while_session_manager_is_locked() {
    let root = temp_root("evaluation-client");
    let home = temp_root("evaluation-client-home");
    let state = scripted_state(
        vec![text_result("unused")],
        LocalRunnerPolicy::coding(),
        &home,
    );
    let (server, channel) = spawn_agent(state.clone());
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        ClientRole
            .builder()
            .name("evaluation-client")
            .connect_with(channel, async move |cx| {
                let initialized = cx
                    .send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert_eq!(
                    initialized.meta.as_ref().unwrap()["arabica.evaluation"]["asynchronous"],
                    true
                );
                let session = cx
                    .send_request(AcpNewSessionRequest::new(root))
                    .block_task()
                    .await?;
                let entry = state.entry(&session.session_id).unwrap();
                let _guard = entry.manager.lock().await;
                let view = cx
                    .send_request(evaluation::GetEvaluationRequest {
                        session_id: session.session_id.clone(),
                    })
                    .block_task()
                    .await?;
                assert_eq!(view["schema_version"], 1);
                assert!(view["report"].is_null());
                assert!(
                    cx.send_request(evaluation::PolicyActionRequest {
                        session_id: session.session_id.clone(),
                        action: evaluation::PolicyAction::Propose,
                        policy_id: Some("missing-base".into()),
                        version: None,
                        target_version: None,
                    })
                    .block_task()
                    .await
                    .is_err()
                );
                let refreshed = cx
                    .send_request(evaluation::RefreshEvaluationRequest {
                        session_id: session.session_id,
                    })
                    .block_task()
                    .await?;
                assert_eq!(refreshed["refresh_accepted"], true);
                assert!(
                    cx.send_request(evaluation::GetEvaluationRequest {
                        session_id: AcpSessionId::new("unknown")
                    })
                    .block_task()
                    .await
                    .is_err()
                );
                Ok(())
            }),
    )
    .await
    .expect("evaluation query blocked on the running session");
    outcome.expect("evaluation extension round trip");
    server.abort();
}

#[tokio::test]
async fn rename_extension_persists_loaded_and_historical_sessions_without_model_calls() {
    let root = temp_root("rename-client");
    let home = temp_root("rename-client-home");
    let state = scripted_state(vec![], LocalRunnerPolicy::coding(), &home);
    let retained = state.clone();
    let (server, channel) = spawn_agent(state);
    let session_id = tokio::time::timeout(
        Duration::from_secs(5),
        ClientRole
            .builder()
            .name("rename-client")
            .connect_with(channel, {
                let root = root.clone();
                async move |cx| {
                    let initialized = cx
                        .send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    assert_eq!(
                        initialized.meta.as_ref().unwrap()["arabica.session"],
                        serde_json::json!({
                            "schemaVersion":1,
                            "rename":"_arabica/session/rename",
                            "maxTitleLength":200,
                        })
                    );
                    let session = cx
                        .send_request(AcpNewSessionRequest::new(root.clone()))
                        .block_task()
                        .await?;
                    let other = cx
                        .send_request(AcpNewSessionRequest::new(root))
                        .block_task()
                        .await?;
                    let entry = retained.entry(&session.session_id).unwrap();
                    let workspace_id = crate::host::workspace_id_for(&entry.cwd);
                    let before = retained
                        .session_store
                        .read(&workspace_id, &entry.arabica_session_id)
                        .unwrap();
                    let guard = entry.manager.lock().await;
                    let response = cx
                        .send_request(session_metadata::RenameSessionRequest {
                            session_id: session.session_id.clone(),
                            title: "  A useful title  ".to_owned(),
                        })
                        .block_task()
                        .await?;
                    assert_eq!(response.session_id, session.session_id);
                    assert_eq!(response.title, "A useful title");
                    let after = retained
                        .session_store
                        .read(&workspace_id, &entry.arabica_session_id)
                        .unwrap();
                    assert_eq!(after.events, before.events);
                    let mut expected = before.header;
                    expected.title = Some(response.title);
                    assert_eq!(
                        serde_json::to_value(after.header).unwrap(),
                        serde_json::to_value(expected).unwrap()
                    );
                    let listings = cx
                        .send_request(AcpListSessionsRequest::new())
                        .block_task()
                        .await?;
                    assert_eq!(
                        listings
                            .sessions
                            .iter()
                            .find(|item| item.session_id == other.session_id)
                            .unwrap()
                            .title,
                        None
                    );
                    for (session_id, title) in [
                        (session.session_id.clone(), "   "),
                        (AcpSessionId::new("../invalid"), "Title"),
                        (AcpSessionId::new("unknown"), "Title"),
                    ] {
                        assert!(
                            cx.send_request(session_metadata::RenameSessionRequest {
                                session_id,
                                title: title.to_owned(),
                            })
                            .block_task()
                            .await
                            .is_err()
                        );
                    }
                    drop(guard);
                    drop(entry);
                    cx.send_request(AcpCloseSessionRequest::new(session.session_id.clone()))
                        .block_task()
                        .await?;
                    Ok(session.session_id)
                }
            }),
    )
    .await
    .expect("rename must not wait for the session manager")
    .expect("rename round trip succeeds");
    server.await.unwrap().unwrap();

    let factory: Arc<ModelFactory> = Arc::new(|| panic!("renaming must not construct a model"));
    let state = AcpState::new(factory, LocalRunnerPolicy::coding(), home.clone());
    let retained = state.clone();
    let (server, channel) = spawn_agent(state);
    ClientRole
        .builder()
        .name("historical-rename-client")
        .connect_with(channel, async move |cx| {
            cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            assert!(retained.entry(&session_id).is_none());
            let before = retained.session_store.list(None).unwrap();
            let listing = before
                .iter()
                .find(|listing| listing.header.id.to_string() == session_id.to_string())
                .unwrap();
            let events = retained
                .session_store
                .read(&listing.header.workspace_id, &listing.header.id)
                .unwrap()
                .events;
            let response = cx
                .send_request(session_metadata::RenameSessionRequest {
                    session_id: session_id.clone(),
                    title: "Historical title".to_owned(),
                })
                .block_task()
                .await?;
            assert_eq!(response.title, "Historical title");
            assert!(retained.entry(&session_id).is_none());
            let after = retained.session_store.list(None).unwrap();
            let renamed = after
                .iter()
                .find(|item| item.header.id == listing.header.id)
                .unwrap();
            assert_eq!(renamed.header.title.as_deref(), Some("Historical title"));
            assert!(renamed.updated_at_ms >= listing.updated_at_ms);
            assert_eq!(
                retained
                    .session_store
                    .read(&listing.header.workspace_id, &listing.header.id)
                    .unwrap()
                    .events,
                events
            );
            Ok(())
        })
        .await
        .expect("historical rename round trip succeeds");
    server.await.unwrap().unwrap();
    let listing = SqliteSessionStore::list_sessions(&home, None)
        .unwrap()
        .into_iter()
        .find(|listing| listing.header.title.as_deref() == Some("Historical title"))
        .unwrap();
    assert_eq!(listing.header.cwd, root.display().to_string());
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(home).ok();
}

#[tokio::test]
async fn rename_respects_other_connections_writer_ownership() {
    let root = temp_root("rename-ownership");
    let home = temp_root("rename-ownership-home");
    let owner = scripted_state(vec![], LocalRunnerPolicy::coding(), &home);
    let session = owner
        .new_session(AcpNewSessionRequest::new(root.clone()), None)
        .await
        .unwrap();
    let other = scripted_state(vec![], LocalRunnerPolicy::coding(), &home);
    let request = session_metadata::RenameSessionRequest {
        session_id: session.session_id.clone(),
        title: "Changed elsewhere".to_owned(),
    };
    assert!(session_metadata::rename(&other, request.clone()).is_err());
    assert_eq!(
        owner.session_store.list(None).unwrap()[0].header.title,
        None
    );
    owner
        .close_session(AcpCloseSessionRequest::new(session.session_id))
        .await
        .unwrap();
    assert!(session_metadata::rename(&other, request).is_ok());
    drop(owner);
    drop(other);
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(home).ok();
}

#[test]
fn rename_rejects_ambiguous_historical_ids_without_mutating_either_session() {
    let root = temp_root("rename-ambiguous");
    let home = temp_root("rename-ambiguous-home");
    let state = scripted_state(vec![], LocalRunnerPolicy::coding(), &home);
    let session_id = StructureSessionId::new("duplicate-id");
    for id in ["workspace-a", "workspace-b"] {
        state
            .session_store
            .create(NewSession {
                session_id: &session_id,
                workspace_id: &arabica_protocol::WorkspaceId::new(id),
                cwd: &root,
                profile: None,
                instructions_sha256: None,
            })
            .unwrap();
    }
    assert!(
        session_metadata::rename(
            &state,
            session_metadata::RenameSessionRequest {
                session_id: AcpSessionId::new("duplicate-id"),
                title: "Wrong target".to_owned(),
            },
        )
        .is_err()
    );
    let listings = state.session_store.list(None).unwrap();
    assert_eq!(listings.len(), 2);
    assert!(
        listings
            .iter()
            .all(|listing| listing.header.title.is_none())
    );
    drop(state);
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(home).ok();
}

#[tokio::test]
async fn a_plain_text_prompt_ends_the_turn_and_streams_the_message() {
    let root = temp_root("plain-text");
    let arabica_home = temp_root("plain-text-home");
    let state = scripted_state(
        vec![text_result("hello from structure")],
        LocalRunnerPolicy::coding(),
        &arabica_home,
    );
    let (server, client_channel) = spawn_agent(state);
    let updates: Arc<StdMutex<Vec<SessionUpdate>>> = Arc::new(StdMutex::new(Vec::new()));

    let outcome = tokio::time::timeout(Duration::from_secs(10), {
        let updates = updates.clone();
        let root = root.clone();
        ClientRole
            .builder()
            .name("test-client")
            .on_receive_notification(
                {
                    let updates = updates.clone();
                    async move |notification: SessionNotification, _connection| {
                        updates
                            .lock()
                            .expect("updates lock poisoned")
                            .push(notification.update);
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_channel, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let new_session = cx
                    .send_request(AcpNewSessionRequest::new(root))
                    .block_task()
                    .await?;
                let prompt = cx
                    .send_request(AcpPromptRequest::new(
                        new_session.session_id,
                        vec![AcpContentBlock::from("say hello")],
                    ))
                    .block_task()
                    .await?;
                Ok(prompt.stop_reason)
            })
    })
    .await
    .expect("client round trip did not time out")
    .expect("client round trip succeeded");

    assert_eq!(outcome, StopReason::EndTurn);
    assert!(
        updates
            .lock()
            .expect("updates lock poisoned")
            .iter()
            .any(|update| matches!(update, SessionUpdate::AgentMessageChunk(_))),
        "expected a live agent_message_chunk update, got {:?}",
        updates.lock().expect("updates lock poisoned")
    );

    server
        .await
        .expect("server task did not panic")
        .expect("server run completed cleanly");
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn a_prompt_turn_persists_its_session_to_disk() {
    let root = temp_root("persist");
    let arabica_home = temp_root("persist-home");
    let state = scripted_state(
        vec![text_result("hello from structure")],
        LocalRunnerPolicy::coding(),
        &arabica_home,
    );
    let (server, client_channel) = spawn_agent(state);

    let session_id = tokio::time::timeout(Duration::from_secs(10), {
        let root = root.clone();
        ClientRole
            .builder()
            .name("test-client")
            .connect_with(client_channel, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let new_session = cx
                    .send_request(AcpNewSessionRequest::new(root))
                    .block_task()
                    .await?;
                cx.send_request(AcpPromptRequest::new(
                    new_session.session_id.clone(),
                    vec![AcpContentBlock::from("say hello")],
                ))
                .block_task()
                .await?;
                Ok(new_session.session_id)
            })
    })
    .await
    .expect("client round trip did not time out")
    .expect("client round trip succeeded");

    server
        .await
        .expect("server task did not panic")
        .expect("server run completed cleanly");

    // The ACP session id is exactly the stringified Arabica session
    // id (`AcpState::new_session`), so this round-trips it back rather
    // than re-deriving anything the store itself would not have used.
    let workspace_id = crate::host::workspace_id_for(&root);
    let stored = SqliteSessionStore::read_session(
        &arabica_home,
        &workspace_id,
        &arabica_protocol::SessionId::new(session_id.to_string()),
    )
    .expect("the session persisted by the live observer is readable back");
    assert_eq!(stored.header.id.to_string(), session_id.to_string());
    assert!(
        matches!(
            stored.events.first().map(|envelope| &envelope.event),
            Some(arabica_protocol::Event::SessionCreated { .. })
        ),
        "the first persisted event must be session.created, got {:?}",
        stored.events.first()
    );
    assert!(
        stored.events.len() > 1,
        "the prompt turn must have appended events beyond session.created, got {:?}",
        stored.events
    );

    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

fn chunk_text(update: &SessionUpdate) -> Option<&str> {
    let SessionUpdate::AgentMessageChunk(chunk) = update else {
        return None;
    };
    let AcpContentBlock::Text(text) = &chunk.content else {
        return None;
    };
    Some(&text.text)
}

#[tokio::test]
async fn session_load_replays_history_then_accepts_a_new_prompt() {
    let root = temp_root("load");
    let arabica_home = temp_root("load-home");

    // Connection 1: create a session and send one prompt, then let the
    // connection end -- simulating the editor (or the agent process)
    // disconnecting. Nothing here ever calls session/load.
    let state1 = scripted_state(
        vec![text_result("hello from turn one")],
        LocalRunnerPolicy::coding(),
        &arabica_home,
    );
    let (server1, client_channel1) = spawn_agent(state1);
    let session_id = tokio::time::timeout(Duration::from_secs(10), {
        let root = root.clone();
        ClientRole
            .builder()
            .name("test-client-1")
            .connect_with(client_channel1, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let new_session = cx
                    .send_request(AcpNewSessionRequest::new(root))
                    .block_task()
                    .await?;
                cx.send_request(AcpPromptRequest::new(
                    new_session.session_id.clone(),
                    vec![AcpContentBlock::from("say hello")],
                ))
                .block_task()
                .await?;
                Ok(new_session.session_id)
            })
    })
    .await
    .expect("first client round trip did not time out")
    .expect("first client round trip succeeded");

    server1
        .await
        .expect("server task did not panic")
        .expect("first connection's server run completed cleanly");

    // Connection 2: a brand new AcpState -- its `sessions` map starts
    // empty, with no entry for this session at all, the same as a fresh
    // `arabica acp` process would have -- pointed at the SAME
    // arabica_home. session/load must find the session on disk,
    // replay its history as session/update notifications, then accept a
    // new prompt on the session it just restored.
    let state2 = scripted_state(
        vec![text_result("hello again after loading")],
        LocalRunnerPolicy::coding(),
        &arabica_home,
    );
    let (server2, client_channel2) = spawn_agent(state2);
    let updates: Arc<StdMutex<Vec<SessionUpdate>>> = Arc::new(StdMutex::new(Vec::new()));

    let second_stop_reason = tokio::time::timeout(Duration::from_secs(10), {
        let updates = updates.clone();
        let root = root.clone();
        let session_id = session_id.clone();
        ClientRole
            .builder()
            .name("test-client-2")
            .on_receive_notification(
                {
                    let updates = updates.clone();
                    async move |notification: SessionNotification, _connection| {
                        updates
                            .lock()
                            .expect("updates lock poisoned")
                            .push(notification.update);
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_channel2, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(AcpLoadSessionRequest::new(session_id.clone(), root))
                    .block_task()
                    .await?;
                {
                    let seen = updates.lock().expect("updates lock poisoned");
                    let messages: Vec<_> = seen
                        .iter()
                        .filter_map(|update| {
                            let (role, chunk) = match update {
                                SessionUpdate::UserMessageChunk(chunk) => ("user", chunk),
                                SessionUpdate::AgentMessageChunk(chunk) => ("assistant", chunk),
                                _ => return None,
                            };
                            let AcpContentBlock::Text(text) = &chunk.content else {
                                return None;
                            };
                            Some((role, text.text.as_str()))
                        })
                        .collect();
                    assert_eq!(
                        messages,
                        vec![("user", "say hello"), ("assistant", "hello from turn one")],
                        "session/load must replay both sides in order before responding"
                    );
                }
                let prompt = cx
                    .send_request(AcpPromptRequest::new(
                        session_id,
                        vec![AcpContentBlock::from("what did you say before?")],
                    ))
                    .block_task()
                    .await?;
                Ok(prompt.stop_reason)
            })
    })
    .await
    .expect("second client round trip did not time out")
    .expect("second client round trip succeeded");

    assert_eq!(second_stop_reason, StopReason::EndTurn);
    {
        let seen = updates.lock().expect("updates lock poisoned");
        assert!(
            seen.iter()
                .any(|update| chunk_text(update) == Some("hello from turn one")),
            "session/load must replay the first turn's message as a session/update \
             before responding, got {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|update| chunk_text(update) == Some("hello again after loading")),
            "the post-load prompt must also stream live, got {seen:?}"
        );
    }

    server2
        .await
        .expect("server task did not panic")
        .expect("second connection's server run completed cleanly");

    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn session_resume_does_not_replay_history_but_does_accept_a_new_prompt() {
    let root = temp_root("resume");
    let arabica_home = temp_root("resume-home");

    // Connection 1: same as session/load's own test -- create a
    // session, send one prompt, let the connection end.
    let state1 = scripted_state(
        vec![text_result("hello from turn one")],
        LocalRunnerPolicy::coding(),
        &arabica_home,
    );
    let (server1, client_channel1) = spawn_agent(state1);
    let session_id = tokio::time::timeout(Duration::from_secs(10), {
        let root = root.clone();
        ClientRole
            .builder()
            .name("test-client-1")
            .connect_with(client_channel1, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let new_session = cx
                    .send_request(AcpNewSessionRequest::new(root))
                    .block_task()
                    .await?;
                cx.send_request(AcpPromptRequest::new(
                    new_session.session_id.clone(),
                    vec![AcpContentBlock::from("say hello")],
                ))
                .block_task()
                .await?;
                Ok(new_session.session_id)
            })
    })
    .await
    .expect("first client round trip did not time out")
    .expect("first client round trip succeeded");

    server1
        .await
        .expect("server task did not panic")
        .expect("first connection's server run completed cleanly");

    // Connection 2: an independent AcpState (same reasoning as
    // session/load's test -- avoids the first connection's still-locked
    // SqliteSessionStore causing spurious lock contention) resumes the
    // session and sends a new prompt. Unlike session/load, no
    // session/update notifications should arrive before the prompt: the
    // whole point of session/resume is skipping that replay.
    let state2 = scripted_state(
        vec![text_result("hello again after resuming")],
        LocalRunnerPolicy::coding(),
        &arabica_home,
    );
    let (server2, client_channel2) = spawn_agent(state2);
    let updates: Arc<StdMutex<Vec<SessionUpdate>>> = Arc::new(StdMutex::new(Vec::new()));

    let second_stop_reason = tokio::time::timeout(Duration::from_secs(10), {
        let updates = updates.clone();
        let root = root.clone();
        let session_id = session_id.clone();
        ClientRole
            .builder()
            .name("test-client-2")
            .on_receive_notification(
                {
                    let updates = updates.clone();
                    async move |notification: SessionNotification, _connection| {
                        updates
                            .lock()
                            .expect("updates lock poisoned")
                            .push(notification.update);
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_channel2, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(AcpResumeSessionRequest::new(session_id.clone(), root))
                    .block_task()
                    .await?;
                let prompt = cx
                    .send_request(AcpPromptRequest::new(
                        session_id,
                        vec![AcpContentBlock::from("what did you say before?")],
                    ))
                    .block_task()
                    .await?;
                Ok(prompt.stop_reason)
            })
    })
    .await
    .expect("second client round trip did not time out")
    .expect("second client round trip succeeded");

    assert_eq!(second_stop_reason, StopReason::EndTurn);
    {
        let seen = updates.lock().expect("updates lock poisoned");
        assert!(
            !seen
                .iter()
                .any(|update| chunk_text(update) == Some("hello from turn one")),
            "session/resume must NOT replay the first turn's message, got {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|update| chunk_text(update) == Some("hello again after resuming")),
            "the post-resume prompt must still stream live, got {seen:?}"
        );
    }

    server2
        .await
        .expect("server task did not panic")
        .expect("second connection's server run completed cleanly");

    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn session_close_suspends_and_forgets_the_session_in_this_connection() {
    let root = temp_root("close");
    let arabica_home = temp_root("close-home");
    let model_factory: Arc<ModelFactory> = Arc::new(|| {
        Ok(HostModel::Scripted(ScriptedModel::new([text_result(
            "hello after reopening",
        )])))
    });
    let state = AcpState::new(
        model_factory,
        LocalRunnerPolicy::coding(),
        arabica_home.clone(),
    );
    let (server, client_channel) = spawn_agent(state);

    let (session_id, prompt_after_close_was_rejected, loaded_stop, resumed_stop) =
        tokio::time::timeout(Duration::from_secs(10), {
            let root = root.clone();
            ClientRole
                .builder()
                .name("test-client")
                .connect_with(client_channel, async move |cx| {
                    cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let new_session = cx
                        .send_request(AcpNewSessionRequest::new(root.clone()))
                        .block_task()
                        .await?;
                    cx.send_request(AcpPromptRequest::new(
                        new_session.session_id.clone(),
                        vec![AcpContentBlock::from("say hello")],
                    ))
                    .block_task()
                    .await?;
                    cx.send_request(AcpCloseSessionRequest::new(new_session.session_id.clone()))
                        .block_task()
                        .await?;
                    // The session's own state (now Suspended) rejects a
                    // further message on its own -- state validation is
                    // a second, independent layer that would catch this
                    // even if close_session's own map bookkeeping had a
                    // bug, so this alone cannot prove that bookkeeping
                    // is correct.
                    let prompt_rejected = cx
                        .send_request(AcpPromptRequest::new(
                            new_session.session_id.clone(),
                            vec![AcpContentBlock::from("are you still there?")],
                        ))
                        .block_task()
                        .await
                        .is_err();
                    // This probe is the one that actually depends on
                    // close_session removing its own SessionEntry: a
                    // stale entry would keep its Arc<dyn SessionWriter>
                    // (and the exclusive flock that comes with it) alive
                    // forever, so session/load's own
                    // SqliteSessionStore::open_existing for the SAME
                    // session id would fail on lock contention with that
                    // never-released handle. Success here means no
                    // stale entry survived close.
                    cx.send_request(AcpLoadSessionRequest::new(
                        new_session.session_id.clone(),
                        root.clone(),
                    ))
                    .block_task()
                    .await?;
                    let loaded_stop = cx
                        .send_request(AcpPromptRequest::new(
                            new_session.session_id.clone(),
                            vec![AcpContentBlock::from("after load")],
                        ))
                        .block_task()
                        .await?
                        .stop_reason;
                    cx.send_request(AcpCloseSessionRequest::new(new_session.session_id.clone()))
                        .block_task()
                        .await?;
                    cx.send_request(AcpResumeSessionRequest::new(
                        new_session.session_id.clone(),
                        root,
                    ))
                    .block_task()
                    .await?;
                    let resumed_stop = cx
                        .send_request(AcpPromptRequest::new(
                            new_session.session_id.clone(),
                            vec![AcpContentBlock::from("after resume")],
                        ))
                        .block_task()
                        .await?
                        .stop_reason;
                    Ok((
                        new_session.session_id,
                        prompt_rejected,
                        loaded_stop,
                        resumed_stop,
                    ))
                })
        })
        .await
        .expect("client round trip did not time out")
        .expect("client round trip succeeded");

    assert!(
        prompt_after_close_was_rejected,
        "a session/prompt for a session already closed in this connection must be rejected"
    );
    assert_eq!(loaded_stop, StopReason::EndTurn);
    assert_eq!(resumed_stop, StopReason::EndTurn);

    server
        .await
        .expect("server task did not panic")
        .expect("server run completed cleanly");

    let workspace_id = crate::host::workspace_id_for(&root);
    let stored = SqliteSessionStore::read_session(
        &arabica_home,
        &workspace_id,
        &arabica_protocol::SessionId::new(session_id.to_string()),
    )
    .expect("the session file is still readable after close");
    assert!(
        stored
            .events
            .iter()
            .any(|envelope| matches!(envelope.event, arabica_protocol::Event::SessionSuspended)),
        "session/close must persist session.suspend, not session.close (a terminal \
         state session/load or session/resume could never reopen), got {:?}",
        stored.events
    );
    assert_eq!(
        stored
            .events
            .iter()
            .filter(|envelope| matches!(envelope.event, arabica_protocol::Event::SessionResumed))
            .count(),
        2,
        "both ACP load and resume must activate a suspended session"
    );

    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn session_list_scopes_by_cwd_and_lists_across_workspaces_without_it() {
    let root_a = temp_root("list-a");
    let root_b = temp_root("list-b");
    let arabica_home = temp_root("list-home");

    // Two independent connections, sharing one arabica_home, each
    // create one session in a different workspace -- session/new never
    // dispatches MessageSend, so an empty scripted-results queue is
    // enough; no prompt is needed to produce a session worth listing.
    for root in [&root_a, &root_b] {
        let state = scripted_state(vec![], LocalRunnerPolicy::coding(), &arabica_home);
        let (server, client_channel) = spawn_agent(state);
        let root = root.clone();
        tokio::time::timeout(
            Duration::from_secs(10),
            ClientRole
                .builder()
                .name("test-client-create")
                .connect_with(client_channel, async move |cx| {
                    cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    cx.send_request(AcpNewSessionRequest::new(root))
                        .block_task()
                        .await?;
                    Ok(())
                }),
        )
        .await
        .expect("create round trip did not time out")
        .expect("create round trip succeeded");
        server
            .await
            .expect("server task did not panic")
            .expect("create connection's server run completed cleanly");
    }

    for listing in SqliteSessionStore::list_sessions(&arabica_home, None).unwrap() {
        SqliteSessionStore::open_existing(&listing.path)
            .unwrap()
            .set_title("Persisted title")
            .unwrap();
    }

    // A third, independent connection does the listing.
    let state = scripted_state(vec![], LocalRunnerPolicy::coding(), &arabica_home);
    let (server, client_channel) = spawn_agent(state);
    let (scoped, all) = tokio::time::timeout(Duration::from_secs(10), {
        let root_a = root_a.clone();
        ClientRole.builder().name("test-client-list").connect_with(
            client_channel,
            async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let scoped = cx
                    .send_request(AcpListSessionsRequest::new().cwd(Some(root_a)))
                    .block_task()
                    .await?;
                let all = cx
                    .send_request(AcpListSessionsRequest::new())
                    .block_task()
                    .await?;
                Ok((scoped, all))
            },
        )
    })
    .await
    .expect("list round trip did not time out")
    .expect("list round trip succeeded");

    server
        .await
        .expect("server task did not panic")
        .expect("list connection's server run completed cleanly");

    assert_eq!(
        scoped.sessions.len(),
        1,
        "a cwd-scoped session/list must return exactly the one session in that \
         workspace, got {:?}",
        scoped.sessions
    );
    assert_eq!(scoped.sessions[0].cwd, root_a);
    assert_eq!(scoped.sessions[0].title.as_deref(), Some("Persisted title"));
    assert!(
        scoped.sessions[0].updated_at.is_some(),
        "a session with a real file on disk must report updated_at"
    );
    assert_eq!(
        all.sessions.len(),
        2,
        "an unscoped session/list must return sessions from every workspace, got {:?}",
        all.sessions
    );

    std::fs::remove_dir_all(root_a).ok();
    std::fs::remove_dir_all(root_b).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}

#[tokio::test]
async fn a_shell_call_is_gated_approved_executed_and_reported_before_the_turn_ends() {
    let root = temp_root("shell-allow");
    let arabica_home = temp_root("shell-allow-home");
    let state = scripted_state(
        vec![
            tool_call_result("shell", serde_json::json!({"command": "true"})),
            text_result("done"),
        ],
        acp_tool_policy(),
        &arabica_home,
    );
    let (server, client_channel) = spawn_agent(state);
    let updates: Arc<StdMutex<Vec<SessionUpdate>>> = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let outcome = tokio::time::timeout(Duration::from_secs(10), {
        let updates = updates.clone();
        let asked = asked.clone();
        let root = root.clone();
        ClientRole
            .builder()
            .name("test-client")
            .on_receive_notification(
                {
                    let updates = updates.clone();
                    async move |notification: SessionNotification, _connection| {
                        updates
                            .lock()
                            .expect("updates lock poisoned")
                            .push(notification.update);
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest,
                            responder: Responder<RequestPermissionResponse>,
                            _connection| {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let allow_once = request
                        .options
                        .iter()
                        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
                        .expect("the agent must offer an allow-once option")
                        .option_id
                        .clone();
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            allow_once,
                        )),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_channel, async move |cx| {
                cx.send_request(AcpInitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let new_session = cx
                    .send_request(AcpNewSessionRequest::new(root))
                    .block_task()
                    .await?;
                let prompt = cx
                    .send_request(AcpPromptRequest::new(
                        new_session.session_id,
                        vec![AcpContentBlock::from("run something")],
                    ))
                    .block_task()
                    .await?;
                Ok(prompt.stop_reason)
            })
    })
    .await
    .expect("client round trip did not time out")
    .expect("client round trip succeeded");

    assert_eq!(outcome, StopReason::EndTurn);
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the agent must actually gate shell through session/request_permission, not just report success"
    );
    {
        // Scoped so the guard is dropped well before `server.await`
        // below: holding a `std::sync::MutexGuard` across an await point
        // is a bug even when nothing else can ever lock it, since it
        // would poison the lock on a panic mid-await.
        let seen = updates.lock().expect("updates lock poisoned");
        assert!(
            seen.iter()
                .any(|update| matches!(update, SessionUpdate::ToolCall(_))),
            "expected a tool_call announcement, got {seen:?}"
        );
        assert!(
            seen.iter().any(|update| matches!(
                update,
                SessionUpdate::ToolCallUpdate(u) if u.fields.status == Some(ToolCallStatus::Completed)
            )),
            "expected the shell call to be reported completed, got {seen:?}"
        );
    }

    server
        .await
        .expect("server task did not panic")
        .expect("server run completed cleanly");
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(arabica_home).ok();
}
