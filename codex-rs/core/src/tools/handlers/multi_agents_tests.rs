use super::*;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::ThreadStoreBuilder;
use crate::agent::child_config::apply_spawn_agent_service_tier;
use crate::agent::child_config::build_agent_resume_config;
use crate::agent::child_config::build_agent_spawn_config;
use crate::agent::types::ContextReductionOutcome;
use crate::agent::types::ContextReductionRecord;
use crate::config::AgentRoleConfig;
use crate::config::DEFAULT_AGENT_MAX_DEPTH;
use crate::config::PermissionProfileSnapshot;
use crate::environment_selection::EnvironmentAttachment;
use crate::environment_selection::EnvironmentConfigOrigin;
use crate::environment_selection::TurnEnvironmentState;
use crate::function_tool::FunctionCallError;
use crate::init_state_db;
use crate::local_agent_graph_store_from_state_db;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_auth_config_home_and_rx;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::tests::update_selected_settings_for_test;
use crate::session::tests::update_turn_settings_for_test;
use crate::session::turn_context::TurnContext;
use crate::session_prefix::format_inter_agent_completion_message;
use crate::tools::context::ToolOutput;
use crate::tools::handlers::multi_agents_v2::CloseAgentsHandler as CloseAgentsHandlerV2;
use crate::tools::handlers::multi_agents_v2::FollowupTaskHandler as FollowupTaskHandlerV2;
use crate::tools::handlers::multi_agents_v2::InterruptAgentHandler;
use crate::tools::handlers::multi_agents_v2::ListAgentsHandler as ListAgentsHandlerV2;
use crate::tools::handlers::multi_agents_v2::SendMessageHandler as SendMessageHandlerV2;
use crate::tools::handlers::multi_agents_v2::SpawnAgentHandler as SpawnAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::WaitAgentHandler as WaitAgentHandlerV2;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_code_mode::CodeModeToolResult;
use codex_extension_api::empty_extension_registry;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::RolloutItem;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::built_in_model_providers;
use codex_models_manager::manager::ModelCatalogSettings;
use codex_models_manager::manager::StaticModelsManager;
use codex_otel::MULTI_AGENT_SPAWN_FAILURE_METRIC;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileSystemAccessMode;
use codex_protocol::protocol::FileSystemPath;
use codex_protocol::protocol::FileSystemSandboxEntry;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::user_input::UserInput;
use codex_state::DirectionalThreadSpawnEdgeStatus;
use codex_user_input::ResolvedUserInput;
use codex_utils_path_uri::PathUri;
use core_test_support::TempDirExt;
use core_test_support::test_codex::run_test_with_large_stack;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

fn set_agent_control(
    session: &mut crate::session::session::Session,
    control: crate::agent::LocalAgentControl,
) {
    session.services.local_agent_runtime = control.runtime.clone();
    session.services.agent_control = Arc::new(control);
}

fn bind_session_to_thread(session: &mut Session, thread: &crate::CodexThread) {
    session.services.local_agent_runtime = thread.session.services.local_agent_runtime.clone();
    session.services.agent_control = Arc::clone(&thread.session.services.agent_control);
    session.thread_id = thread.session.thread_id;
}

fn invocation(
    session: Arc<crate::session::session::Session>,
    turn: Arc<TurnContext>,
    tool_name: &str,
    payload: ToolPayload,
) -> ToolInvocation {
    let step_context = StepContext::for_test(Arc::clone(&turn));
    ToolInvocation {
        session,
        step_context,
        cancellation_token: CancellationToken::new(),
        tracker: Arc::new(Mutex::new(TurnDiffTracker::default())),
        call_id: "call-1".into(),
        tool_name: codex_tools::ToolName::plain(tool_name),
        source: crate::tools::context::ToolCallSource::Direct,
        payload,
        native_call: None,
        environments: Default::default(),
    }
}

fn function_payload(args: serde_json::Value) -> ToolPayload {
    ToolPayload::Function {
        arguments: args.to_string(),
    }
}

fn parse_agent_id(id: &str) -> ThreadId {
    ThreadId::from_string(id).expect("agent id should be valid")
}

async fn wait_for_recorded_user_input(thread: &crate::CodexThread, expected: &[UserInput]) {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = thread
                .next_event()
                .await
                .expect("event stream should stay open");
            if let EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::UserMessage(item),
                ..
            }) = event.msg
            {
                assert_eq!(item.content, expected);
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for recorded user input");
}

fn thread_manager() -> ThreadManager {
    ThreadManager::with_models_provider_for_tests(
        CodexAuth::from_api_key("dummy"),
        built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone(),
    )
}

async fn install_role_with_model_override(turn: &mut TurnContext) -> String {
    let role_name = "fork-context-role".to_string();
    tokio::fs::create_dir_all(&turn.config.codex_home)
        .await
        .expect("codex home should be created");
    let role_config_path = turn
        .config
        .codex_home
        .as_path()
        .join("fork-context-role.toml");
    tokio::fs::write(
        &role_config_path,
        r#"model = "gpt-5-role-override"
model_reasoning_effort = "minimal"
"#,
    )
    .await
    .expect("role config should be written");

    let mut config = (*turn.config).clone();
    config.agent_roles.insert(
        role_name.clone(),
        AgentRoleConfig {
            description: Some("Role with model overrides".to_string()),
            config_file: Some(role_config_path),
            nickname_candidates: None,
            lifetime: None,
            cwd: None,
        },
    );
    turn.config = Arc::new(config);

    role_name
}

fn set_turn_config(turn: &mut TurnContext, config: crate::config::Config) {
    let mut config = config;
    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
    turn.multi_agent_version = config.multi_agent_version_from_features();
    turn.config = Arc::new(config);
}

fn expect_text_output<T>(output: T) -> (String, Option<bool>)
where
    T: ToolOutput,
{
    let response = output.to_response_item(
        "call-1",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );
    match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => {
            let content = match output.body {
                FunctionCallOutputBody::Text(text) => text,
                FunctionCallOutputBody::ContentItems(items) => {
                    codex_protocol::models::function_call_output_content_items_to_text(&items)
                        .unwrap_or_default()
                }
            };
            (content, output.success)
        }
        other => panic!("expected function output, got {other:?}"),
    }
}

#[derive(Debug, Deserialize)]
struct ListAgentsResult {
    agents: Vec<ListedAgentResult>,
}

#[derive(Debug, Deserialize)]
struct ListedAgentResult {
    agent_name: String,
    agent_status: serde_json::Value,
    context: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct InterruptAgentResult {
    previous_status: AgentStatus,
}

#[tokio::test]
async fn handler_rejects_non_function_payloads() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        ToolPayload::Custom {
            input: "hello".to_string(),
        },
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("payload should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "collab handler received unsupported payload".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_rejects_empty_message() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "   "})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("empty message should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("Empty message can't be sent to an agent".to_string())
    );
}

#[tokio::test]
async fn spawn_agent_rejects_local_attachments_with_multiple_selected_environments() {
    let (session, mut turn) = make_session_and_context().await;
    let environments = &mut turn.initial_environments.environments;
    let mut selection = environments[0].selection().clone();
    selection.environment_id = "other".to_string();
    environments.push(TurnEnvironmentState::Failed {
        selection,
        required_skills: Vec::new(),
        error: "offline".to_string(),
    });
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"items": [{"type": "local_audio", "path": "clip.wav"}]})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("ambiguous attachment should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Local attachments require exactly one selected environment.".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_rejects_when_message_and_items_are_both_set() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "hello",
            "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
        })),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("message+items should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Provide either message or items, but not both".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_limit_failure_emits_bounded_metric() {
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-core",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .expect("create in-memory metrics client");
    let (mut session, mut turn) = make_session_and_context().await;
    turn.session_telemetry = turn.session_telemetry.clone().with_metrics(metrics.clone());
    let mut config = (*turn.config).clone();
    // The V1 handler's registry limit is under test, not the fork's MultiAgentV2 default.
    config
        .features
        .disable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.agent_max_threads = Some(0);
    config.apps_mcp_product_sku = Some("codex".to_string());
    turn.config = Arc::new(config);
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());

    let Err(err) = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({"message": "inspect this repo"})),
        ))
        .await
    else {
        panic!("spawn_agent should respect the thread limit");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "collab spawn failed: agent thread limit reached".to_string()
        )
    );

    let snapshot = metrics.snapshot().expect("snapshot spawn metrics");
    let failure_metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == MULTI_AGENT_SPAWN_FAILURE_METRIC)
        .expect("spawn failure metric");
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = failure_metric.data() else {
        panic!("expected spawn failure counter");
    };
    let points = sum.data_points().collect::<Vec<_>>();
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].value(), 1);
    assert_eq!(
        points[0]
            .attributes()
            .map(|attribute| (
                attribute.key.as_str().to_string(),
                attribute.value.as_str().to_string(),
            ))
            .collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            ("detail".to_string(), "registry_capacity".to_string()),
            ("error_kind".to_string(), "agent_limit_reached".to_string()),
            ("fork_mode".to_string(), "none".to_string()),
            ("multi_agent_version".to_string(), "v1".to_string()),
            ("product_sku".to_string(), "codex".to_string()),
            ("reason".to_string(), "limit_reached".to_string()),
        ])
    );
}

#[tokio::test]
async fn spawn_agent_uses_explorer_role_and_preserves_approval_policy() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());
    let mut config = (*turn.config).clone();
    let provider_info =
        built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["ollama"].clone();
    config.model_provider_id = "ollama".to_string();
    config.model_provider = provider_info.clone();
    config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy should be set");
    turn.provider = create_model_provider(provider_info, turn.auth_manager.clone());
    turn.config = Arc::new(config);

    let mut invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "agent_type": "explorer"
        })),
    );
    let settings = Arc::make_mut(
        &mut Arc::get_mut(&mut invocation.step_context)
            .expect("unshared invocation step")
            .settings,
    );
    update_selected_settings_for_test(settings, |selected| {
        selected.request_country = codex_protocol::RequestCountry::UNKNOWN;
    });
    let output = SpawnAgentHandler::default()
        .handle(invocation)
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let agent_id = parse_agent_id(&result.agent_id);
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );
    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(
        snapshot.request_country,
        codex_protocol::RequestCountry::UNKNOWN
    );
    assert_eq!(snapshot.approval_policy, AskForApproval::OnRequest);
    assert_eq!(snapshot.model_provider_id, "ollama");
}

#[tokio::test]
async fn spawn_agent_fork_context_rejects_agent_type_override() {
    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let err = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "agent_type": role_name,
                "fork_context": true
            })),
        ))
        .await
        .err()
        .expect("fork_context should reject agent_type overrides");

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Full-history forked agents inherit the parent agent type; omit agent_type, or spawn without a full-history fork.".to_string(),
        )
    );
}

#[tokio::test]
async fn multi_agent_v2_spawn_fork_turns_all_applies_agent_type_override() {
    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "fork_context_v2",
                "agent_type": role_name,
                "fork_turns": "all"
            })),
        ))
        .await
        .expect("fork_turns=all should apply agent_type overrides");
}

#[tokio::test]
async fn multi_agent_v2_forked_spawn_rejects_provider_switching_role() {
    for fork_turns in ["all", "1"] {
        let (mut session, mut turn) = make_session_and_context().await;
        tokio::fs::create_dir_all(&turn.config.codex_home)
            .await
            .expect("codex home should be created");
        let role_config_path = turn.config.codex_home.as_path().join("local-role.toml");
        tokio::fs::write(&role_config_path, "model_provider = \"ollama\"\n")
            .await
            .expect("role config should be written");
        let mut config = (*turn.config).clone();
        config.agent_roles.insert(
            "local".to_string(),
            AgentRoleConfig {
                description: Some("Runs on another provider".to_string()),
                config_file: Some(role_config_path),
                nickname_candidates: None,
                lifetime: None,
                cwd: None,
            },
        );
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("test config should allow feature update");
        turn.config = Arc::new(config);
        turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(&mut session, manager.agent_control());
        session.thread_id = root.thread_id;

        let err = SpawnAgentHandlerV2::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "task_name": "local_fork",
                    "agent_type": "local",
                    "fork_turns": fork_turns
                })),
            ))
            .await
            .err()
            .expect("forked history should reject a provider-switching role");

        assert_eq!(
            err,
            FunctionCallError::RespondToModel(
                "agent_type 'local' switches model_provider to `ollama` and cannot be used with a forked history; spawn it with fork_turns set to \"none\"".to_string(),
            ),
            "fork_turns={fork_turns}"
        );
    }
}

fn service_tier_test_catalog() -> codex_protocol::openai_models::ModelsResponse {
    let mut catalog = codex_models_manager::bundled_models_response().expect("bundled models");
    let mut model = catalog
        .models
        .iter()
        .find(|model| model.slug == "gpt-5.5")
        .expect("current model")
        .clone();
    model.slug = "test-model-without-fast".to_string();
    model.service_tiers.clear();
    model.additional_speed_tiers.clear();
    model.default_service_tier = None;
    catalog.models.push(model);
    catalog
}

#[tokio::test]
async fn spawn_agent_service_tier_uses_root_preference_when_root_model_cannot_support_it() {
    let (_session, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config.model = Some("test-model-without-fast".to_string());
    config.model_catalog = Some(service_tier_test_catalog());
    config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    assert_eq!(root.thread.config_snapshot().await.service_tier, None);

    config.model = Some("gpt-5.5".to_string());
    apply_spawn_agent_service_tier(
        root.thread.session.as_ref(),
        &mut config,
        /*requested*/ None,
    )
    .await
    .expect("root preference should be resolved against the child model");

    assert_eq!(
        config.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[tokio::test]
async fn spawn_agent_service_tier_inheritance_uses_root_preference_and_child_model() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    {
        let (mut session, turn) = make_session_and_context().await;
        let mut turn = turn
            .with_model("gpt-5.5".to_string(), &session.services.models_manager)
            .await;
        let mut config = (*turn.config).clone();
        config.model_catalog = Some(service_tier_test_catalog());
        config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
        config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
        turn.config = Arc::new(config);
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(
            &mut session,
            root.thread
                .session
                .services
                .local_agent_runtime
                .control(root.thread.session.session_id()),
        );
        session.services.models_manager = Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            service_tier_test_catalog(),
            codex_models_manager::ModelOrigin::ExplicitConfig,
        ));
        session.thread_id = root.thread_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "service_tier": "default"
                })),
            ))
            .await
            .expect("spawn_agent should ignore a tier argument by default");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(
            snapshot.service_tier,
            Some(ServiceTier::Fast.request_value().to_string())
        );
    }

    {
        let (mut session, turn) = make_session_and_context().await;
        let mut turn = turn
            .with_model("gpt-5.5".to_string(), &session.services.models_manager)
            .await;
        let mut config = (*turn.config).clone();
        config.model_catalog = Some(service_tier_test_catalog());
        config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
        config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
        turn.config = Arc::new(config);
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(
            &mut session,
            root.thread
                .session
                .services
                .local_agent_runtime
                .control(root.thread.session.session_id()),
        );
        session.services.models_manager = Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None,
            service_tier_test_catalog(),
            codex_models_manager::ModelOrigin::ExplicitConfig,
        ));
        session.thread_id = root.thread_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "model": "test-model-without-fast"
                })),
            ))
            .await
            .expect("spawn_agent should clear unsupported inherited service tier");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(snapshot.service_tier, None);
    }

    {
        let (mut session, mut turn) = make_session_and_context().await;
        tokio::fs::create_dir_all(&turn.config.codex_home)
            .await
            .expect("codex home should be created");
        let role_config_path = turn
            .config
            .codex_home
            .as_path()
            .join("service-tier-role.toml");
        tokio::fs::write(
            &role_config_path,
            r#"model = "gpt-5.5"
service_tier = "priority"
"#,
        )
        .await
        .expect("role config should be written");

        let role_name = "service-tier-role".to_string();
        let mut config = (*turn.config).clone();
        config.agent_roles.insert(
            role_name.clone(),
            AgentRoleConfig {
                description: Some("Role with a child service tier".to_string()),
                config_file: Some(role_config_path),
                nickname_candidates: None,
                lifetime: None,
                cwd: None,
            },
        );
        config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
        turn.config = Arc::new(config);
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(&mut session, manager.agent_control());
        session.thread_id = root.thread_id;

        let output = SpawnAgentHandler::default()
            .handle(invocation(
                Arc::new(session),
                Arc::new(turn),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "agent_type": role_name
                })),
            ))
            .await
            .expect("spawn_agent should ignore the child role service tier");
        let (content, _) = expect_text_output(output);
        let result: SpawnAgentResult =
            serde_json::from_str(&content).expect("spawn_agent result should be json");
        let snapshot = manager
            .get_thread(parse_agent_id(&result.agent_id))
            .await
            .expect("spawned agent thread should exist")
            .config_snapshot()
            .await;

        assert_eq!(snapshot.service_tier, None);
    }
}

#[tokio::test]
async fn spawn_agent_role_service_tier_cannot_override_root_preference() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    let (mut session, turn) = make_session_and_context().await;
    let mut turn = turn
        .with_model("gpt-5.5".to_string(), &session.services.models_manager)
        .await;
    tokio::fs::create_dir_all(&turn.config.codex_home)
        .await
        .expect("codex home should be created");
    let role_config_path = turn.config.codex_home.as_path().join("tiered-role.toml");
    tokio::fs::write(
        &role_config_path,
        r#"model = "gpt-5.5"
service_tier = "turbo"
"#,
    )
    .await
    .expect("role config should be written");

    let role_name = "tiered-role".to_string();
    let mut config = (*turn.config).clone();
    config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
    config.agent_roles.insert(
        role_name.clone(),
        AgentRoleConfig {
            description: Some("Role with an unsupported child tier".to_string()),
            config_file: Some(role_config_path),
            nickname_candidates: None,
            lifetime: None,
            cwd: None,
        },
    );
    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
    turn.config = Arc::new(config);
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "agent_type": role_name
            })),
        ))
        .await
        .expect("spawn_agent should fall back to the supported parent tier");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let snapshot = manager
        .get_thread(parse_agent_id(&result.agent_id))
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(
        snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[tokio::test]
async fn spawn_agent_full_history_fork_inherits_root_service_tier() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
    }

    let (mut session, turn) = make_session_and_context().await;
    let mut turn = turn
        .with_model("gpt-5.5".to_string(), &session.services.models_manager)
        .await;
    let mut config = (*turn.config).clone();
    config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
    turn.config = Arc::new(config);
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;

    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "fork_context": true
            })),
        ))
        .await
        .expect("full-history fork should inherit the root service tier");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let snapshot = manager
        .get_thread(parse_agent_id(&result.agent_id))
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(
        snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_full_history_fork_inherits_root_service_tier() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        task_name: String,
    }

    let (mut session, turn) = make_session_and_context().await;
    let mut turn = turn
        .with_model("gpt-5.5".to_string(), &session.services.models_manager)
        .await;
    let mut config = (*turn.config).clone();
    config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(
        &mut session,
        root.thread
            .session
            .services
            .local_agent_runtime
            .control(root.thread.session.session_id()),
    );
    session.thread_id = root.thread_id;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "fork_with_tier"
            })),
        ))
        .await
        .expect("multi-agent v2 full-history fork should inherit the root service tier");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(
            session.thread_id,
            &turn.session_source,
            result.task_name.as_str(),
        )
        .await
        .expect("spawned task name should resolve");
    let snapshot = manager
        .get_thread(child_thread_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(
        snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_spawn_without_history_allows_agent_type_override() {
    let (mut session, mut turn) = make_session_and_context().await;
    let role_name = install_role_with_model_override(&mut turn).await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;
    let parent_provider_id = turn.config.model_provider_id.clone();

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "fresh_agent",
                "agent_type": role_name,
                "fork_turns": "none"
            })),
        ))
        .await
        .expect("fresh agent should allow agent_type overrides");
    let (content, _) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert_eq!(result["task_name"], "/root/fresh_agent");
    let agent_id = manager
        .captured_ops()
        .into_iter()
        .map(|(thread_id, _)| thread_id)
        .find(|thread_id| *thread_id != root.thread_id)
        .expect("spawned agent should receive an op");
    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    assert_eq!(snapshot.model, "gpt-5-role-override");
    assert_eq!(snapshot.model_provider_id, parent_provider_id);
    assert_eq!(snapshot.reasoning_effort, Some(ReasoningEffort::Minimal));
}

#[tokio::test]
async fn multi_agent_v2_spawn_runs_role_child_in_role_cwd() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    // Tests run from the crate directory, which always has `src`.
    config.agent_roles.insert(
        "src-expert".to_string(),
        AgentRoleConfig {
            description: Some("Works in src".to_string()),
            cwd: Some("src".into()),
            ..Default::default()
        },
    );
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;
    #[allow(deprecated)]
    let parent_cwd = turn.cwd.clone();
    let parent_approval_policy = turn.approval_policy();

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect src",
                "task_name": "src_expert",
                "agent_type": "src-expert"
            })),
        ))
        .await
        .expect("role cwd spawn should succeed");
    let (content, _) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert_eq!(result["task_name"], "/root/src_expert");
    assert!(result.get("warnings").is_none(), "{result}");
    let agent_id = manager
        .captured_ops()
        .into_iter()
        .map(|(thread_id, _)| thread_id)
        .find(|thread_id| *thread_id != root.thread_id)
        .expect("spawned agent should receive an op");
    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;

    let child_cwd = parent_cwd.join("src");
    assert_eq!(snapshot.cwd(), &child_cwd);
    assert!(!snapshot.environment_selections().is_empty());
    for selection in snapshot.environment_selections() {
        assert_eq!(selection.cwd, PathUri::from_abs_path(&child_cwd));
    }
    assert_eq!(snapshot.approval_policy, parent_approval_policy);
}

#[tokio::test]
async fn multi_agent_v2_full_history_fork_ignores_default_role_cwd() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    // A fork without agent_type inherits the parent's type, so the default role does not apply.
    config.agent_roles.insert(
        crate::agent::role::DEFAULT_ROLE_NAME.to_string(),
        AgentRoleConfig {
            description: Some("Default agent.".to_string()),
            cwd: Some("src".into()),
            ..Default::default()
        },
    );
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;
    #[allow(deprecated)]
    let parent_cwd = turn.cwd.clone();

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "continue this work",
                "task_name": "forked",
                "fork_turns": "all"
            })),
        ))
        .await
        .expect("full-history fork should spawn");
    let agent_id = manager
        .captured_ops()
        .into_iter()
        .map(|(thread_id, _)| thread_id)
        .find(|thread_id| *thread_id != root.thread_id)
        .expect("spawned agent should receive an op");
    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(snapshot.cwd(), &parent_cwd);
}

#[tokio::test]
async fn multi_agent_v2_spawn_rejects_missing_role_cwd() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.agent_roles.insert(
        "missing-expert".to_string(),
        AgentRoleConfig {
            description: Some("Works nowhere".to_string()),
            cwd: Some("experts/does-not-exist".into()),
            ..Default::default()
        },
    );
    let mut turn = turn;
    turn.config = Arc::new(config);
    turn.multi_agent_version = codex_protocol::protocol::MultiAgentVersion::V2;

    let Err(err) = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect",
                "task_name": "missing_expert",
                "agent_type": "missing-expert"
            })),
        ))
        .await
    else {
        panic!("missing role cwd should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("expected a model-facing error, got {err:?}");
    };
    assert!(
        message.contains("cwd `experts/does-not-exist` cannot be used"),
        "{message}"
    );
}

#[tokio::test]
async fn spawn_agent_returns_agent_id_without_task_name() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());

    let output = SpawnAgentHandler::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");

    assert!(result["agent_id"].is_string());
    assert!(result.get("task_name").is_none());
    assert!(result.get("nickname").is_some());
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_spawn_requires_task_name() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("missing task_name should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("missing task_name should surface as a model-facing error");
    };
    assert!(message.contains("missing field `task_name`"));
}

#[tokio::test]
async fn multi_agent_v2_spawn_rejects_legacy_items_field() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "items": [{"type": "text", "text": "inspect this repo"}],
            "task_name": "worker"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("legacy items field should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("legacy items field should surface as a model-facing error");
    };
    assert!(message.contains("unknown field `items`"));
}

/// `spawn_agent` keeps upstream's reserved schema, so `lifetime` is unknown under every setting.
#[tokio::test]
async fn multi_agent_v2_spawn_rejects_lifetime_argument() {
    for typed_reports in [false, true] {
        let (mut session, mut turn) = make_session_and_context().await;
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(&mut session, manager.agent_control());
        session.thread_id = root.thread_id;
        let mut config = (*turn.config).clone();
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("test config should allow feature update");
        config.multi_agent_v2.typed_reports = typed_reports;
        set_turn_config(&mut turn, config);

        let invocation = invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker",
                "lifetime": "persistent"
            })),
        );
        let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
            panic!("lifetime should be rejected (typed_reports={typed_reports})");
        };
        let FunctionCallError::RespondToModel(message) = err else {
            panic!("lifetime should surface as a model-facing error");
        };
        assert!(
            message.contains("unknown field `lifetime`"),
            "typed_reports={typed_reports}: {message}"
        );
    }
}

#[tokio::test]
async fn spawn_agent_errors_when_manager_dropped() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "hello"})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("spawn should fail without a manager");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("collab manager unavailable".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_spawn_returns_path_and_send_message_accepts_relative_path() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        task_name: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    // V2 tools and model context must use the controller's tree, even when the
    // caller's local runtime has no registry entries.
    session.services.local_agent_runtime = crate::agent::LocalAgentControl::default().runtime;

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "encrypted-spawn-message",
                "task_name": "test_process"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(spawn_output);
    let spawn_result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn result should parse");
    assert_eq!(spawn_result.task_name, "/root/test_process");
    assert_eq!(spawn_result.nickname, None);

    let child_thread_id = session
        .services
        .agent_control
        .resolve(
            session.thread_id,
            turn.parent_thread_id,
            &turn.session_source,
            "test_process",
        )
        .await
        .expect("relative path should resolve");
    let child_snapshot = manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(
        child_snapshot.session_source.get_agent_path().as_deref(),
        Some("/root/test_process")
    );
    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == child_thread_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == AgentPath::root()
                        && communication.recipient.as_str() == "/root/test_process"
                        && communication.other_recipients.is_empty()
                        && communication.content.is_empty()
                        && communication.encrypted_content.as_deref() == Some("encrypted-spawn-message")
                        && communication.trigger_turn
            )
    }));

    let step_context = StepContext::for_test(Arc::clone(&turn));
    let world_state = session
        .build_world_state_for_step(&step_context, /*new_window*/ true)
        .await
        .expect("world state should build");
    assert_eq!(
        world_state.render_full().0.into_object()["environments"]["subagents"],
        json!(r#"<agent name="/root/test_process" />"#),
    );

    let output = SendMessageHandlerV2
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "send_message",
            function_payload(json!({
                "target": "test_process",
                "message": "encrypted-send-message"
            })),
        ))
        .await
        .expect("send_message should accept v2 path");
    let (acceptance, success) = expect_text_output(output);
    assert_eq!(success, Some(true));
    insta::assert_snapshot!(acceptance, @"Message accepted into the agent's queue. This acceptance does not confirm a new turn started; use followup_task to request work from an idle agent.");

    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == child_thread_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == AgentPath::root()
                        && communication.recipient.as_str() == "/root/test_process"
                        && communication.other_recipients.is_empty()
                        && communication.content.is_empty()
                        && communication.encrypted_content.as_deref() == Some("encrypted-send-message")
                        && !communication.trigger_turn
            )
    }));
}

#[tokio::test]
async fn multi_agent_v2_spawn_rejects_legacy_fork_context() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let err = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker",
                "fork_context": true
            })),
        ))
        .await
        .err()
        .expect("legacy fork_context should be rejected");

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "fork_context is not supported in MultiAgentV2; use fork_turns instead".to_string()
        )
    );
}

#[test_case::test_case("banana"; "invalid string")]
#[test_case::test_case("0"; "zero turns")]
#[tokio::test]
async fn multi_agent_v2_spawn_rejects_invalid_fork_turns_string(fork_turns: &str) {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let err = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker",
                "fork_turns": fork_turns
            })),
        ))
        .await
        .err()
        .expect("invalid fork_turns should be rejected");

    assert_eq!(
        err,
        FunctionCallError::RespondToModel("fork_turns must be `none` or `all`".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_send_message_accepts_root_target_from_child() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    // Typed reports refuse a child's free-form mail to the root; this covers the opt-out path.
    config.multi_agent_v2.typed_reports = false;
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path.clone()),
        agent_nickname: None,
        agent_role: None,
    });

    let output = SendMessageHandlerV2
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "send_message",
            function_payload(json!({
                "target": "/root",
                "message": "encrypted-done"
            })),
        ))
        .await
        .expect("send_message should accept the root agent path");
    let (acceptance, success) = expect_text_output(output);
    assert_eq!(success, Some(true));
    insta::assert_snapshot!(acceptance, @"Message accepted into the root agent's queue. This acceptance does not confirm a new turn started; the root reads queued mail while active or on its next turn.");

    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == root.thread_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == child_path
                        && communication.recipient == AgentPath::root()
                        && communication.other_recipients.is_empty()
                        && communication.content.is_empty()
                        && communication.encrypted_content.as_deref() == Some("encrypted-done")
                        && !communication.trigger_turn
            )
    }));
}

#[tokio::test]
async fn multi_agent_v2_followup_task_rejects_root_target_from_child() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    // Typed reports refuse every message to an ancestor first; this covers the root rule alone.
    config.multi_agent_v2.typed_reports = false;
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path),
        agent_nickname: None,
        agent_role: None,
    });

    let Err(err) = FollowupTaskHandlerV2
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "followup_task",
            function_payload(json!({
                "target": "/root",
                "message": "run this",
            })),
        ))
        .await
    else {
        panic!("followup_task should reject the root target");
    };

    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Follow-up tasks can't target the root agent".to_string()
        )
    );
    let root_ops = manager
        .captured_ops()
        .into_iter()
        .filter_map(|(id, op)| (id == root.thread_id).then_some(op))
        .collect::<Vec<_>>();
    assert!(!root_ops.iter().any(|op| matches!(op, Op::Interrupt)));
    assert!(
        !root_ops
            .iter()
            .any(|op| matches!(op, Op::InterAgentCommunication { .. }))
    );
}

#[tokio::test]
async fn multi_agent_v2_list_agents_returns_completed_status() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let child_thread = manager
        .get_thread(agent_id)
        .await
        .expect("child thread should exist");
    let child_turn = child_thread.session.new_default_turn().await;
    child_thread
        .session
        .send_event(
            child_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: child_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    child_thread
        .session
        .record_context_reduction(ContextReductionRecord {
            at: 1_700_000_000,
            before_tokens: 300_000,
            after_tokens: Some(40_000),
            outcome: ContextReductionOutcome::Shaken,
        })
        .await;

    let output = ListAgentsHandlerV2::default()
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let code_mode_result = output.code_mode_result(&function_payload(json!({})));
    let (content, success) = expect_text_output(output);
    assert_eq!(
        code_mode_result,
        CodeModeToolResult::Json(
            serde_json::from_str(&content).expect("list_agents result should be json")
        )
    );
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    let agent_names = result
        .agents
        .iter()
        .map(|agent| agent.agent_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(agent_names, vec!["/root", "/root/worker"]);
    let worker = result
        .agents
        .iter()
        .find(|agent| agent.agent_name == "/root/worker")
        .expect("worker agent should be listed");
    assert_eq!(worker.agent_status, json!({"completed": "done"}));
    // The child's token count depends on its startup history, so only its type is pinned.
    let mut context = worker.context.clone();
    let active_tokens = context
        .as_object_mut()
        .and_then(|context| context.remove("active_tokens"));
    let observed_at = context
        .as_object_mut()
        .and_then(|context| context.remove("observed_at"));
    assert_eq!(
        (
            active_tokens.is_some_and(|tokens| tokens.is_i64()),
            observed_at.is_some_and(|at| at.is_i64()),
            context
        ),
        (
            true,
            true,
            json!({
                "basis": "estimate",
                "last_reduction": {
                    "at": 1_700_000_000,
                    "before_tokens": 300_000,
                    "after_tokens": 40_000,
                    "outcome": "shaken"
                }
            })
        ),
    );
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_list_agents_filters_by_relative_path_prefix() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config.clone());
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;

    let researcher_path = AgentPath::from_string("/root/researcher".to_string()).expect("path");
    let worker_path = AgentPath::from_string("/root/researcher/worker".to_string()).expect("path");
    session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            config.clone(),
            vec![ResolvedUserInput::text("research".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(researcher_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("researcher agent should spawn");
    session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            config,
            vec![ResolvedUserInput::text("build".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 2,
                agent_path: Some(worker_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker agent should spawn");

    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(researcher_path),
        agent_nickname: None,
        agent_role: None,
    });

    let output = ListAgentsHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "list_agents",
            function_payload(json!({
                "path_prefix": "worker"
            })),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].agent_name, worker_path.as_str());
}

#[tokio::test]
async fn multi_agent_v2_list_agents_omits_closed_agents() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .close_agent(agent_id)
        .await
        .expect("close_agent should succeed");

    let output = ListAgentsHandlerV2::default()
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    assert_eq!(result.agents.len(), 1);
    assert_eq!(result.agents[0].agent_name, "/root");
}

#[tokio::test]
async fn multi_agent_v2_list_agents_keeps_interrupted_resident_agents() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let agent_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata should exist")
        .agent_path
        .expect("worker path should exist");
    let interrupt_output = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "worker"})),
        ))
        .await
        .expect("interrupt_agent should succeed");
    let _ = expect_text_output(interrupt_output);

    let output = ListAgentsHandlerV2::default()
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");

    assert_eq!(result.agents.len(), 2);
    assert_eq!(result.agents[0].agent_name, "/root");
    assert_eq!(result.agents[1].agent_name, agent_path.as_str());
}

#[tokio::test]
async fn multi_agent_v2_close_agents_closes_idle_and_named_descendants() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    for task_name in ["done", "named"] {
        SpawnAgentHandlerV2::default()
            .handle(invocation(
                session.clone(),
                turn.clone(),
                "spawn_agent",
                function_payload(json!({
                    "message": "inspect this repo",
                    "task_name": task_name
                })),
            ))
            .await
            .expect("spawn_agent should succeed");
    }
    let resolve = |name: &'static str| {
        let session = session.clone();
        let turn = turn.clone();
        async move {
            session
                .services
                .local_agent_runtime
                .resolve_agent_reference(session.thread_id, &turn.session_source, name)
                .await
                .expect("agent should resolve")
        }
    };
    let done_id = resolve("done").await;
    let named_id = resolve("named").await;
    let done_thread = manager.get_thread(done_id).await.expect("done child");
    // End the spawned child's synthetic turn and drain any requeued spawn mail before
    // publishing `TurnComplete` so `agent_is_idle_for_close` observes an idle completed child.
    done_thread
        .session
        .abort_all_tasks(TurnAbortReason::Interrupted)
        .await;
    done_thread.session.input_queue.drain_mailbox().await;
    *done_thread.session.active_turn.lock().await = None;
    let done_turn = done_thread.session.new_default_turn().await;
    done_thread
        .session
        .send_event(
            done_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: done_turn.sub_id.clone(),
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
                client_turn_id: None,
            }),
        )
        .await;
    drop(done_thread);
    // Keep the named child busy so only the completed one is idle.
    let named_thread = manager.get_thread(named_id).await.expect("named child");
    let named_turn = named_thread.session.new_default_turn().await;
    named_thread
        .session
        .send_event(
            named_turn.as_ref(),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: named_turn.sub_id.clone(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
                client_turn_id: None,
            }),
        )
        .await;
    drop(named_thread);

    let close = |targets: serde_json::Value| {
        let session = session.clone();
        let turn = turn.clone();
        async move {
            let output = CloseAgentsHandlerV2
                .handle(invocation(
                    session,
                    turn,
                    "close_agents",
                    function_payload(json!({ "targets": targets })),
                ))
                .await
                .expect("close_agents should succeed");
            let (content, _) = expect_text_output(output);
            serde_json::from_str::<serde_json::Value>(&content).expect("close_agents json")
        }
    };

    assert_eq!(
        close(json!(["idle"])).await,
        json!({
            "closed": [{"agent_name": "/root/done", "previous_status": {"completed": "done"}}],
            "failed": []
        })
    );
    assert_eq!(
        close(json!(["named", "/root"])).await,
        json!({
            "closed": [{"agent_name": "/root/named", "previous_status": "running"}],
            "failed": [{
                "target": "/root",
                "error": "not an open descendant of `/root`; agents can only close agents they spawned and those agents' descendants"
            }]
        })
    );

    let output = ListAgentsHandlerV2::default()
        .handle(invocation(
            session,
            turn,
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");
    assert_eq!(
        result
            .agents
            .iter()
            .map(|agent| agent.agent_name.as_str())
            .collect::<Vec<_>>(),
        vec!["/root"]
    );
}

#[tokio::test]
async fn multi_agent_v2_send_message_rejects_legacy_items_field() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let invocation = invocation(
        session,
        turn,
        "send_message",
        function_payload(json!({
            "target": agent_id.to_string(),
            "items": [
                {"type": "mention", "name": "drive", "path": "app://google_drive"},
                {"type": "text", "text": "read the folder"}
            ]
        })),
    );

    let Err(err) = SendMessageHandlerV2.handle(invocation).await else {
        panic!("legacy items field should be rejected in v2");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("legacy items field should surface as a model-facing error");
    };
    assert!(message.contains("unknown field `items`"));
}

#[tokio::test]
async fn multi_agent_v2_send_message_rejects_interrupt_parameter() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");

    let invocation = invocation(
        session,
        turn,
        "send_message",
        function_payload(json!({
            "target": agent_id.to_string(),
            "message": "continue",
            "interrupt": true
        })),
    );

    let Err(err) = SendMessageHandlerV2.handle(invocation).await else {
        panic!("send_message interrupt parameter should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("expected model-facing parse error");
    };
    assert!(message.starts_with(
        "failed to parse function arguments: unknown field `interrupt`, expected `target` or `message`"
    ));

    let ops = manager.captured_ops();
    let ops_for_agent: Vec<&Op> = ops
        .iter()
        .filter_map(|(id, op)| (*id == agent_id).then_some(op))
        .collect();
    assert!(!ops_for_agent.iter().any(|op| matches!(op, Op::Interrupt)));
    assert!(!ops_for_agent.iter().any(|op| matches!(
        op,
        Op::InterAgentCommunication { communication, .. }
            if communication.author == AgentPath::root()
                && communication.recipient.as_str() == "/root/worker"
                && communication.other_recipients.is_empty()
                && communication.content.is_empty()
                && communication.encrypted_content.as_deref() == Some("continue")
                && !communication.trigger_turn
    )));
}

#[tokio::test]
async fn multi_agent_v2_followup_task_completion_notifies_parent_on_every_turn() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    // Production spawn_agent calls happen after the parent turn has resolved
    // and stored its runtime; mirror that before using the synthetic handler.
    root.thread.session.new_default_turn().await;
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let thread = manager
        .get_thread(agent_id)
        .await
        .expect("worker thread should exist");
    let worker_path = AgentPath::try_from("/root/worker").expect("worker path");

    let first_turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            first_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: first_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("first done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;

    let output = FollowupTaskHandlerV2
        .handle(invocation(
            session,
            turn,
            "followup_task",
            function_payload(json!({
                "target": agent_id.to_string(),
                "message": "continue",
            })),
        ))
        .await
        .expect("followup_task should succeed");
    let (acceptance, success) = expect_text_output(output);
    assert_eq!(success, Some(true));
    insta::assert_snapshot!(acceptance, @"Follow-up accepted for turn processing; this does not confirm startup or completion.");

    assert!(manager.captured_ops().iter().any(|(id, op)| {
        *id == agent_id
            && matches!(
                op,
                Op::InterAgentCommunication { communication, .. }
                    if communication.author == AgentPath::root()
                        && communication.recipient == worker_path
                        && communication.encrypted_content.as_deref() == Some("continue")
                        && communication.trigger_turn
            )
    }));

    let second_turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            second_turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: second_turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("second done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;

    let first_notification = format_inter_agent_completion_message(
        AgentPath::root(),
        worker_path.clone(),
        &AgentStatus::Completed(Some("first done".to_string())),
    )
    .expect("completed status should render");
    let second_notification = format_inter_agent_completion_message(
        AgentPath::root(),
        worker_path.clone(),
        &AgentStatus::Completed(Some("second done".to_string())),
    )
    .expect("completed status should render");

    let notifications = timeout(Duration::from_secs(5), async {
        loop {
            let notifications = manager
                .captured_ops()
                .into_iter()
                .filter_map(|(id, op)| {
                    (id == root.thread_id)
                        .then_some(op)
                        .and_then(|op| match op {
                            Op::InterAgentCommunication { communication, .. }
                                if communication.author == worker_path
                                    && communication.recipient == AgentPath::root()
                                    && communication.other_recipients.is_empty()
                                    // Completions to the root are marked as wakes; the root
                                    // decides on receipt.
                                    && communication.trigger_turn =>
                            {
                                Some(communication.content)
                            }
                            _ => None,
                        })
                })
                .collect::<Vec<_>>();
            let first_count = notifications
                .iter()
                .filter(|message| **message == first_notification)
                .count();
            let second_count = notifications
                .iter()
                .filter(|message| **message == second_notification)
                .count();
            if first_count == 1 && second_count == 1 {
                break notifications;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("parent should receive one completion notification per child turn");

    assert_eq!(notifications.len(), 2);
}

#[tokio::test]
async fn multi_agent_v2_followup_task_rejects_legacy_items_field() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let invocation = invocation(
        session,
        turn,
        "followup_task",
        function_payload(json!({
            "target": agent_id.to_string(),
            "items": [{"type": "text", "text": "continue"}],
        })),
    );

    let Err(err) = FollowupTaskHandlerV2.handle(invocation).await else {
        panic!("legacy items field should be rejected in v2");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("legacy items field should surface as a model-facing error");
    };
    assert!(message.contains("unknown field `items`"));
}

#[tokio::test]
async fn multi_agent_v2_interrupted_turn_does_not_notify_parent() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = turn.config.as_ref().clone();
    let _ = config.features.enable(Feature::MultiAgentV2);
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let thread = manager
        .get_thread(agent_id)
        .await
        .expect("worker thread should exist");

    let aborted_turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            aborted_turn.as_ref(),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some(aborted_turn.sub_id.clone()),
                client_turn_id: None,
                started_at: None,
                reason: TurnAbortReason::Interrupted,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
        )
        .await;

    let notifications = manager
        .captured_ops()
        .into_iter()
        .filter_map(|(id, op)| {
            (id == root.thread_id)
                .then_some(op)
                .and_then(|op| match op {
                    Op::InterAgentCommunication { communication, .. }
                        if communication.author.as_str() == "/root/worker"
                            && communication.recipient == AgentPath::root()
                            && communication.other_recipients.is_empty()
                            && !communication.trigger_turn =>
                    {
                        Some(communication.content)
                    }
                    _ => None,
                })
        })
        .collect::<Vec<_>>();

    assert_eq!(notifications, Vec::<String>::new());
}

#[tokio::test]
async fn multi_agent_v2_spawn_omits_agent_id_when_named() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "test_process"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("spawn_agent result should be json");

    assert!(result.get("agent_id").is_none());
    assert_eq!(result["task_name"], "/root/test_process");
    assert!(result.get("nickname").is_none());
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_spawn_surfaces_task_name_validation_errors() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "inspect this repo",
            "task_name": "BadName"
        })),
    );
    let Err(err) = SpawnAgentHandlerV2::default().handle(invocation).await else {
        panic!("invalid agent name should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "agent_name must use only lowercase letters, digits, and underscores".to_string()
        )
    );
}

// TODO(anp): Restore this test on Linux once sandbox helpers work inside test microVMs.
#[cfg_attr(target_os = "linux", ignore)]
#[tokio::test]
async fn spawn_agent_reapplies_runtime_sandbox_after_role_config() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let server = core_test_support::responses::start_mock_server().await;
    let sandbox_runtime = core_test_support::test_codex::test_codex()
        .build_with_auto_env(&server)
        .await
        .expect("sandbox-capable test environment should start");
    let environment_manager = sandbox_runtime.thread_manager.environment_manager();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        built_in_model_providers(/*openai_base_url*/ None)["openai"].clone(),
        turn.config.codex_home.to_path_buf(),
        Arc::clone(&environment_manager),
    );
    set_agent_control(&mut session, manager.agent_control());
    let expected_profile = turn.config.permissions.effective_permission_profile();
    let (mut expected_file_system_sandbox_policy, expected_network_sandbox_policy) =
        expected_profile.to_runtime_permissions();
    expected_file_system_sandbox_policy
        .entries
        .push(FileSystemSandboxEntry {
            path: FileSystemPath::GlobPattern {
                pattern: "**/.env".to_string(),
            },
            // TODO(anp): Configure this fixture with the elevated Windows backend so it can
            // enforce denied reads while reapplying the owner's restrictive policy.
            access: if cfg!(windows) {
                FileSystemAccessMode::Read
            } else {
                FileSystemAccessMode::Deny
            },
            missing_path_behavior: None,
        });
    let expected_permission_profile = PermissionProfile::from_runtime_permissions_with_enforcement(
        expected_profile.enforcement(),
        &expected_file_system_sandbox_policy,
        expected_network_sandbox_policy,
    );
    Arc::make_mut(&mut turn.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy should be set");
    let mut config = (*turn.config).clone();
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    config
        .permissions
        .set_permission_profile(PermissionProfile::Disabled)
        .expect("test setup should allow updating permission profile");
    set_turn_config(&mut turn, config);
    let role_name = install_role_with_model_override(&mut turn).await;
    let mut role_config = (*turn.config).clone();
    crate::agent::role::apply_role_to_config(&mut role_config, Some(role_name.as_str()))
        .await
        .expect("non-empty role config should apply");
    let TurnEnvironmentState::Ready(environment) = turn
        .initial_environments
        .environments
        .first_mut()
        .expect("parent environment should exist")
    else {
        panic!("parent environment should be ready");
    };
    let (attachment, _guard, _) = EnvironmentAttachment::new(
        &environment.selection.environment_id,
        environment_manager
            .default_environment()
            .expect("sandbox-capable test environment should exist"),
    );
    environment.attachment = attachment;
    environment.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(expected_permission_profile.clone());
    environment.config_origin = EnvironmentConfigOrigin::Owner;
    assert_ne!(
        role_config.permissions.effective_permission_profile(),
        expected_permission_profile,
        "role config must discard the runtime permission override before it is reapplied"
    );
    assert_ne!(
        expected_permission_profile,
        turn.config.permissions.effective_permission_profile(),
        "test requires an environment profile that differs from the thread profile"
    );

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "await this command",
            "agent_type": role_name
        })),
    );
    let output = SpawnAgentHandler::default()
        .handle(invocation)
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let agent_id = parse_agent_id(&result.agent_id);
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );

    let snapshot = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(snapshot.approval_policy, AskForApproval::OnRequest);
    assert_eq!(snapshot.approvals_reviewer, ApprovalsReviewer::AutoReview);
    assert_eq!(snapshot.permission_profile, expected_permission_profile);
    let child_thread = manager
        .get_thread(agent_id)
        .await
        .expect("spawned agent thread should exist");
    let child_turn = child_thread.session.new_default_turn().await;
    assert_eq!(
        child_turn.permission_profile().file_system_sandbox_policy(),
        expected_file_system_sandbox_policy
    );
    assert_eq!(
        child_turn.network_sandbox_policy(),
        expected_network_sandbox_policy
    );
    assert_eq!(child_turn.permission_profile(), expected_permission_profile);
    assert_ne!(
        child_turn.config.permissions.permission_profile(),
        &expected_permission_profile
    );
}

#[tokio::test]
async fn spawn_agent_rejects_when_depth_limit_exceeded() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());

    let max_depth = turn.config.agent_max_depth;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: max_depth,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "hello"})),
    );
    let Err(err) = SpawnAgentHandler::default().handle(invocation).await else {
        panic!("spawn should fail when depth limit exceeded");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Agent depth limit reached. Solve the task yourself.".to_string()
        )
    );
}

#[tokio::test]
async fn spawn_agent_allows_depth_up_to_configured_max_depth() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());

    let mut config = (*turn.config).clone();
    config.agent_max_depth = DEFAULT_AGENT_MAX_DEPTH + 1;
    turn.config = Arc::new(config);
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: DEFAULT_AGENT_MAX_DEPTH,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"message": "hello"})),
    );
    let output = SpawnAgentHandler::default()
        .handle(invocation)
        .await
        .expect("spawn should succeed within configured depth");
    let (content, success) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert!(!result.agent_id.is_empty());
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn multi_agent_v2_spawn_agent_ignores_configured_max_depth() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        task_name: String,
        nickname: Option<String>,
    }

    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config.agent_max_depth = 1;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    set_turn_config(&mut turn, config);
    let parent_path = AgentPath::try_from("/root/parent").expect("agent path");
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(parent_path),
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "message": "hello",
            "task_name": "child",
            "fork_turns": "none"
        })),
    );
    let output = SpawnAgentHandlerV2::default()
        .handle(invocation)
        .await
        .expect("multi-agent v2 spawn should ignore max depth");
    let (content, success) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert_eq!(result.task_name, "/root/parent/child");
    assert_eq!(result.nickname, None);
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn send_input_rejects_empty_message() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({"target": ThreadId::new().to_string(), "message": ""})),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("empty message should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("Empty message can't be sent to an agent".to_string())
    );
}

#[tokio::test]
async fn send_input_rejects_when_message_and_items_are_both_set() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({
            "target": ThreadId::new().to_string(),
            "message": "hello",
            "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
        })),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("message+items should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Provide either message or items, but not both".to_string()
        )
    );
}

#[tokio::test]
async fn send_input_rejects_invalid_id() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({"target": "not-a-uuid", "message": "hi"})),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("invalid id should be rejected");
    };
    let FunctionCallError::RespondToModel(msg) = err else {
        panic!("expected respond-to-model error");
    };
    assert!(msg.starts_with("invalid agent id not-a-uuid:"));
}

#[tokio::test]
async fn send_input_reports_missing_agent() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());
    let agent_id = ThreadId::new();
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({"target": agent_id.to_string(), "message": "hi"})),
    );
    let Err(err) = SendInputHandler.handle(invocation).await else {
        panic!("missing agent should be reported");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(format!("agent with id {agent_id} not found"))
    );
}

#[tokio::test]
async fn send_input_interrupts_before_prompt() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({
            "target": agent_id.to_string(),
            "message": "hi",
            "interrupt": true
        })),
    );
    SendInputHandler
        .handle(invocation)
        .await
        .expect("send_input should succeed");

    let ops = manager.captured_ops();
    let ops_for_agent: Vec<&Op> = ops
        .iter()
        .filter_map(|(id, op)| (*id == agent_id).then_some(op))
        .collect();
    assert_eq!(ops_for_agent.len(), 1);
    assert!(matches!(ops_for_agent[0], Op::Interrupt));
    wait_for_recorded_user_input(
        thread.thread.as_ref(),
        &[UserInput::Text {
            text: "hi".to_string(),
            text_elements: Vec::new(),
        }],
    )
    .await;

    let _ = thread
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn send_input_accepts_structured_items() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({
            "target": agent_id.to_string(),
            "items": [
                {"type": "mention", "name": "drive", "path": "app://google_drive"},
                {"type": "text", "text": "read the folder"}
            ]
        })),
    );
    SendInputHandler
        .handle(invocation)
        .await
        .expect("send_input should succeed");

    wait_for_recorded_user_input(
        thread.thread.as_ref(),
        &[
            UserInput::Mention {
                name: "drive".to_string(),
                path: "app://google_drive".to_string(),
            },
            UserInput::Text {
                text: "read the folder".to_string(),
                text_elements: Vec::new(),
            },
        ],
    )
    .await;

    let _ = thread
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn resume_agent_rejects_invalid_id() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": "not-a-uuid"})),
    );
    let Err(err) = ResumeAgentHandler.handle(invocation).await else {
        panic!("invalid id should be rejected");
    };
    let FunctionCallError::RespondToModel(msg) = err else {
        panic!("expected respond-to-model error");
    };
    assert!(msg.starts_with("invalid agent id not-a-uuid:"));
}

#[tokio::test]
async fn resume_agent_reports_missing_agent() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());
    let agent_id = ThreadId::new();
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );
    let Err(err) = ResumeAgentHandler.handle(invocation).await else {
        panic!("missing agent should be reported");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(format!("agent with id {agent_id} not found"))
    );
}

#[tokio::test]
async fn resume_agent_noops_for_active_agent() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let status_before = manager.agent_control().get_status(agent_id).await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );

    let output = ResumeAgentHandler
        .handle(invocation)
        .await
        .expect("resume_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: resume_agent::ResumeAgentResult =
        serde_json::from_str(&content).expect("resume_agent result should be json");
    assert_eq!(result.status, status_before);
    assert_eq!(success, Some(true));

    let thread_ids = manager.list_thread_ids().await;
    assert_eq!(thread_ids, vec![agent_id]);

    let _ = thread
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn resume_agent_restores_closed_agent_and_accepts_send_input() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = turn.config.as_ref().clone();
    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
    set_turn_config(&mut turn, config.clone());
    let thread = manager
        .resume_thread_with_history(
            config.clone(),
            InitialHistory::Forked(vec![RolloutItem::ResponseItem(
                ResponseItem::Message {
                    status: None,
                    encrypted_content: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "materialized".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                }
                .into(),
            )]),
            AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy")),
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let _ = manager
        .agent_control()
        .shutdown_live_agent(agent_id)
        .await
        .expect("shutdown agent");
    assert_eq!(
        manager.agent_control().get_status(agent_id).await,
        AgentStatus::NotFound
    );
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let resume_invocation = invocation(
        session.clone(),
        turn.clone(),
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );
    let output = ResumeAgentHandler
        .handle(resume_invocation)
        .await
        .expect("resume_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: resume_agent::ResumeAgentResult =
        serde_json::from_str(&content).expect("resume_agent result should be json");
    assert_ne!(result.status, AgentStatus::NotFound);
    assert_eq!(success, Some(true));

    let send_invocation = invocation(
        session,
        turn,
        "send_input",
        function_payload(json!({"target": agent_id.to_string(), "message": "hello"})),
    );
    let output = SendInputHandler
        .handle(send_invocation)
        .await
        .expect("send_input should succeed after resume");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("send_input result should be json");
    let submission_id = result
        .get("submission_id")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    assert!(!submission_id.is_empty());
    assert_eq!(success, Some(true));

    let _ = manager
        .agent_control()
        .shutdown_live_agent(agent_id)
        .await
        .expect("shutdown resumed agent");
}

#[tokio::test]
async fn resume_agent_rejects_when_depth_limit_exceeded() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    set_agent_control(&mut session, manager.agent_control());

    let max_depth = turn.config.agent_max_depth;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: max_depth,
        agent_path: None,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": ThreadId::new().to_string()})),
    );
    let Err(err) = ResumeAgentHandler.handle(invocation).await else {
        panic!("resume should fail when depth limit exceeded");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "Agent depth limit reached. Solve the task yourself.".to_string()
        )
    );
}

#[tokio::test]
async fn wait_agent_rejects_non_positive_timeout() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "targets": [ThreadId::new().to_string()],
            "timeout_ms": 0
        })),
    );
    let Err(err) = WaitAgentHandler::default().handle(invocation).await else {
        panic!("non-positive timeout should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("timeout_ms must be greater than zero".to_string())
    );
}

#[tokio::test]
async fn wait_agent_rejects_invalid_target() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({"targets": ["invalid"]})),
    );
    let Err(err) = WaitAgentHandler::default().handle(invocation).await else {
        panic!("invalid id should be rejected");
    };
    let FunctionCallError::RespondToModel(msg) = err else {
        panic!("expected respond-to-model error");
    };
    assert!(msg.starts_with("invalid agent id invalid:"));
}

#[tokio::test]
async fn wait_agent_rejects_empty_targets() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({"targets": []})),
    );
    let Err(err) = WaitAgentHandler::default().handle(invocation).await else {
        panic!("empty ids should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("agent ids must be non-empty".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_accepts_timeout_only_argument() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");

    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "hello from worker".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = wait_task
        .await
        .expect("wait task should join")
        .expect("timeout-only args should be accepted in v2 mode");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_returns_immediately_when_no_agent_can_report() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let output = timeout(
        Duration::from_secs(/*secs*/ 5),
        WaitAgentHandlerV2::default().handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await
    .expect("wait_agent should not wait when no agent can report")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "No subagents are running and no messages are queued, so nothing can report; returned without waiting.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_clamps_timeout_below_configured_min() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 50;
    config.multi_agent_v2.max_wait_timeout_ms = 1_000;
    config.multi_agent_v2.default_wait_timeout_ms = 50;
    config.multi_agent_v2.noninteractive_default_wait_timeout_ms = 50;
    set_turn_config(&mut turn, config);

    tokio::time::pause();
    let started_at = tokio::time::Instant::now();
    let output = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 1})),
        ))
        .await
        .expect("wait_agent should succeed");
    let elapsed = started_at.elapsed();
    tokio::time::resume();

    assert!(
        elapsed >= Duration::from_millis(/*millis*/ 50)
            && elapsed <= Duration::from_millis(/*millis*/ 51),
        "wait_agent should time out at the configured minimum: {elapsed:?}"
    );
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message:
                "Wait timed out.\n\nRequested timeout of 1ms was clamped to the minimum of 50ms."
                    .to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_accepts_explicit_timeout_at_configured_min() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 1_000;
    config.multi_agent_v2.default_wait_timeout_ms = 50;
    config.multi_agent_v2.noninteractive_default_wait_timeout_ms = 50;
    set_turn_config(&mut turn, config);

    let output = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 1})),
        ))
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_uses_configured_default_timeout() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 1_000;
    config.multi_agent_v2.default_wait_timeout_ms = 50;
    config.multi_agent_v2.noninteractive_default_wait_timeout_ms = 50;
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let early = timeout(
        Duration::from_millis(/*millis*/ 20),
        WaitAgentHandlerV2::default().handle(invocation(
            session.clone(),
            turn.clone(),
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await;
    assert!(
        early.is_err(),
        "wait_agent should not return before the configured default timeout"
    );

    let output = timeout(
        Duration::from_secs(/*secs*/ 1),
        WaitAgentHandlerV2::default().handle(invocation(
            session,
            turn,
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await
    .expect("configured default should be shorter than the test timeout")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_allows_zero_configured_timeout() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 0;
    config.multi_agent_v2.max_wait_timeout_ms = 0;
    config.multi_agent_v2.default_wait_timeout_ms = 0;
    config.multi_agent_v2.noninteractive_default_wait_timeout_ms = 0;
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let output = timeout(
        Duration::from_secs(/*secs*/ 1),
        WaitAgentHandlerV2::default().handle(invocation(
            session,
            turn,
            "wait_agent",
            function_payload(json!({})),
        )),
    )
    .await
    .expect("zero timeout should complete immediately")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_rejects_timeout_above_configured_max() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 50;
    config.multi_agent_v2.default_wait_timeout_ms = 1;
    config.multi_agent_v2.noninteractive_default_wait_timeout_ms = 1;
    set_turn_config(&mut turn, config);

    let Err(err) = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 500})),
        ))
        .await
    else {
        panic!("timeout above configured maximum should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("timeout_ms must be at most 50".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_accepts_explicit_timeout_at_configured_max() {
    let (session, mut turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config.multi_agent_v2.min_wait_timeout_ms = 1;
    config.multi_agent_v2.max_wait_timeout_ms = 1;
    config.multi_agent_v2.default_wait_timeout_ms = 1;
    config.multi_agent_v2.noninteractive_default_wait_timeout_ms = 1;
    set_turn_config(&mut turn, config);

    let output = WaitAgentHandlerV2::default()
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "wait_agent",
            function_payload(json!({"timeout_ms": 1})),
        ))
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait timed out.".to_string(),
            timed_out: true,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn wait_agent_hides_foreign_targets_from_events() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    let mut session = Arc::into_inner(session).expect("test session");
    let manager = thread_manager();
    let start = || manager.start_thread(StartThreadOptions::new(turn.config.as_ref().clone()));
    let owned = start().await.expect("start owned thread");
    let foreign = start().await.expect("start foreign thread");
    bind_session_to_thread(&mut session, &owned.thread);
    let invocation = invocation(
        Arc::new(session),
        turn,
        "wait_agent",
        function_payload(json!({
            "targets": [owned.thread_id, foreign.thread_id],
            "timeout_ms": 10_000
        })),
    );
    let output = WaitAgentHandler::default()
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::from([(foreign.thread_id.to_string(), AgentStatus::NotFound)]),
            timed_out: false
        }
    );
    assert_eq!(success, None);
    let mut items =
        std::iter::from_fn(|| events.try_recv().ok()).filter_map(|event| match event.msg {
            EventMsg::ItemStarted(event) => Some(event.item),
            EventMsg::ItemCompleted(event) => Some(event.item),
            _ => None,
        });
    let (Some(TurnItem::CollabAgentToolCall(start)), Some(TurnItem::CollabAgentToolCall(end))) =
        (items.next(), items.next())
    else {
        panic!("expected wait start and completion");
    };
    assert_eq!(start.receiver_thread_ids, vec![owned.thread_id]);
    let owned_id = owned.thread_id;
    assert!(matches!(start.receiver_agents.as_slice(), [agent] if agent.thread_id == owned_id));
    assert_eq!(end.status, CollabAgentToolCallStatus::Failed);
    assert!(end.receiver_thread_ids.is_empty());
    assert!(end.receiver_agents.is_empty());
    assert!(end.agents_states.is_empty());
}

#[tokio::test]
async fn wait_agent_times_out_when_status_is_not_final() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "targets": [agent_id.to_string()],
            "timeout_ms": MIN_WAIT_TIMEOUT_MS
        })),
    );
    let output = WaitAgentHandler::default()
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::new(),
            timed_out: true
        }
    );
    assert_eq!(success, None);

    let _ = thread
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn wait_agent_clamps_short_timeouts_to_minimum() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "targets": [agent_id.to_string()],
            "timeout_ms": 10
        })),
    );

    let early = timeout(
        Duration::from_millis(50),
        WaitAgentHandler::default().handle(invocation),
    )
    .await;
    assert!(
        early.is_err(),
        "wait_agent should not return before the minimum timeout clamp"
    );

    let _ = thread
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn wait_agent_returns_final_status_without_timeout() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let mut status_rx = thread.thread.subscribe_status();

    let _ = thread
        .thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
    let _ = timeout(Duration::from_secs(1), status_rx.changed())
        .await
        .expect("shutdown status should arrive");

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "targets": [agent_id.to_string()],
            "timeout_ms": 10_000
        })),
    );
    let output = WaitAgentHandler::default()
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::from([(agent_id.to_string(), AgentStatus::Shutdown)]),
            timed_out: false
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_returns_summary_for_mailbox_activity() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let spawn_output = SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "test_process"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");
    let _ = expect_text_output(spawn_output);

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "test_process")
        .await
        .expect("relative path should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");
    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "completed".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let wait_output = wait_task
        .await
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(wait_output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_returns_for_already_queued_mail() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "already queued".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = timeout(
        Duration::from_millis(500),
        WaitAgentHandlerV2::default().handle(invocation(
            session,
            turn,
            "wait_agent",
            function_payload(json!({"timeout_ms": 10_000})),
        )),
    )
    .await
    .expect("already queued mail should complete wait_agent immediately")
    .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_wakes_on_any_mailbox_notification() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    for task_name in ["worker_a", "worker_b"] {
        SpawnAgentHandlerV2::default()
            .handle(invocation(
                session.clone(),
                turn.clone(),
                "spawn_agent",
                function_payload(json!({
                    "message": format!("boot {task_name}"),
                    "task_name": task_name
                })),
            ))
            .await
            .expect("spawn worker");
    }
    let worker_b_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker_b")
        .await
        .expect("worker_b should resolve");
    let worker_b_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(worker_b_id)
        .expect("worker_b metadata")
        .agent_path
        .expect("worker_b path");

    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_b_path,
                AgentPath::root(),
                Vec::new(),
                "from worker b".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = wait_task
        .await
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_wait_agent_does_not_return_completed_content() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "boot worker",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn worker");
    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker should resolve");
    let worker_path = session
        .services
        .local_agent_runtime
        .ensure_agent_known(agent_id)
        .expect("worker metadata")
        .agent_path
        .expect("worker path");
    let wait_task = tokio::spawn({
        let session = session.clone();
        let turn = turn.clone();
        async move {
            WaitAgentHandlerV2::default()
                .handle(invocation(
                    session,
                    turn,
                    "wait_agent",
                    function_payload(json!({"timeout_ms": 10_000})),
                ))
                .await
        }
    });
    tokio::task::yield_now().await;

    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                worker_path,
                AgentPath::root(),
                Vec::new(),
                "sensitive child output".to_string(),
                /*trigger_turn*/ false,
            )
            .into(),
            Default::default(),
        )
        .await;

    let output = wait_task
        .await
        .expect("wait task should join")
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        crate::tools::handlers::multi_agents_v2::wait::WaitAgentResult {
            message: "Wait completed.".to_string(),
            timed_out: false,
        }
    );
    assert!(!content.contains("sensitive child output"));
    assert_eq!(success, None);
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_accepts_task_name_target() {
    let (_, turn) = make_session_and_context().await;
    let mut config = (*turn.config).clone();
    config.features.enable(Feature::MultiAgentV2).unwrap();
    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
    config.apps_mcp_product_sku = Some("codex".into());
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new(config))
        .await
        .expect("root thread should start");
    let session = root.thread.session.clone();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "core", "1", Default::default()).with_runtime_reader(),
    )
    .unwrap();
    let attach_metrics = |mut turn: Arc<TurnContext>| {
        let context = Arc::get_mut(&mut turn).unwrap();
        context.session_telemetry = context
            .session_telemetry
            .clone()
            .with_metrics(metrics.clone());
        turn
    };
    let turn = attach_metrics(session.new_default_turn().await);
    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let worker_thread = manager
        .get_thread(agent_id)
        .await
        .expect("worker thread should be resident");
    let worker_session = worker_thread.session.clone();
    let worker_turn = attach_metrics(worker_session.new_default_turn().await);
    SpawnAgentHandlerV2::default()
        .handle(invocation(
            worker_session.clone(),
            worker_turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect a child task",
                "task_name": "child"
            })),
        ))
        .await
        .expect("child spawn should succeed");
    let child_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker/child")
        .await
        .expect("child path should resolve");

    let output = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "worker"})),
        ))
        .await
        .expect("interrupt_agent should succeed for v2 task names");
    let (content, success) = expect_text_output(output);
    let result: InterruptAgentResult =
        serde_json::from_str(&content).expect("interrupt_agent result should be json");
    assert_ne!(result.previous_status, AgentStatus::NotFound);
    assert_eq!(success, Some(true));
    assert_eq!(
        session
            .services
            .local_agent_runtime
            .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
            .await
            .expect("worker path should remain resolvable"),
        agent_id
    );
    manager
        .get_thread(agent_id)
        .await
        .expect("worker should remain resident");
    manager
        .get_thread(child_id)
        .await
        .expect("child should remain resident");
    let ops = manager.captured_ops();
    assert!(
        ops.iter()
            .any(|(thread_id, op)| *thread_id == agent_id && matches!(op, Op::InterruptAgent))
    );
    assert!(!ops.iter().any(|(thread_id, op)| {
        (*thread_id == agent_id || *thread_id == child_id) && matches!(op, Op::Shutdown)
    }));
    assert!(
        !ops.iter()
            .any(|(thread_id, op)| *thread_id == child_id && matches!(op, Op::InterruptAgent))
    );

    InterruptAgentHandler
        .handle(invocation(
            worker_session,
            worker_turn,
            "interrupt_agent",
            function_payload(json!({"target": child_id.to_string()})),
        ))
        .await
        .unwrap();
    assert!(
        InterruptAgentHandler
            .handle(invocation(
                session.clone(),
                turn.clone(),
                "interrupt_agent",
                function_payload(json!({"target": "/root"}))
            ))
            .await
            .is_err()
    );
    CloseAgentHandler
        .handle(invocation(
            session,
            turn,
            "close_agent",
            function_payload(json!({"target": child_id.to_string()})),
        ))
        .await
        .unwrap();

    let snapshot = metrics.snapshot().unwrap();
    let observations = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics);
    let mut counts = BTreeMap::new();
    for metric in observations.filter(|m| {
        matches!(
            m.name(),
            codex_otel::MULTI_AGENT_SPAWNED_METRIC | codex_otel::MULTI_AGENT_STOP_ACCEPTED_METRIC
        )
    }) {
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("subagent lifecycle metric should be a counter");
        };
        for point in sum.data_points() {
            let label = |key| {
                point
                    .attributes()
                    .find(|a| a.key.as_str() == key)
                    .map(|a| a.value.as_str().into_owned())
                    .unwrap_or_default()
            };
            assert_eq!(label("product_sku"), "codex");
            *counts
                .entry((metric.name().to_string(), label("caller"), label("action")))
                .or_insert(0) += point.value();
        }
    }
    let stop = codex_otel::MULTI_AGENT_STOP_ACCEPTED_METRIC;
    assert_eq!(
        counts,
        BTreeMap::from([
            (
                (
                    codex_otel::MULTI_AGENT_SPAWNED_METRIC.into(),
                    String::new(),
                    String::new()
                ),
                2
            ),
            ((stop.into(), "root".into(), "interrupt".into()), 1),
            ((stop.into(), "root".into(), "close".into()), 1),
            ((stop.into(), "subagent".into(), "interrupt".into()), 1),
        ])
    );
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_accepts_unloaded_task_name_target() {
    let codex_home = tempfile::tempdir().expect("create codex home");
    let (session, turn, _) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        codex_home.path(),
        SessionSource::Exec,
        |_config| {},
    )
    .await;
    let mut session = Arc::into_inner(session).expect("unshared test session");
    let mut turn = Arc::into_inner(turn).expect("unshared test turn");
    let mut config = (*turn.config).clone();
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("test config should allow sqlite");
    let state_db = init_state_db(&config)
        .await
        .expect("sqlite state db should initialize");
    let manager = ThreadManager::with_models_provider_home_and_state_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        Some(state_db.clone()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    set_turn_config(&mut turn, config.clone());

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    SpawnAgentHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "spawn_agent",
            function_payload(json!({
                "message": "inspect this repo",
                "task_name": "worker"
            })),
        ))
        .await
        .expect("spawn_agent should succeed");

    let agent_id = session
        .services
        .local_agent_runtime
        .resolve_agent_reference(session.thread_id, &turn.session_source, "worker")
        .await
        .expect("worker path should resolve");
    let stale_thread = manager
        .remove_thread(&agent_id)
        .await
        .expect("worker thread should be loaded before removal");
    stale_thread
        .submit(Op::Shutdown {})
        .await
        .expect("removed worker thread should still accept shutdown");
    stale_thread.wait_until_terminated().await;

    let output = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "worker"})),
        ))
        .await
        .expect("interrupt_agent should accept unloaded v2 task names");
    let (content, success) = expect_text_output(output);
    let result: InterruptAgentResult =
        serde_json::from_str(&content).expect("interrupt_agent result should be json");
    assert_eq!(result.previous_status, AgentStatus::NotFound);
    assert_eq!(success, Some(true));

    let open_children = state_db
        .list_thread_spawn_children_with_status(
            root.thread_id,
            DirectionalThreadSpawnEdgeStatus::Open,
        )
        .await
        .expect("open children should load");
    assert_eq!(open_children, vec![agent_id]);
    let closed_children = state_db
        .list_thread_spawn_children_with_status(
            root.thread_id,
            DirectionalThreadSpawnEdgeStatus::Closed,
        )
        .await
        .expect("closed children should load");
    assert_eq!(closed_children, Vec::<ThreadId>::new());

    let output = ListAgentsHandlerV2::default()
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "list_agents",
            function_payload(json!({})),
        ))
        .await
        .expect("list_agents should succeed");
    let (content, _) = expect_text_output(output);
    let result: ListAgentsResult =
        serde_json::from_str(&content).expect("list_agents result should be json");
    // The edge is still open, so the unloaded worker stays listed.
    assert_eq!(
        result
            .agents
            .iter()
            .map(|agent| agent.agent_name.as_str())
            .collect::<Vec<_>>(),
        vec!["/root", "/root/worker"]
    );
    assert_eq!(result.agents[1].agent_status, json!("unloaded"));
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_rejects_root_target_and_id() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);

    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let root_path_error = InterruptAgentHandler
        .handle(invocation(
            session.clone(),
            turn.clone(),
            "interrupt_agent",
            function_payload(json!({"target": "/root"})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject the root path");
    assert_eq!(
        root_path_error,
        FunctionCallError::RespondToModel("root is not a spawned agent".to_string())
    );

    let root_id_error = InterruptAgentHandler
        .handle(invocation(
            session,
            turn,
            "interrupt_agent",
            function_payload(json!({"target": root.thread_id.to_string()})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject the root thread id");
    assert_eq!(
        root_id_error,
        FunctionCallError::RespondToModel("root is not a spawned agent".to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_rejects_self_target_by_id() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path),
        agent_nickname: None,
        agent_role: None,
    });

    let err = InterruptAgentHandler
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "interrupt_agent",
            function_payload(json!({"target": child_thread_id.to_string()})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject self-target by id");
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed"
                .to_string()
        )
    );
}

#[tokio::test]
async fn multi_agent_v2_interrupt_agent_rejects_self_target_by_task_name() {
    let (mut session, mut turn) = make_session_and_context().await;
    let manager = thread_manager();
    let mut config = (*turn.config).clone();
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    set_turn_config(&mut turn, config);
    let root = manager
        .start_thread(StartThreadOptions::new((*turn.config).clone()))
        .await
        .expect("root thread should start");
    set_agent_control(&mut session, manager.agent_control());
    session.thread_id = root.thread_id;

    let child_path = AgentPath::try_from("/root/worker").expect("agent path");
    let child_thread_id = session
        .services
        .local_agent_runtime
        .control(session.session_id())
        .spawn_agent_with_metadata(
            (*turn.config).clone(),
            vec![ResolvedUserInput::text("inspect this repo".to_string())],
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root.thread_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            crate::agent::types::SpawnAgentOptions::default(),
        )
        .await
        .expect("worker spawn should succeed")
        .thread_id;
    session.thread_id = child_thread_id;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(child_path.clone()),
        agent_nickname: None,
        agent_role: None,
    });

    let err = InterruptAgentHandler
        .handle(invocation(
            Arc::new(session),
            Arc::new(turn),
            "interrupt_agent",
            function_payload(json!({"target": child_path.to_string()})),
        ))
        .await
        .err()
        .expect("interrupt_agent should reject self-target by task name");
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed"
                .to_string()
        )
    );
}

#[tokio::test]
async fn close_agent_submits_shutdown_and_returns_previous_status() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = thread_manager();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start thread");
    let agent_id = thread.thread_id;
    bind_session_to_thread(&mut session, &thread.thread);
    let status_before = manager.agent_control().get_status(agent_id).await;

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "close_agent",
        function_payload(json!({"target": agent_id.to_string()})),
    );
    let output = CloseAgentHandler
        .handle(invocation)
        .await
        .expect("close_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: close_agent::CloseAgentResult =
        serde_json::from_str(&content).expect("close_agent result should be json");
    assert_eq!(result.previous_status, status_before);
    assert_eq!(success, Some(true));

    let ops = manager.captured_ops();
    let submitted_shutdown = ops
        .iter()
        .any(|(id, op)| *id == agent_id && matches!(op, Op::Shutdown));
    assert_eq!(submitted_shutdown, true);

    let status_after = manager.agent_control().get_status(agent_id).await;
    assert_eq!(status_after, AgentStatus::NotFound);
}

#[tokio::test]
async fn tool_handlers_cascade_close_and_resume_and_keep_explicitly_closed_subtrees_closed() {
    let codex_home = tempfile::tempdir().expect("create codex home");
    let (_session, turn, _) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        codex_home.path(),
        SessionSource::Exec,
        |_config| {},
    )
    .await;
    let mut config = turn.config.as_ref().clone();
    config.multi_agent_v2.agent_polling = codex_features::AgentPolling::Enabled;
    config
        .features
        .disable(Feature::MultiAgentV2)
        .expect("test config should allow feature update");
    config
        .features
        .enable(Feature::Collab)
        .expect("test config should allow feature update");
    config.agent_max_depth = 3;
    config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("test config should allow workspace writes");
    config
        .features
        .enable(Feature::Sqlite)
        .expect("test config should allow sqlite");
    let state_db = init_state_db(&config).await;
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("dummy"));
    let manager = ThreadManager::new(
        &config,
        crate::build_startup_models(
            &config,
            auth_manager.clone(),
            "11111111-1111-4111-8111-111111111111".to_string(),
            Arc::new(ModelCatalogSettings::disk(config.codex_home.to_path_buf())),
        ),
        crate::CodexAppsToolsCache::default(),
        SessionSource::Exec,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        empty_extension_registry(),
        Arc::new(crate::test_support::EmptyUserInstructionsProvider),
        /*analytics_events_client*/ None,
        crate::thread_manager::passthrough_image_store(),
        ThreadStoreBuilder::from_config(&config, state_db.clone()).build(),
        local_agent_graph_store_from_state_db(state_db.as_ref()),
        /*attestation_provider*/ None,
        /*external_time_provider*/ None,
    );

    let parent = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("parent thread should start");
    let parent_thread_id = parent.thread_id;
    let parent_session = parent.thread.session.clone();
    let parent_turn = parent_session.new_default_turn().await;
    let mut owner_config = parent_turn
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("parent should have an environment")
        .config()
        .clone();
    let owner_permission_profile = PermissionProfile::read_only();
    owner_config.permission_profile =
        PermissionProfileSnapshot::legacy(owner_permission_profile.clone());
    let parent_environment = parent.thread.environment_selections().await.remove(0);
    parent
        .thread
        .environment_ready(&parent_environment, owner_config)
        .await
        .expect("owner environment should be installed");

    let child_turn = parent_session.new_default_turn().await;
    let child_spawn_output = SpawnAgentHandler::default()
        .handle(invocation(
            parent_session.clone(),
            child_turn,
            "spawn_agent",
            function_payload(json!({"message": "hello child"})),
        ))
        .await
        .expect("child spawn should succeed");
    let (child_content, child_success) = expect_text_output(child_spawn_output);
    let child_result: serde_json::Value =
        serde_json::from_str(&child_content).expect("child spawn result should be json");
    let child_thread_id = parse_agent_id(
        child_result
            .get("agent_id")
            .and_then(serde_json::Value::as_str)
            .expect("child spawn result should include agent_id"),
    );
    assert_eq!(child_success, Some(true));

    let child_thread = manager
        .get_thread(child_thread_id)
        .await
        .expect("child thread should exist");
    let child_session = child_thread.session.clone();
    let grandchild_spawn_output = SpawnAgentHandler::default()
        .handle(invocation(
            child_session.clone(),
            child_session.new_default_turn().await,
            "spawn_agent",
            function_payload(json!({"message": "hello grandchild"})),
        ))
        .await
        .expect("grandchild spawn should succeed");
    let (grandchild_content, grandchild_success) = expect_text_output(grandchild_spawn_output);
    let grandchild_result: serde_json::Value =
        serde_json::from_str(&grandchild_content).expect("grandchild spawn result should be json");
    let grandchild_thread_id = parse_agent_id(
        grandchild_result
            .get("agent_id")
            .and_then(serde_json::Value::as_str)
            .expect("grandchild spawn result should include agent_id"),
    );
    assert_eq!(grandchild_success, Some(true));

    let close_output = CloseAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "close_agent",
            function_payload(json!({"target": child_thread_id.to_string()})),
        ))
        .await
        .expect("close_agent should close the child subtree");
    let (close_content, close_success) = expect_text_output(close_output);
    let close_result: close_agent::CloseAgentResult =
        serde_json::from_str(&close_content).expect("close_agent result should be json");
    assert_ne!(close_result.previous_status, AgentStatus::NotFound);
    assert_eq!(close_success, Some(true));
    assert_eq!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let child_resume_output = ResumeAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "resume_agent",
            function_payload(json!({"id": child_thread_id.to_string()})),
        ))
        .await
        .expect("resume_agent should reopen the child");
    let (child_resume_content, child_resume_success) = expect_text_output(child_resume_output);
    let child_resume_result: resume_agent::ResumeAgentResult =
        serde_json::from_str(&child_resume_content).expect("resume result should be json");
    assert_ne!(child_resume_result.status, AgentStatus::NotFound);
    assert_eq!(child_resume_success, Some(true));
    assert_ne!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .get_thread(child_thread_id)
            .await
            .expect("resumed child thread should exist")
            .config_snapshot()
            .await
            .permission_profile,
        owner_permission_profile
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let close_again_output = CloseAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "close_agent",
            function_payload(json!({"target": child_thread_id.to_string()})),
        ))
        .await
        .expect("close_agent should be repeatable for the child subtree");
    let (close_again_content, close_again_success) = expect_text_output(close_again_output);
    let close_again_result: close_agent::CloseAgentResult =
        serde_json::from_str(&close_again_content)
            .expect("second close_agent result should be json");
    assert_ne!(close_again_result.previous_status, AgentStatus::NotFound);
    assert_eq!(close_again_success, Some(true));
    assert_eq!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let _ = manager
        .agent_control()
        .shutdown_live_agent(parent_thread_id)
        .await
        .expect("parent shutdown should succeed");
    assert_eq!(
        manager.agent_control().get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );

    let parent_resume_output = ResumeAgentHandler
        .handle(invocation(
            parent_session.clone(),
            parent_session.new_default_turn().await,
            "resume_agent",
            function_payload(json!({"id": parent_thread_id.to_string()})),
        ))
        .await
        .expect("resume_agent should reopen the parent thread");
    let (parent_resume_content, parent_resume_success) = expect_text_output(parent_resume_output);
    let parent_resume_result: resume_agent::ResumeAgentResult =
        serde_json::from_str(&parent_resume_content).expect("parent resume result should be json");
    assert_ne!(parent_resume_result.status, AgentStatus::NotFound);
    assert_eq!(parent_resume_success, Some(true));
    assert_ne!(
        manager.agent_control().get_status(parent_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager.agent_control().get_status(child_thread_id).await,
        AgentStatus::NotFound
    );
    assert_eq!(
        manager
            .agent_control()
            .get_status(grandchild_thread_id)
            .await,
        AgentStatus::NotFound
    );

    let shutdown_report = manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    assert_eq!(shutdown_report.submit_failed, Vec::<ThreadId>::new());
    assert_eq!(shutdown_report.timed_out, Vec::<ThreadId>::new());
}

#[test_case::test_case(false; "inactive_parent")]
#[test_case::test_case(true; "active_parent")]
#[tokio::test]
async fn build_agent_spawn_config_uses_captured_step_settings_and_turn_context_values(
    parent_enabled: bool,
) {
    let (_session, mut turn) = make_session_and_context().await;
    update_turn_settings_for_test(&mut turn, |settings| {
        update_selected_settings_for_test(settings, |selected| {
            selected.collaboration_mode.settings.model = "stale-turn-model".to_string();
            selected.collaboration_mode.settings.reasoning_effort = Some(ReasoningEffort::Low);
        });
        Arc::make_mut(&mut settings.model_info).slug = "stale-turn-model".to_string();
        settings.reasoning_summary = ReasoningSummary::Concise;
    });
    let base_instructions = BaseInstructions {
        text: "base".to_string(),
        provenance: Some(BaseInstructionsProvenance::Model {
            model: "captured-step-model".to_string(),
        }),
    };
    turn.developer_instructions = Some("dev".to_string());
    let mut config = (*turn.config).clone();
    config.compact_prompt = Some("compact".to_string());
    config.permissions.shell_environment_policy = ShellEnvironmentPolicy {
        use_profile: true,
        ..ShellEnvironmentPolicy::default()
    };
    config.codex_linux_sandbox_exe = Some(PathBuf::from("/bin/echo"));
    turn.config = Arc::new(config);
    let temp_dir = tempfile::tempdir().expect("temp dir");
    #[allow(deprecated)]
    {
        turn.cwd = temp_dir.abs();
    }
    #[allow(deprecated)]
    let turn_cwd = turn.cwd.clone();
    let base_profile = turn.config.permissions.effective_permission_profile();
    let permission_profile = [
        PermissionProfile::read_only(),
        PermissionProfile::workspace_write()
            .materialize_project_roots_with_workspace_roots(&[turn_cwd]),
        PermissionProfile::Disabled,
    ]
    .into_iter()
    .find(|candidate| {
        *candidate != base_profile
            && turn
                .config
                .permissions
                .can_set_permission_profile(candidate)
                .is_ok()
    })
    .unwrap_or(base_profile);
    turn.initial_environments.environments.clear();
    Arc::make_mut(&mut turn.config)
        .permissions
        .set_permission_profile(permission_profile)
        .expect("permission profile set");
    Arc::make_mut(&mut turn.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");

    let parent_config = Arc::make_mut(&mut turn.config);
    parent_config
        .prepare_token_budget_for_startup()
        .expect("capture configured token budget");
    parent_config
        .features
        .set_enabled(Feature::TokenBudget, parent_enabled)
        .expect("set parent experimental context");
    parent_config
        .token_budget
        .get_or_insert_default()
        .use_history_notes_extension = parent_enabled;
    let mut expected = parent_config.clone();
    turn.configured_token_budget = expected.token_budget.clone();
    Arc::make_mut(&mut turn.config)
        .token_budget
        .get_or_insert_default()
        .guidance_message = Some("Parent model's resolved guidance.".to_string());

    let mut step_context = StepContext::for_test(Arc::new(turn));
    let settings = Arc::make_mut(
        &mut Arc::get_mut(&mut step_context)
            .expect("step context should not be shared")
            .settings,
    );
    update_selected_settings_for_test(settings, |selected| {
        selected.collaboration_mode.settings.model = "captured-step-model".to_string();
        selected.collaboration_mode.settings.reasoning_effort = None;
    });
    let model_info = Arc::make_mut(&mut settings.model_info);
    model_info.slug = "captured-step-model".to_string();
    model_info.default_reasoning_level = Some(ReasoningEffort::High);
    settings.reasoning_summary = ReasoningSummary::Detailed;

    let turn = step_context.turn.as_ref();
    let config =
        build_agent_spawn_config(&base_instructions, step_context.as_ref()).expect("spawn config");
    expected.base_instructions_provenance = base_instructions.provenance.clone();
    expected.base_instructions = Some(base_instructions.text);
    expected.model = Some("captured-step-model".to_string());
    expected.model_provider = turn.provider.info().clone();
    expected.model_reasoning_effort = Some(ReasoningEffort::High);
    expected.model_reasoning_summary = Some(ReasoningSummary::Detailed);
    expected.context_settings = Some(codex_protocol::context_settings::ContextSettingsState {
        overrides: Default::default(),
        inherited: Some(codex_protocol::context_settings::InheritedContextBaseline {
            compaction_token_limit: expected.model_auto_compact_token_limit,
            shake_threshold: None,
            shake_max_threshold_tokens: expected.auto_shake.max_threshold_tokens,
            shake_cold_resume: expected.auto_shake.cold_resume,
            shake_min_elidable_percent: expected.auto_shake.min_elidable_percent,
            shake_min_savings_tokens: expected.auto_shake.min_savings_tokens,
            compaction_scope: expected.model_auto_compact_token_limit_scope,
            post_turn_compaction_percent: expected.model_post_turn_compact_threshold_percent,
            child_reduction_enabled: expected.subagent_context_reduction.enabled,
            child_reduction_threshold_tokens: i64::try_from(
                expected.subagent_context_reduction.threshold_tokens,
            )
            .unwrap(),
            overrides: Default::default(),
        }),
    });
    expected.context_settings_from_spawn = true;
    expected.model_auto_compact_token_limit = Some(272_000);
    expected.auto_shake.max_threshold_tokens = Some(272_000);
    expected.developer_instructions = turn.developer_instructions.clone();
    #[allow(deprecated)]
    {
        expected.cwd = turn.cwd.clone();
    }
    expected
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");
    assert_eq!(config, expected);
}

/// Spawned subagents must inherit `[auto_shake]` so they take the same
/// pre-sampling auto-shake path as their parent. `build_agent_shared_config`
/// clones the parent config wholesale and only refreshes runtime-owned fields,
/// so this asserts the setting is not among the fields it resets.
#[tokio::test]
async fn build_agent_spawn_config_inherits_auto_shake() {
    let (_session, mut turn) = make_session_and_context().await;
    let parent = Arc::make_mut(&mut turn.config);
    parent.auto_shake = crate::config::AutoShakeConfig {
        thread_overrides: Default::default(),
        threshold: Some(codex_config::config_toml::AutoShakeThresholdToml::Percent(
            42,
        )),
        min_elidable_percent: Some(7),
        min_savings_tokens: None,
        models: std::collections::BTreeMap::from([(
            "gpt-6-astra".to_string(),
            crate::config::AutoShakeModelConfig {
                threshold: Some(codex_config::config_toml::AutoShakeThresholdToml::Percent(
                    71,
                )),
                min_elidable_percent: None,
            },
        )]),
        cold_resume: Some(false),
        cache_ttl: Some(codex_config::config_toml::AutoShakeDurationToml(1_800)),
        providers: std::collections::BTreeMap::from([(
            "openai".to_string(),
            crate::config::AutoShakeProviderConfig {
                cache_ttl: Some(codex_config::config_toml::AutoShakeDurationToml(120)),
            },
        )]),
        max_threshold_tokens: None,
    };
    let mut expected = parent.auto_shake.clone();
    expected.max_threshold_tokens = Some(272_000);
    let base_instructions = BaseInstructions {
        text: "base".to_string(),
        provenance: None,
    };

    let config =
        build_agent_spawn_config(&base_instructions, &StepContext::for_test(Arc::new(turn)))
            .expect("spawn config");

    assert_eq!(config.auto_shake, expected);
}

#[tokio::test]
async fn child_agents_inherit_thread_routing_when_parent_overrides_it_for_one_turn() {
    let home = tempfile::tempdir().expect("create test home");
    let (session, _, _events) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("test"),
        Vec::new(),
        home.path(),
        codex_protocol::protocol::SessionSource::Exec,
        |config| config.code_mode.direct_only_tool_namespaces = vec!["thread_tools".into()],
    )
    .await;
    let turn = session
        .new_turn_with_default_settings(
            "parent-turn".into(),
            crate::session::turn_context::NewTurnContextOptions {
                direct_only_tool_namespaces: Some(vec!["user_message".into()]),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        turn.config.code_mode.direct_only_tool_namespaces,
        ["user_message"]
    );
    let resumed = build_agent_resume_config(&turn).expect("resume config");
    let step = StepContext::for_test(turn);
    let spawned =
        build_agent_spawn_config(&BaseInstructions::default(), &step).expect("spawn config");
    for config in [spawned, resumed] {
        assert_eq!(
            config.code_mode.direct_only_tool_namespaces,
            ["thread_tools"]
        );
    }
}

#[tokio::test]
async fn build_agent_resume_config_clears_base_instructions() {
    let (_session, mut turn) = make_session_and_context().await;
    let mut base_config = (*turn.config).clone();
    base_config.base_instructions = Some("caller-base".to_string());
    base_config.base_instructions_provenance = Some(BaseInstructionsProvenance::Model {
        model: turn.model_info().slug.clone(),
    });
    turn.config = Arc::new(base_config);
    Arc::make_mut(&mut turn.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");
    let environment_permission_profile =
        if turn.permission_profile() == PermissionProfile::read_only() {
            PermissionProfile::workspace_write()
        } else {
            PermissionProfile::read_only()
        };
    let TurnEnvironmentState::Ready(environment) = turn
        .initial_environments
        .environments
        .first_mut()
        .expect("parent environment should exist")
    else {
        panic!("parent environment should be ready");
    };
    environment.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(environment_permission_profile);

    let config = build_agent_resume_config(&turn).expect("resume config");

    let mut expected = (*turn.config).clone();
    expected.base_instructions = None;
    expected.base_instructions_provenance = None;
    expected.model = Some(turn.model_info().slug.clone());
    expected.model_provider = turn.provider.info().clone();
    expected.model_reasoning_effort = turn.reasoning_effort().cloned();
    expected.model_reasoning_summary = Some(turn.reasoning_summary());
    expected.context_settings = Some(codex_protocol::context_settings::ContextSettingsState {
        overrides: Default::default(),
        inherited: Some(codex_protocol::context_settings::InheritedContextBaseline {
            compaction_token_limit: expected.model_auto_compact_token_limit,
            shake_threshold: None,
            shake_max_threshold_tokens: expected.auto_shake.max_threshold_tokens,
            shake_cold_resume: expected.auto_shake.cold_resume,
            shake_min_elidable_percent: expected.auto_shake.min_elidable_percent,
            shake_min_savings_tokens: expected.auto_shake.min_savings_tokens,
            compaction_scope: expected.model_auto_compact_token_limit_scope,
            post_turn_compaction_percent: expected.model_post_turn_compact_threshold_percent,
            child_reduction_enabled: expected.subagent_context_reduction.enabled,
            child_reduction_threshold_tokens: i64::try_from(
                expected.subagent_context_reduction.threshold_tokens,
            )
            .unwrap(),
            overrides: Default::default(),
        }),
    });
    expected.context_settings_from_spawn = true;
    expected.model_auto_compact_token_limit = Some(272_000);
    expected.auto_shake.max_threshold_tokens = Some(272_000);
    expected.developer_instructions = turn.developer_instructions.clone();
    #[allow(deprecated)]
    {
        expected.cwd = turn.cwd.clone();
    }
    expected
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("approval policy set");
    assert_eq!(config, expected);
}

/// Agent paths spawned under the root for the ancestor-wake tests, parents first.
const WAKE_TREE_PATHS: [&str; 4] = [
    "/root/lead",
    "/root/lead/worker",
    "/root/lead/worker/helper",
    "/root/peer",
];

fn wake_tree_source(parent_thread_id: ThreadId, path: &AgentPath) -> SessionSource {
    let depth = i32::try_from(path.as_str().matches('/').count() - 1).expect("depth fits i32");
    SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id,
        depth,
        agent_path: Some(path.clone()),
        agent_nickname: None,
        agent_role: None,
    })
}

/// A tree of `/root` plus [`WAKE_TREE_PATHS`], with `session` and `turn` acting as `sender`.
struct WakeTree {
    manager: ThreadManager,
    session: crate::session::session::Session,
    turn: TurnContext,
    threads: HashMap<AgentPath, ThreadId>,
}

impl WakeTree {
    async fn new(
        sender: &str,
        configure: impl FnOnce(&mut crate::config::MultiAgentV2Config),
    ) -> Self {
        let (mut session, mut turn) = make_session_and_context().await;
        let manager = thread_manager();
        let mut config = (*turn.config).clone();
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("test config should allow feature update");
        config.multi_agent_v2.max_concurrent_threads_per_session = WAKE_TREE_PATHS.len() + 1;
        configure(&mut config.multi_agent_v2);
        set_turn_config(&mut turn, config);
        let root = manager
            .start_thread(StartThreadOptions::new((*turn.config).clone()))
            .await
            .expect("root thread should start");
        set_agent_control(&mut session, manager.agent_control());
        session.thread_id = root.thread_id;

        let mut threads = HashMap::from([(AgentPath::root(), root.thread_id)]);
        let mut parents = HashMap::new();
        for path in WAKE_TREE_PATHS {
            let path = AgentPath::try_from(path).expect("agent path");
            let (parent, _) = path.as_str().rsplit_once('/').expect("child path");
            let parent_thread_id = threads[&AgentPath::try_from(parent).expect("parent path")];
            let thread_id = session
                .services
                .local_agent_runtime
                .control(session.session_id())
                .spawn_agent_with_metadata(
                    (*turn.config).clone(),
                    vec![ResolvedUserInput::text(format!("initial task for {path}"))],
                    wake_tree_source(parent_thread_id, &path),
                    crate::agent::types::SpawnAgentOptions::default(),
                )
                .await
                .expect("agent spawn should succeed")
                .thread_id;
            parents.insert(path.clone(), parent_thread_id);
            threads.insert(path, thread_id);
        }

        let sender_path = AgentPath::try_from(sender).expect("sender path");
        session.thread_id = threads[&sender_path];
        if !sender_path.is_root() {
            turn.session_source = wake_tree_source(parents[&sender_path], &sender_path);
        }
        Self {
            manager,
            session,
            turn,
            threads,
        }
    }
}

/// Mail `author` sent to the agent at `recipient` in a [`WakeTree`].
fn delivered_mail(
    manager: &ThreadManager,
    threads: &HashMap<AgentPath, ThreadId>,
    author: &str,
    recipient: &str,
) -> Vec<InterAgentCommunication> {
    let author = AgentPath::try_from(author).expect("author path");
    let recipient = threads[&AgentPath::try_from(recipient).expect("recipient path")];
    manager
        .captured_ops()
        .into_iter()
        .filter_map(|(thread_id, op)| match op {
            Op::InterAgentCommunication { communication, .. }
                if thread_id == recipient && communication.author == author =>
            {
                Some(communication)
            }
            _ => None,
        })
        .collect()
}

/// Runs one V2 message tool call from `sender` in a tree of `/root` plus [`WAKE_TREE_PATHS`].
/// Returns the tool result and the mail the `target_path` agent received from `sender`.
async fn call_message_tool_in_wake_tree(
    tool: &str,
    sender: &str,
    target: &str,
    target_path: &str,
    sibling_wake: bool,
) -> (
    Result<String, FunctionCallError>,
    Vec<InterAgentCommunication>,
) {
    call_message_tool_in_configured_wake_tree(tool, sender, target, target_path, |config| {
        config.sibling_wake = sibling_wake;
    })
    .await
}

async fn call_message_tool_in_configured_wake_tree(
    tool: &str,
    sender: &str,
    target: &str,
    target_path: &str,
    configure: impl FnOnce(&mut crate::config::MultiAgentV2Config),
) -> (
    Result<String, FunctionCallError>,
    Vec<InterAgentCommunication>,
) {
    let WakeTree {
        manager,
        session,
        turn,
        threads,
    } = WakeTree::new(sender, configure).await;
    let payload = function_payload(json!({ "target": target, "message": "please look at this" }));
    let invocation = invocation(Arc::new(session), Arc::new(turn), tool, payload);
    let result = match tool {
        "followup_task" => FollowupTaskHandlerV2.handle(invocation).await,
        "send_message" => SendMessageHandlerV2.handle(invocation).await,
        _ => panic!("unexpected tool {tool}"),
    }
    .map(|output| expect_text_output(output).0);
    let delivered = delivered_mail(&manager, &threads, sender, target_path);
    (result, delivered)
}

#[test_case::test_case("/root", "/root/lead/worker/helper", "/root/lead/worker/helper"; "root to grandchild")]
#[test_case::test_case("/root/lead", "worker", "/root/lead/worker"; "parent to child by relative path")]
#[test_case::test_case("/root/lead", "/root/lead/worker/helper", "/root/lead/worker/helper"; "grandparent to grandchild")]
#[tokio::test]
async fn multi_agent_v2_followup_task_from_ancestor_starts_turn(
    sender: &str,
    target: &str,
    target_path: &str,
) {
    let (result, delivered) = call_message_tool_in_wake_tree(
        "followup_task",
        sender,
        target,
        target_path,
        /*sibling_wake*/ false,
    )
    .await;

    assert_eq!(
        result,
        Ok(
            "Follow-up accepted for turn processing; this does not confirm startup or completion."
                .to_string()
        )
    );
    assert_eq!(
        delivered
            .iter()
            .map(|communication| communication.trigger_turn)
            .collect::<Vec<_>>(),
        vec![true]
    );
}

#[test_case::test_case("/root/peer", "/root/lead"; "sibling")]
#[test_case::test_case("/root/peer", "/root/lead/worker"; "cousin")]
#[test_case::test_case("/root/lead/worker/helper", "/root/lead/worker"; "child to parent")]
#[test_case::test_case("/root/lead/worker/helper", "/root/lead"; "grandchild to grandparent")]
#[tokio::test]
async fn multi_agent_v2_followup_task_from_non_ancestor_is_rejected(sender: &str, target: &str) {
    // Typed reports reject messages to ancestors first; this covers the ancestor-wake rule alone.
    let (result, delivered) = call_message_tool_in_configured_wake_tree(
        "followup_task",
        sender,
        target,
        target,
        |config| config.typed_reports = false,
    )
    .await;

    assert_eq!(
        result,
        Err(FunctionCallError::RespondToModel(format!(
            "Only an ancestor (parent, grandparent, or root) can start a turn in `{target}`. Use \
             send_message to queue a note it will see at its next turn."
        )))
    );
    assert_eq!(delivered, Vec::new());
}

#[tokio::test]
async fn multi_agent_v2_sibling_send_message_queues_without_turn() {
    let (result, delivered) = call_message_tool_in_wake_tree(
        "send_message",
        "/root/peer",
        "/root/lead",
        "/root/lead",
        /*sibling_wake*/ false,
    )
    .await;

    assert_eq!(
        result,
        Ok("Message accepted into the agent's queue. Only its ancestors can start a turn in it, so it reads this while active or on its next turn.".to_string())
    );
    assert_eq!(
        delivered
            .iter()
            .map(|communication| communication.trigger_turn)
            .collect::<Vec<_>>(),
        vec![false]
    );
}

#[tokio::test]
async fn multi_agent_v2_sibling_wake_restores_sibling_followup() {
    let (result, delivered) = call_message_tool_in_wake_tree(
        "followup_task",
        "/root/peer",
        "/root/lead",
        "/root/lead",
        /*sibling_wake*/ true,
    )
    .await;

    assert_eq!(
        result,
        Ok(
            "Follow-up accepted for turn processing; this does not confirm startup or completion."
                .to_string()
        )
    );
    assert_eq!(
        delivered
            .iter()
            .map(|communication| communication.trigger_turn)
            .collect::<Vec<_>>(),
        vec![true]
    );
}

#[test_case::test_case("send_message", "/root/lead/worker", "/root/lead"; "message to parent")]
#[test_case::test_case("followup_task", "/root/lead/worker", "/root/lead"; "followup to parent")]
#[test_case::test_case("send_message", "/root/lead/worker/helper", "/root"; "message to root")]
#[test_case::test_case("followup_task", "/root/lead/worker/helper", "/root/lead"; "followup to grandparent")]
#[tokio::test]
async fn multi_agent_v2_typed_reports_reject_messages_to_ancestors(
    tool: &str,
    sender: &str,
    target: &str,
) {
    let (result, delivered) =
        call_message_tool_in_wake_tree(tool, sender, target, target, /*sibling_wake*/ false).await;

    assert_eq!(
        result,
        Err(FunctionCallError::RespondToModel(
            crate::agent::control::ANCESTOR_MESSAGE_REJECTION.to_string()
        ))
    );
    assert_eq!(delivered, Vec::new());
}

#[tokio::test]
async fn multi_agent_v2_typed_reports_opt_out_restores_messages_to_parent() {
    let (result, delivered) = call_message_tool_in_configured_wake_tree(
        "send_message",
        "/root/lead/worker",
        "/root/lead",
        "/root/lead",
        |config| config.typed_reports = false,
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        delivered
            .iter()
            .map(|communication| communication.trigger_turn)
            .collect::<Vec<_>>(),
        vec![false]
    );
}

/// Calls `report_to_parent` as `sender` after the given ancestors each sent it one queued message.
async fn record_report_questions(
    session: &crate::session::session::Session,
    turn: &TurnContext,
    sender: &str,
    questions_from: &[&str],
) {
    let sender_path = AgentPath::try_from(sender).expect("sender path");
    for author in questions_from {
        let mut question = InterAgentCommunication::new(
            AgentPath::try_from(*author).expect("author path"),
            sender_path.clone(),
            Vec::new(),
            "what did you find so far?".to_string(),
            /*trigger_turn*/ false,
        );
        session
            .record_inter_agent_communication(turn, turn.model_info(), question.clone())
            .await;
        // Follow-up tasks are assignments, answered by the final report, not answer credits.
        question.trigger_turn = true;
        session
            .record_inter_agent_communication(turn, turn.model_info(), question)
            .await;
    }
}

async fn call_report_in_wake_tree(
    sender: &str,
    questions_from: &[&str],
    reports: &[serde_json::Value],
) -> (
    Vec<Result<String, FunctionCallError>>,
    Arc<TurnContext>,
    ThreadManager,
    HashMap<AgentPath, ThreadId>,
) {
    let WakeTree {
        manager,
        session,
        turn,
        threads,
    } = WakeTree::new(sender, |_| {}).await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    record_report_questions(&session, &turn, sender, questions_from).await;
    let mut results = Vec::new();
    for report in reports {
        let invocation = invocation(
            Arc::clone(&session),
            Arc::clone(&turn),
            crate::tools::handlers::multi_agents_spec::REPORT_TOOL_NAME,
            function_payload(report.clone()),
        );
        results.push(
            crate::tools::handlers::multi_agents_v2::ReportHandler
                .handle(invocation)
                .await
                .map(|output| expect_text_output(output).0),
        );
    }
    (results, turn, manager, threads)
}

#[test]
fn multi_agent_v2_report_answer_requires_an_ancestor_question() {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_requires_an_ancestor_question",
        move || async move {
            let answer = json!({ "kind": "answer", "message": "halfway there" });
            let (results, _turn, manager, threads) =
                call_report_in_wake_tree("/root/lead/worker", &[], &[answer]).await;

            assert_eq!(
                results,
                vec![Err(FunctionCallError::RespondToModel(
                    "report_to_parent(kind=\"answer\") only replies to a message an ancestor sent you, and no ancestor message is waiting for an answer. Do not send progress reports: use report_to_parent(kind=\"blocked\") if you need instructions to continue, or report_to_parent(kind=\"final\") when your task is done.".to_string()
                ))]
            );
            assert_eq!(
                delivered_mail(&manager, &threads, "/root/lead/worker", "/root/lead"),
                Vec::new()
            );
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test_case::test_case("/root/lead/worker", "/root/lead"; "child answers parent")]
#[test_case::test_case("/root/lead/worker/helper", "/root/lead"; "grandchild answers grandparent")]
#[test_case::test_case("/root/lead/worker/helper", "/root"; "grandchild answers root")]
fn multi_agent_v2_report_answer_spends_one_credit_per_ancestor_question(
    sender: &'static str,
    asker: &'static str,
) {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_spends_one_credit_per_ancestor_question",
        move || async move {
            let answer = json!({ "kind": "answer", "message": "found the config loader" });
            let (results, _turn, manager, threads) =
                call_report_in_wake_tree(sender, &[asker], &[answer.clone(), answer]).await;

            assert_eq!(
                results[0],
                Ok(format!(
                    "Answer delivered to `{asker}`. Continue your task."
                ))
            );
            assert!(
                matches!(&results[1], Err(FunctionCallError::RespondToModel(message)) if message.contains("no ancestor message is waiting")),
                "{:?}",
                results[1]
            );
            let delivered = delivered_mail(&manager, &threads, sender, asker);
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0].recipient.as_str(), asker);
            // A non-root ancestor that asked and went idle is woken by the answer.
            if asker != "/root" {
                assert!(delivered[0].trigger_turn);
            }
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test_case::test_case("/root", "/root/lead"; "select root after parent asked first")]
#[test_case::test_case("/root/lead", "/root"; "select parent after root asked first")]
fn multi_agent_v2_report_answer_selects_one_of_two_ancestors(
    first: &'static str,
    second: &'static str,
) {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_selects_one_of_two_ancestors",
        move || async move {
            let (results, _turn, manager, threads) = call_report_in_wake_tree(
                "/root/lead/worker",
                &[second, first],
                &[
                    json!({ "kind": "answer", "message": "selected answer", "to": first }),
                    json!({ "kind": "answer", "message": "FIFO answer" }),
                ],
            )
            .await;

            assert_eq!(
                results,
                vec![
                    Ok(format!(
                        "Answer delivered to `{first}`. Continue your task."
                    )),
                    Ok(format!(
                        "Answer delivered to `{second}`. Continue your task."
                    )),
                ]
            );
            for (asker, message) in [(first, "selected answer"), (second, "FIFO answer")] {
                let delivered = delivered_mail(&manager, &threads, "/root/lead/worker", asker);
                assert_eq!(delivered.len(), 1);
                assert_eq!(delivered[0].recipient.as_str(), asker);
                assert_eq!(
                    delivered[0].content,
                    format!(
                        "Message Type: ANSWER\nTask name: {asker}\nSender: /root/lead/worker\nPayload:\n{message}"
                    )
                );
            }
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test]
fn multi_agent_v2_report_answer_preserves_fifo_and_repeated_questions() {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_preserves_fifo_and_repeated_questions",
        move || async move {
            let answer = json!({ "kind": "answer", "message": "answer" });
            let (results, _turn, manager, threads) = call_report_in_wake_tree(
                "/root/lead/worker",
                &["/root/lead", "/root", "/root/lead"],
                &[answer.clone(), answer.clone(), answer.clone(), answer],
            )
            .await;

            for (result, ancestor) in results.iter().zip(["/root/lead", "/root", "/root/lead"]) {
                assert_eq!(
                    result,
                    &Ok(format!(
                        "Answer delivered to `{ancestor}`. Continue your task."
                    ))
                );
            }
            assert!(
                matches!(&results[3], Err(FunctionCallError::RespondToModel(message)) if message.contains("no ancestor message is waiting"))
            );
            assert_eq!(
                delivered_mail(&manager, &threads, "/root/lead/worker", "/root/lead").len(),
                2
            );
            assert_eq!(
                delivered_mail(&manager, &threads, "/root/lead/worker", "/root").len(),
                1
            );
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test]
fn multi_agent_v2_report_answer_invalid_or_exhausted_target_preserves_other_credits() {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_invalid_or_exhausted_target_preserves_other_credits",
        move || async move {
            let answer = |target| json!({ "kind": "answer", "message": "answer", "to": target });
            let (results, _turn, manager, threads) = call_report_in_wake_tree(
                "/root/lead/worker",
                &["/root/lead", "/root"],
                &[
                    answer("not a path"),
                    answer("/root/other"),
                    answer("/root/lead/worker"),
                    answer("/root/lead/worker/helper"),
                    answer("/root"),
                    answer("/root"),
                    answer("/root/lead"),
                ],
            )
            .await;

            for result in &results[..4] {
                assert!(
                    matches!(result, Err(FunctionCallError::RespondToModel(message)) if message.contains("must be an ancestor agent path")),
                    "{result:?}"
                );
            }
            assert_eq!(
                results[4],
                Ok("Answer delivered to `/root`. Continue your task.".to_string())
            );
            assert_eq!(
                results[5],
                Err(FunctionCallError::RespondToModel(
                    "No unanswered ancestor message from `/root`; no answer credit was consumed."
                        .to_string()
                ))
            );
            assert_eq!(
                results[6],
                Ok("Answer delivered to `/root/lead`. Continue your task.".to_string())
            );
            for ancestor in ["/root", "/root/lead"] {
                assert_eq!(
                    delivered_mail(&manager, &threads, "/root/lead/worker", ancestor).len(),
                    1
                );
            }
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test]
fn multi_agent_v2_report_answer_failed_delivery_restores_selected_credit() {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_failed_delivery_restores_selected_credit",
        move || async move {
            let sender = "/root/lead/worker";
            let WakeTree {
                manager,
                session,
                turn,
                threads,
            } = WakeTree::new(sender, |_| {}).await;
            record_report_questions(&session, &turn, sender, &["/root", "/root/lead"]).await;
            // The ancestor can close after its question was recorded but before the answer is delivered.
            session.services.agent_control
                .close_v2_agent(threads[&AgentPath::try_from("/root/lead").expect("parent")])
                .await
                .expect("close ancestor");
            let session = Arc::new(session);
            let turn = Arc::new(turn);
            let answer = json!({ "kind": "answer", "message": "answer", "to": "/root/lead" });
            for _ in 0..2 {
                let result = crate::tools::handlers::multi_agents_v2::ReportHandler
                    .handle(invocation(
                        Arc::clone(&session),
                        Arc::clone(&turn),
                        crate::tools::handlers::multi_agents_spec::REPORT_TOOL_NAME,
                        function_payload(answer.clone()),
                    ))
                    .await;
                assert!(
                    matches!(result, Err(FunctionCallError::RespondToModel(ref message)) if message.contains("is closed"))
                );
            }
            // A failed selected delivery stays retryable and leaves the older root question first.
            for ancestor in ["/root", "/root/lead"] {
                let credit = session.take_answer_credit(None).expect("restored credit");
                assert_eq!(credit.ancestor().as_str(), ancestor);
                credit.commit();
                assert!(delivered_mail(&manager, &threads, sender, ancestor).is_empty());
            }
            assert!(session.take_answer_credit(None).is_none());
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test]
fn multi_agent_v2_report_answer_cancelled_delivery_restores_selected_credit() {
    run_test_with_large_stack(
        "multi_agent_v2_report_answer_cancelled_delivery_restores_selected_credit",
        move || async move {
            let sender = "/root/lead/worker";
            let WakeTree {
                manager,
                session,
                turn,
                threads,
            } = WakeTree::new(sender, |_| {}).await;
            record_report_questions(&session, &turn, sender, &["/root", "/root/lead"]).await;
            let parent = AgentPath::try_from("/root/lead").expect("parent");
            let ancestor = manager
                .get_thread(threads[&parent])
                .await
                .expect("ancestor runtime");
            // Hold the delivery admission gate so cancellation happens after credit selection, before send.
            let gate = Arc::clone(&ancestor.residency_gate).write_owned().await;
            let session = Arc::new(session);
            let turn = Arc::new(turn);
            let answer =
                json!({ "kind": "answer", "message": "selected answer", "to": "/root/lead" });
            let mut delivery =
                crate::tools::handlers::multi_agents_v2::ReportHandler.handle(invocation(
                    Arc::clone(&session),
                    Arc::clone(&turn),
                    crate::tools::handlers::multi_agents_spec::REPORT_TOOL_NAME,
                    function_payload(answer.clone()),
                ));
            assert!(futures::poll!(&mut delivery).is_pending());
            assert!(session.take_answer_credit(Some(&parent)).is_none());
            drop(delivery);
            drop(gate);

            for (report, expected) in [
                (answer, "/root/lead"),
                (
                    json!({ "kind": "answer", "message": "FIFO answer" }),
                    "/root",
                ),
            ] {
                let result = crate::tools::handlers::multi_agents_v2::ReportHandler
                    .handle(invocation(
                        Arc::clone(&session),
                        Arc::clone(&turn),
                        crate::tools::handlers::multi_agents_spec::REPORT_TOOL_NAME,
                        function_payload(report),
                    ))
                    .await
                    .map(|output| expect_text_output(output).0);
                assert_eq!(
                    result,
                    Ok(format!(
                        "Answer delivered to `{expected}`. Continue your task."
                    ))
                );
                assert_eq!(
                    delivered_mail(&manager, &threads, sender, expected).len(),
                    1
                );
            }
            assert!(session.take_answer_credit(None).is_none());
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test_case::test_case("final", "Final report recorded. Your turn ends now."; "final report")]
#[test_case::test_case("blocked", "Blocked report recorded. Your turn ends now; your parent will send instructions."; "blocked report")]
fn multi_agent_v2_report_records_one_terminal_report_per_turn(
    kind: &'static str,
    output: &'static str,
) {
    run_test_with_large_stack(
        "multi_agent_v2_report_records_one_terminal_report_per_turn",
        move || async move {
            let report =
                json!({ "kind": kind, "message": "the result", "to": "ignored for terminal reports" });
            let (results, turn, manager, threads) =
                call_report_in_wake_tree("/root/lead/worker/helper", &[], &[report.clone(), report]).await;

            assert_eq!(results[0], Ok(output.to_string()));
            assert_eq!(
                results[1],
                Err(FunctionCallError::RespondToModel(
                    "You already reported this turn; your turn ends after this step.".to_string()
                ))
            );
            let pending = turn
                .extension_data
                .get::<crate::session::typed_reports::PendingTerminalReport>()
                .expect("pending terminal report");
            assert_eq!(pending.message, "the result");
            assert_eq!(
                pending.kind == crate::session::typed_reports::TerminalReportKind::Blocked,
                kind == "blocked"
            );
            // Terminal reports travel with the turn's end, not as mail.
            assert_eq!(
                delivered_mail(
                    &manager,
                    &threads,
                    "/root/lead/worker/helper",
                    "/root/lead/worker"
                ),
                Vec::new()
            );
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}

#[test]
fn multi_agent_v2_report_is_rejected_for_the_root() {
    run_test_with_large_stack(
        "multi_agent_v2_report_is_rejected_for_the_root",
        move || async move {
            let report = json!({ "kind": "final", "message": "done" });
            let (results, turn, _manager, _threads) =
                call_report_in_wake_tree("/root", &[], &[report]).await;

            assert_eq!(
                results,
                vec![Err(FunctionCallError::RespondToModel(
                    "report_to_parent is only available to subagents with typed reports enabled."
                        .to_string()
                ))]
            );
            assert!(
                turn.extension_data
                    .get::<crate::session::typed_reports::PendingTerminalReport>()
                    .is_none()
            );
            Ok(())
        },
    )
    .expect("report test should pass on its dedicated runtime");
}
