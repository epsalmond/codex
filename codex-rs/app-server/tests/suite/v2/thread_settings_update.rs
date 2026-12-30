use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use app_test_support::write_models_cache;
use codex_app_server_protocol::ApprovalsReviewer;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SandboxMode;
use codex_app_server_protocol::SandboxPolicy;
use codex_app_server_protocol::ThreadEnvironment;
use codex_app_server_protocol::ThreadForkParams;
use codex_app_server_protocol::ThreadForkResponse;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadSettingsUpdateResponse;
use codex_app_server_protocol::ThreadSettingsUpdatedNotification;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::ThreadUnsubscribeStatus;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use codex_core::test_support::all_model_presets;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::Settings;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_absolute_path::test_support::PathExt;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const INVALID_REQUEST_ERROR_CODE: i64 = -32600;

/// Selection-only changes are observable after acknowledgment, including attaching and clearing.
#[tokio::test]
async fn environments_attach_replace_preserve_and_clear_without_inference() -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;
    std::fs::write(
        codex_home.path().join("environments.toml"),
        r#"
[[environments]]
id = "remote-a"
url = "ws://127.0.0.1:1"
[[environments]]
id = "remote-b"
url = "ws://127.0.0.1:2"
"#,
    )?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        "allowed_approval_policies = [\"never\"]\n",
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        // This test owns environments.toml and starts with no selected executor.
        .without_auto_env()
        .build_initialized()
        .await?;
    let request_id = mcp
        .send_thread_start_request(ThreadStartParams {
            cwd: Some(codex_home.path().to_string_lossy().into_owned()),
            environments: Some(Vec::new()),
            ..Default::default()
        })
        .await?;
    let started: ThreadStartResponse = mcp.read_response(request_id).await?;
    let environment_a = ThreadEnvironment {
        environment_id: "remote-a".to_string(),
        cwd: started.cwd.clone(),
        runtime_workspace_roots: vec![started.cwd.clone()],
    };
    let environment_b = ThreadEnvironment {
        environment_id: "remote-b".to_string(),
        ..environment_a.clone()
    };
    let rejected_id = mcp
        .send_raw_request(
            "thread/settings/update",
            Some(json!({
                "threadId": started.thread.id,
                "environments": [environment_a],
                "approvalPolicy": "on-request",
            })),
        )
        .await?;
    let rejected = mcp
        .read_stream_until_error_message(RequestId::Integer(rejected_id))
        .await?;
    assert_eq!(rejected.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(rejected.error.message.contains("approval_policy"));
    let read_id = mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id: started.thread.id.clone(),
            include_turns: false,
        })
        .await?;
    let read: ThreadReadResponse = mcp.read_response(read_id).await?;
    assert_eq!(read.thread.environments, Some(Vec::new()));

    for (mut params, expected, changed) in [
        (
            json!({"environments": [environment_a]}),
            vec![environment_a],
            true,
        ),
        (
            json!({"environments": [environment_b]}),
            vec![environment_b.clone()],
            true,
        ),
        (
            json!({"environments": [environment_b]}),
            vec![environment_b.clone()],
            false,
        ),
        (json!({}), vec![environment_b.clone()], false),
        (json!({"environments": null}), vec![environment_b], false),
        (json!({"environments": []}), vec![], true),
    ] {
        params["threadId"] = json!(started.thread.id);
        let request_id = mcp
            .send_raw_request("thread/settings/update", Some(params))
            .await?;
        let _: ThreadSettingsUpdateResponse = mcp.read_response(request_id).await?;
        let read_id = mcp
            .send_thread_read_request(ThreadReadParams {
                thread_id: started.thread.id.clone(),
                include_turns: false,
            })
            .await?;
        let read: ThreadReadResponse = mcp.read_response(read_id).await?;
        assert_eq!(read.thread.environments, Some(expected.clone()));
        if changed {
            let updated = read_thread_settings_updated(&mut mcp).await?;
            assert_eq!(
                (
                    updated.thread_id,
                    updated.thread_settings.cwd,
                    updated.thread_settings.environments,
                ),
                (
                    started.thread.id.clone(),
                    started.cwd.clone(),
                    Some(expected.clone()),
                )
            );
        }
    }
    assert!(received_response_bodies(&server).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn disabled_plugin_ids_replace_preserve_and_clear_without_inference() -> Result<()> {
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let started = start_thread(&mut mcp).await?;
    assert_eq!(started.disabled_plugin_ids, Vec::<String>::new());

    for (mut params, expected) in [
        (
            json!({"disabledPluginIds": ["slack@openai", "notion@openai"]}),
            vec!["slack@openai", "notion@openai"],
        ),
        (
            json!({"disabledPluginIds": ["slack@openai"]}),
            vec!["slack@openai"],
        ),
        (json!({"model": "mock-model-2"}), vec!["slack@openai"]),
        (
            json!({"disabledPluginIds": null, "model": "mock-model-3"}),
            vec!["slack@openai"],
        ),
        (json!({"disabledPluginIds": []}), vec![]),
    ] {
        params["threadId"] = json!(started.thread.id);
        let request_id = mcp
            .send_raw_request("thread/settings/update", Some(params))
            .await?;
        let _: ThreadSettingsUpdateResponse =
            timeout(DEFAULT_TIMEOUT, mcp.read_response(request_id)).await??;
        let updated = read_thread_settings_updated(&mut mcp).await?;
        assert_eq!(updated.thread_settings.disabled_plugin_ids, expected);
    }
    assert!(received_response_bodies(&server).await?.is_empty());
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy, true; "cold legacy parent")]
#[test_case(ThreadHistoryMode::Legacy, false; "loaded legacy parent")]
#[test_case(ThreadHistoryMode::Paginated, true; "cold paginated parent")]
#[test_case(ThreadHistoryMode::Paginated, false; "loaded paginated parent")]
#[tokio::test]
async fn disabled_plugin_ids_restore_from_fork_boundary(
    history_mode: ThreadHistoryMode,
    restart_before_fork: bool,
) -> Result<()> {
    let server = create_mock_responses_server_sequence_unchecked(vec![
        create_final_assistant_message_sse_response("done")?,
        create_final_assistant_message_sse_response("done again")?,
    ])
    .await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let started = mcp
        .start_thread(ThreadStartParams {
            history_mode: Some(history_mode),
            ..Default::default()
        })
        .await?;
    let thread_id = started.thread.id;
    let initial_selection = vec!["slack@openai".to_string()];
    let first_turn = mcp
        .start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread_id.clone(),
            disabled_plugin_ids: Some(initial_selection.clone()),
            input: vec![V2UserInput::Text {
                text: "materialize the thread".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    assert_eq!(
        read_thread_settings_updated(&mut mcp)
            .await?
            .thread_settings
            .disabled_plugin_ids,
        initial_selection
    );
    let second_turn = mcp
        .start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread_id.clone(),
            input: vec![V2UserInput::Text {
                text: "continue beyond the fork cutoff".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    // Clearing after the second turn must not affect forks at an earlier boundary.
    let current_selection = Vec::<String>::new();
    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: thread_id.clone(),
            disabled_plugin_ids: Some(current_selection.clone()),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        read_thread_settings_updated(&mut mcp)
            .await?
            .thread_settings
            .disabled_plugin_ids,
        current_selection
    );
    if restart_before_fork {
        mcp.shutdown_gracefully().await?;
        mcp = TestAppServer::builder()
            .with_codex_home(codex_home.path())
            .build_initialized()
            .await?;
    }
    for (params, expected_selection) in [
        (
            ThreadForkParams {
                thread_id: thread_id.clone(),
                ..Default::default()
            },
            &current_selection,
        ),
        (
            ThreadForkParams {
                thread_id: thread_id.clone(),
                last_turn_id: Some(first_turn.turn.id.clone()),
                ..Default::default()
            },
            &initial_selection,
        ),
        (
            ThreadForkParams {
                thread_id: thread_id.clone(),
                before_turn_id: Some(second_turn.turn.id),
                ..Default::default()
            },
            &initial_selection,
        ),
        (
            ThreadForkParams {
                thread_id: thread_id.clone(),
                last_turn_id: Some(first_turn.turn.id),
                // Selection restoration must not depend on restoring permissions.
                approval_policy: Some(AskForApproval::Never),
                approvals_reviewer: Some(ApprovalsReviewer::User),
                sandbox: Some(SandboxMode::DangerFullAccess),
                ..Default::default()
            },
            &initial_selection,
        ),
    ] {
        let forked: ThreadForkResponse = mcp
            .request(|request_id| ClientRequest::ThreadFork { request_id, params })
            .await?;
        assert_eq!(&forked.disabled_plugin_ids, expected_selection);
    }
    let resumed: ThreadResumeResponse = mcp
        .request(|request_id| ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id,
                ..Default::default()
            },
        })
        .await?;
    assert_eq!(resumed.disabled_plugin_ids, current_selection);
    Ok(())
}

#[tokio::test]
async fn thread_settings_update_emits_notification_and_updates_future_turns() -> Result<()> {
    let server = create_mock_responses_server_sequence_unchecked(vec![
        create_final_assistant_message_sse_response("done")?,
    ])
    .await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;
    write_models_cache(codex_home.path()).await?;
    let (_, service_tier_id) = service_tier_model_and_tier_id()?;
    let model_id = all_model_presets()
        .iter()
        .find(|preset| preset.service_tiers.is_empty())
        .context("bundled model catalog should include a model without service tiers")?
        .id
        .clone();

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;

    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            collaboration_mode: Some(CollaborationMode {
                mode: ModeKind::Default,
                settings: Settings {
                    model: model_id.clone(),
                    reasoning_effort: None,
                    developer_instructions: None,
                },
            }),
            service_tier: Some(Some(service_tier_id.clone())),
            ..Default::default()
        },
    )
    .await?;
    assert!(
        received_response_bodies(&server).await?.is_empty(),
        "settings-only update should not start a model request"
    );

    let updated = read_thread_settings_updated(&mut mcp).await?;
    assert_eq!(updated.thread_id, thread.id);
    assert_eq!(updated.thread_settings.model, model_id);
    assert_eq!(
        updated.thread_settings.service_tier.as_deref(),
        Some(service_tier_id.as_str())
    );

    start_text_turn(&mut mcp, thread.id.clone()).await?;

    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    // Loaded metadata must come from live settings, even if stored metadata is stale.
    let state_db = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(codex_home.path().abs()),
        "mock_provider".to_string(),
    )
    .await?;
    let mut stored = state_db
        .get_thread(codex_protocol::ThreadId::from_string(&thread.id)?)
        .await?
        .expect("completed thread should be persisted");
    stored.model = Some("stored-model".to_string());
    stored.reasoning_effort = Some(ReasoningEffort::Low);
    state_db.upsert_thread(&stored).await?;

    let unsubscribe_id = mcp
        .send_thread_unsubscribe_request(ThreadUnsubscribeParams {
            thread_id: thread.id.clone(),
        })
        .await?;
    let unsubscribed: ThreadUnsubscribeResponse =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(unsubscribe_id)).await??;
    assert_eq!(unsubscribed.status, ThreadUnsubscribeStatus::Unsubscribed);

    for include_turns in [false, true] {
        let read_id = mcp
            .send_thread_read_request(ThreadReadParams {
                thread_id: thread.id.clone(),
                include_turns,
            })
            .await?;
        let read: ThreadReadResponse =
            timeout(DEFAULT_TIMEOUT, mcp.read_response(read_id)).await??;
        assert_eq!(read.thread.turns.len(), usize::from(include_turns));
        assert_eq!(
            (read.thread.model.as_deref(), read.thread.reasoning_effort),
            (Some(model_id.as_str()), None)
        );
    }
    let list_id = mcp
        .send_raw_request("thread/list", Some(json!({ "useStateDbOnly": true })))
        .await?;
    let listed: ThreadListResponse = timeout(DEFAULT_TIMEOUT, mcp.read_response(list_id)).await??;
    let listed = listed
        .data
        .iter()
        .find(|listed| listed.id == thread.id)
        .expect("loaded thread should be listed");
    assert_eq!(
        (listed.model.as_deref(), listed.reasoning_effort.clone()),
        (Some(model_id.as_str()), None)
    );
    let unsubscribe_id = mcp
        .send_thread_unsubscribe_request(ThreadUnsubscribeParams {
            thread_id: thread.id.clone(),
        })
        .await?;
    let unsubscribed: ThreadUnsubscribeResponse =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(unsubscribe_id)).await??;
    assert_eq!(unsubscribed.status, ThreadUnsubscribeStatus::NotSubscribed);

    let request_bodies = received_response_bodies(&server).await?;
    assert!(
        request_bodies.iter().any(|body| {
            body.get("model").and_then(Value::as_str) == Some(model_id.as_str())
                && body.get("service_tier").is_none()
        }),
        "future turn did not omit the unsupported service tier: {request_bodies:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn thread_settings_update_cwd_retargets_default_environment() -> Result<()> {
    let server = responses::start_mock_server().await;
    let body = responses::sse(vec![
        responses::ev_response_created("resp-1"),
        responses::ev_assistant_message("msg-1", "done"),
        responses::ev_completed("resp-1"),
    ]);
    let response_mock = responses::mount_sse_once(&server, body).await;
    let codex_home = TempDir::new()?;
    let initial_workspace = TempDir::new()?;
    let workspace = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let request_id = mcp
        .send_thread_start_request(ThreadStartParams {
            cwd: Some(initial_workspace.path().to_string_lossy().into_owned()),
            model: Some("mock-model".to_string()),
            ..Default::default()
        })
        .await?;
    let ThreadStartResponse { thread, .. } =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(request_id)).await??;

    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            cwd: Some(workspace.path().to_path_buf()),
            ..Default::default()
        },
    )
    .await?;
    let updated = read_thread_settings_updated(&mut mcp).await?;
    assert_eq!(updated.thread_settings.cwd.as_path(), workspace.path());

    start_text_turn(&mut mcp, thread.id).await?;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let environment_context = response_mock
        .single_request()
        .message_input_texts("user")
        .into_iter()
        .find(|text| text.starts_with("<environment_context>"))
        .context("environment context should be model visible")?;
    assert!(
        environment_context.contains(&format!(
            "<cwd>{}</cwd>",
            workspace.path().to_string_lossy()
        )),
        "default environment should use the updated cwd: {environment_context}"
    );
    assert!(
        environment_context.contains(&format!(
            "<workspace_roots><root>{}</root></workspace_roots>",
            workspace.path().to_string_lossy()
        )),
        "default workspace root should use the updated cwd: {environment_context}"
    );

    Ok(())
}

#[tokio::test]
async fn thread_settings_update_while_turn_is_active_emits_notification() -> Result<()> {
    let server = responses::start_mock_server().await;
    let first_response =
        responses::sse_response(create_final_assistant_message_sse_response("first done")?)
            .set_delay(Duration::from_secs(2));
    let _requests = responses::mount_response_sequence(&server, vec![first_response]).await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;
    start_text_turn(&mut mcp, thread.id.clone()).await?;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/started"),
    )
    .await??;

    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            model: Some("mock-model-4".to_string()),
            ..Default::default()
        },
    )
    .await?;

    let updated = read_thread_settings_updated(&mut mcp).await?;
    assert_eq!(updated.thread_id, thread.id);
    assert_eq!(updated.thread_settings.model, "mock-model-4");

    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    Ok(())
}

#[tokio::test]
async fn thread_settings_update_null_service_tier_uses_default() -> Result<()> {
    let server = create_mock_responses_server_sequence_unchecked(vec![
        create_final_assistant_message_sse_response("done")?,
    ])
    .await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;
    write_models_cache(codex_home.path()).await?;
    let (model_id, service_tier_id) = service_tier_model_and_tier_id()?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;

    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            model: Some(model_id.clone()),
            service_tier: Some(Some(service_tier_id.clone())),
            ..Default::default()
        },
    )
    .await?;

    let set_updated = read_thread_settings_updated(&mut mcp).await?;
    assert_eq!(set_updated.thread_id, thread.id);
    assert_eq!(
        set_updated.thread_settings.service_tier.as_deref(),
        Some(service_tier_id.as_str())
    );

    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            service_tier: Some(None),
            ..Default::default()
        },
    )
    .await?;

    let clear_updated = read_thread_settings_updated(&mut mcp).await?;
    assert_eq!(clear_updated.thread_id, thread.id);
    assert_eq!(clear_updated.thread_settings.model, model_id);
    assert_eq!(
        clear_updated.thread_settings.service_tier.as_deref(),
        Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE)
    );

    start_text_turn(&mut mcp, thread.id).await?;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let request_bodies = received_response_bodies(&server).await?;
    assert!(
        request_bodies.iter().any(|body| {
            body.get("model").and_then(Value::as_str) == Some(model_id.as_str())
                && body
                    .as_object()
                    .is_some_and(|object| !object.contains_key("service_tier"))
        }),
        "future turn did not clear service tier: {request_bodies:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn thread_settings_update_rejects_sandbox_policy_with_permissions() -> Result<()> {
    let server = create_mock_responses_server_sequence_unchecked(Vec::new()).await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;

    let request_id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread.id,
            sandbox_policy: Some(SandboxPolicy::DangerFullAccess),
            permissions: Some(":workspace".to_string()),
            ..Default::default()
        })
        .await?;
    let error: JSONRPCError = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(
        error.error.message,
        "`permissions` cannot be combined with `sandboxPolicy`"
    );
    Ok(())
}

#[tokio::test]
async fn permission_updates_respect_the_current_managed_catalog() -> Result<()> {
    let server = create_mock_responses_server_sequence_unchecked(vec![
        create_final_assistant_message_sse_response("done")?,
    ])
    .await;
    let home = TempDir::new()?;
    create_config_toml(home.path(), &server.uri())?;
    let requirements = home.path().join("requirements.toml");
    let reader =
        "default_permissions = ':read-only'\n[allowed_permission_profiles]\n':read-only' = true";
    std::fs::write(
        &requirements,
        format!("{reader}\n':danger-full-access' = true"),
    )?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let started = app
        .start_thread(ThreadStartParams {
            permissions: Some(":read-only".into()),
            ..Default::default()
        })
        .await?;
    let thread_id = started.thread.id;
    assert_eq!(
        started.sandbox,
        SandboxPolicy::ReadOnly {
            network_access: false
        }
    );

    // Revoke full access and allow workspace while the thread is open.
    std::fs::write(&requirements, format!("{reader}\n':workspace' = true"))?;
    for policy in [
        json!({"type": "dangerFullAccess"}),
        json!({"type": "readOnly", "networkAccess": true}),
        json!({"type": "workspaceWrite", "networkAccess": true}),
        json!({"type": "workspaceWrite", "writableRoots": [home.path().join("extra")]}),
    ] {
        let request = json!({
            "threadId": thread_id,
            "input": [{"type": "text", "text": "hello"}],
            "sandboxPolicy": policy
        });
        let id = app.send_request("turn/start", Some(request)).await?;
        let error = app
            .read_stream_until_error_message(RequestId::Integer(id))
            .await?;
        assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    }

    // Request a settings notification without selecting permissions again.
    let approval_update = ThreadSettingsUpdateParams {
        thread_id: thread_id.clone(),
        approval_policy: Some(AskForApproval::OnRequest),
        ..Default::default()
    };
    send_thread_settings_update(&mut app, approval_update).await?;
    let retained = read_thread_settings_updated(&mut app)
        .await?
        .thread_settings;
    assert_eq!(
        retained.active_permission_profile,
        started.active_permission_profile
    );
    assert_eq!(retained.sandbox_policy, started.sandbox);

    // A legacy client may echo the new environment's folders when it moves the chat.
    let mut environment = app.auto_env_params()?;
    let folder = app.auto_env()?.selection().cwd.join("new-workspace")?;
    environment.runtime_workspace_roots = Some(vec![folder.into()]);
    let request = json!({
        "threadId": thread_id,
        "input": [{"type": "text", "text": "hello"}],
        "environments": [environment],
        "sandboxPolicy": {"type": "workspaceWrite", "writableRoots": environment.runtime_workspace_roots}
    });
    let id = app.send_request("turn/start", Some(request)).await?;
    let _: TurnStartResponse = app.read_response(id).await?;
    let updated = read_thread_settings_updated(&mut app).await?;
    assert!(matches!(
        updated.thread_settings.sandbox_policy,
        SandboxPolicy::WorkspaceWrite {
            network_access: false,
            ..
        }
    ));
    app.read_stream_until_notification_message("turn/completed")
        .await?;

    let named_update = ThreadSettingsUpdateParams {
        thread_id: thread_id.clone(),
        permissions: Some(":workspace".into()),
        ..Default::default()
    };
    send_thread_settings_update(&mut app, named_update).await?;
    let named = read_thread_settings_updated(&mut app).await?;
    let active = named
        .thread_settings
        .active_permission_profile
        .context("expected named workspace")?;
    assert_eq!(active.id, ":workspace");
    // Replaying the response must not turn an implicit temp grant into an extra root.
    send_thread_settings_update(
        &mut app,
        ThreadSettingsUpdateParams {
            thread_id: thread_id.clone(),
            sandbox_policy: Some(updated.thread_settings.sandbox_policy),
            ..Default::default()
        },
    )
    .await?;
    // A remote Linux root must keep its spelling even on a macOS controller.
    if cfg!(unix) {
        let id = app
            .send_raw_request(
                "environment/add",
                Some(json!({
                    "environmentId":"remote-test", "execServerUrl":"ws://127.0.0.1:1",
                })),
            )
            .await?;
        let _: codex_app_server_protocol::EnvironmentAddResponse = app.read_response(id).await?;
        let remote = json!({"environmentId":"remote-test","cwd":"/repo","runtimeWorkspaceRoots":["/tmp/project"]});
        let mut params = ThreadSettingsUpdateParams {
            thread_id,
            environments: Some(vec![serde_json::from_value(remote)?]),
            ..Default::default()
        };
        send_thread_settings_update(&mut app, params.clone()).await?;
        let returned = loop {
            let settings = read_thread_settings_updated(&mut app)
                .await?
                .thread_settings;
            if settings
                .environments
                .as_ref()
                .is_some_and(|envs| envs.iter().any(|env| env.environment_id == "remote-test"))
            {
                break settings.sandbox_policy;
            }
        };
        assert_eq!(json!(returned)["writableRoots"], json!(["/tmp/project"]));
        params.environments = None;
        params.sandbox_policy = Some(returned);
        send_thread_settings_update(&mut app, params).await?;
    }
    Ok(())
}

#[tokio::test]
async fn turn_start_settings_override_emits_thread_settings_updated() -> Result<()> {
    let server = create_mock_responses_server_sequence_unchecked(vec![
        create_final_assistant_message_sse_response("done")?,
    ])
    .await;
    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("thread/started"),
    )
    .await??;

    let turn_request_id = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id.clone(),
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            }],
            model: Some("mock-model-3".to_string()),
            disabled_plugin_ids: Some(vec!["slack@openai".to_string()]),
            ..Default::default()
        })
        .await?;
    let TurnStartResponse { turn } =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(turn_request_id)).await??;
    assert!(!turn.id.is_empty());

    let updated = read_thread_settings_updated(&mut mcp).await?;
    assert_eq!(updated.thread_id, thread.id);
    assert_eq!(updated.thread_settings.model, "mock-model-3");
    assert_eq!(
        updated.thread_settings.disabled_plugin_ids,
        vec!["slack@openai"]
    );

    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    Ok(())
}

async fn send_thread_settings_update(
    mcp: &mut TestAppServer,
    params: ThreadSettingsUpdateParams,
) -> Result<()> {
    let request_id = mcp.send_thread_settings_update_request(params).await?;
    let _: ThreadSettingsUpdateResponse =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(request_id)).await??;
    Ok(())
}

async fn start_text_turn(mcp: &mut TestAppServer, thread_id: String) -> Result<()> {
    let turn_request_id = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id,
            input: vec![V2UserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let TurnStartResponse { turn } =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(turn_request_id)).await??;
    assert!(!turn.id.is_empty());
    Ok(())
}

async fn start_thread(mcp: &mut TestAppServer) -> Result<ThreadStartResponse> {
    let request_id = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            model: Some("mock-model".to_string()),
            ..Default::default()
        })
        .await?;
    timeout(DEFAULT_TIMEOUT, mcp.read_response(request_id)).await?
}

async fn read_thread_settings_updated(
    mcp: &mut TestAppServer,
) -> Result<ThreadSettingsUpdatedNotification> {
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_notification("thread/settings/updated"),
    )
    .await?
}

async fn received_response_bodies(server: &wiremock::MockServer) -> Result<Vec<Value>> {
    let requests = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?;
    let mut bodies = Vec::new();
    for request in requests {
        if request.url.path().ends_with("/responses") {
            bodies.push(request.body_json::<Value>()?);
        }
    }
    Ok(bodies)
}

fn service_tier_model_and_tier_id() -> Result<(String, String)> {
    let model = all_model_presets()
        .iter()
        .find(|preset| preset.show_in_picker && !preset.service_tiers.is_empty())
        .context("bundled model catalog should include a picker model with service tiers")?;
    Ok((model.id.clone(), model.service_tiers[0].id.clone()))
}

fn create_config_toml(codex_home: &std::path::Path, server_uri: &str) -> std::io::Result<()> {
    MockResponsesConfig::new(server_uri)
        .with_root_config("compact_prompt = \"compact\"\nmodel_auto_compact_token_limit = 200000")
        .with_provider_config("supports_websockets = false")
        .write(codex_home)
}

#[tokio::test]
async fn thread_settings_update_preserves_session_profiles() -> Result<()> {
    for (profile_on_disk, top_level_selection) in [(false, false), (true, false), (true, true)] {
        let home = TempDir::new()?;
        let profile = json!({"extends": ":read-only"});
        std::fs::write(
            home.path().join("config.toml"),
            if profile_on_disk {
                "default_permissions = ':read-only'\n[permissions.audit]\nextends = ':read-only'\n"
            } else {
                ""
            },
        )?;
        write_models_cache(home.path()).await?;
        let mut server = TestAppServer::builder()
            .with_codex_home(home.path())
            .build_initialized_with_timeout(DEFAULT_TIMEOUT)
            .await?;
        let mut config = std::collections::HashMap::from([
            ("default_permissions".to_string(), json!("audit")),
            ("features.guardian_approval".to_string(), json!(true)),
        ]);
        if !profile_on_disk {
            config.insert("permissions.audit".to_string(), profile);
        }
        if top_level_selection {
            config.remove("default_permissions");
        }
        let id = server
            .send_thread_start_request_with_auto_env(ThreadStartParams {
                model: Some("mock-model".to_string()),
                config: Some(config),
                permissions: top_level_selection.then(|| "audit".to_string()),
                ..Default::default()
            })
            .await?;
        let started: ThreadStartResponse =
            timeout(DEFAULT_TIMEOUT, server.read_response(id)).await??;
        let thread_id = started.thread.id;
        for profile_id in [":workspace", "audit"] {
            let id = server
                .send_thread_settings_update_request(ThreadSettingsUpdateParams {
                    thread_id: thread_id.clone(),
                    permissions: Some(profile_id.to_string()),
                    ..Default::default()
                })
                .await?;
            let _: ThreadSettingsUpdateResponse =
                timeout(DEFAULT_TIMEOUT, server.read_response(id)).await??;
            let applied: ThreadSettingsUpdatedNotification = timeout(
                DEFAULT_TIMEOUT,
                server.read_notification("thread/settings/updated"),
            )
            .await??;
            assert_eq!(
                applied
                    .thread_settings
                    .active_permission_profile
                    .unwrap()
                    .id,
                profile_id
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn thread_context_settings_read_update_and_reset_share_backend() -> Result<()> {
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::ThreadContextSettingsOverrides;
    use codex_app_server_protocol::ThreadContextSettingsReadParams;
    use codex_app_server_protocol::ThreadContextSettingsReadResponse;
    use codex_app_server_protocol::ThreadContextSettingsUpdate;
    use codex_app_server_protocol::ThreadShakeThreshold;

    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), "http://127.0.0.1:0/v1")?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let start_id = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            model: Some("mock-model".to_string()),
            ..Default::default()
        })
        .await?;
    let started: ThreadStartResponse =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(start_id)).await??;
    let thread_id = started.thread.id;

    // Initial read returns current policy with unavailable usage (does not fabricate usage).
    let initial: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: thread_id.clone(),
            },
        })
        .await?;
    assert_eq!(initial.applies_at, "next_uncaptured_request");
    assert_eq!(initial.usage, None);
    assert_eq!(initial.snapshot.captured_revision, None);
    assert!(!initial.snapshot.pending_next_request);

    // Patch context settings through thread/settings/update and observe notification + readback.
    let patch_id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Patch {
                overrides: ThreadContextSettingsOverrides {
                    shake_threshold: Some(ThreadShakeThreshold::Percent { percent: 45 }),
                    post_turn_compaction_percent: Some(65),
                    ..Default::default()
                },
            }),
            ..Default::default()
        })
        .await?;
    let _: ThreadSettingsUpdateResponse =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(patch_id)).await??;
    let applied = read_thread_settings_updated(&mut mcp).await?;
    let notified_ctx = applied
        .thread_settings
        .context_settings
        .expect("notification includes context settings snapshot");
    assert_eq!(
        notified_ctx.published_revision,
        initial.snapshot.published_revision + 1
    );
    assert_eq!(
        notified_ctx.policy.effective.shake_threshold,
        ThreadShakeThreshold::Percent { percent: 45 }
    );
    assert_eq!(
        notified_ctx.policy.effective.post_turn_compaction_percent,
        65
    );

    // Invalid patch is rejected without partial mutation.
    let invalid_id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Patch {
                overrides: ThreadContextSettingsOverrides {
                    shake_cold_resume: Some(false),
                    shake_threshold: Some(ThreadShakeThreshold::Percent { percent: 0 }),
                    ..Default::default()
                },
            }),
            ..Default::default()
        })
        .await?;
    let invalid_err = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(invalid_id)),
    )
    .await??;
    assert_eq!(invalid_err.error.code, INVALID_REQUEST_ERROR_CODE);

    // Reset restores baseline and leaves usage unavailable.
    let reset_id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Reset),
            ..Default::default()
        })
        .await?;
    let _: ThreadSettingsUpdateResponse =
        timeout(DEFAULT_TIMEOUT, mcp.read_response(reset_id)).await??;
    let _ = read_thread_settings_updated(&mut mcp).await?;

    let after: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: thread_id.clone(),
            },
        })
        .await?;
    assert_eq!(after.usage, None);
    assert_eq!(after.snapshot.policy, initial.snapshot.policy);
    assert_eq!(
        after.snapshot.published_revision,
        initial.snapshot.published_revision + 2
    );
    Ok(())
}

#[tokio::test]
async fn operator_v2_rpc_manages_loaded_v2_child_context_settings_while_blocking_direct_input()
-> Result<()> {
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_app_server_protocol::SubAgentActivityKind;
    use codex_app_server_protocol::ThreadContextSettingsOverrides;
    use codex_app_server_protocol::ThreadContextSettingsReadParams;
    use codex_app_server_protocol::ThreadContextSettingsReadResponse;
    use codex_app_server_protocol::ThreadContextSettingsUpdate;
    use codex_app_server_protocol::ThreadItemPayload;
    use codex_app_server_protocol::ThreadLoadedListParams;
    use codex_app_server_protocol::ThreadLoadedListResponse;
    use codex_app_server_protocol::ThreadRevertParams;
    use codex_app_server_protocol::ThreadShakePreviewParams;
    use codex_app_server_protocol::ThreadShakeThreshold;

    const DIRECT_INPUT_ERROR: &str =
        "direct app-server input is not allowed for multi-agent v2 sub-agents";
    const PARENT_PROMPT: &str = "spawn a worker for context settings rpc test";
    const CHILD_PROMPT: &str = "worker ready";
    const SPAWN_CALL_ID: &str = "spawn-call-context-settings-rpc";

    let server = responses::start_mock_server().await;
    let spawn_args = serde_json::to_string(&json!({
        "message": CHILD_PROMPT,
        "task_name": "worker",
    }))?;
    let body_contains = |req: &wiremock::Request, needle: &str| {
        std::str::from_utf8(&req.body).is_ok_and(|body| body.contains(needle))
    };
    let _parent_turn = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| body_contains(req, PARENT_PROMPT),
        responses::sse(vec![
            responses::ev_response_created("resp-parent-1"),
            responses::ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                "collaboration",
                "spawn_agent",
                &spawn_args,
            ),
            responses::ev_completed("resp-parent-1"),
        ]),
    )
    .await;
    let _child_turn = responses::mount_sse_once_match(
        &server,
        |req: &wiremock::Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return false;
            };
            body["input"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["type"] == "agent_message" && item["recipient"] == "/root/worker"
                })
            })
        },
        responses::sse(vec![
            responses::ev_assistant_message("msg-child-ready", "Worker ready."),
            responses::ev_completed("resp-child-ready"),
        ]),
    )
    .await;
    let _parent_followup = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return false;
            };
            body_contains(req, SPAWN_CALL_ID)
                && !body["input"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["type"] == "agent_message" && item["recipient"] == "/root/worker"
                    })
                })
        },
        responses::sse(vec![
            responses::ev_assistant_message("msg-parent-done", "Parent done."),
            responses::ev_completed("resp-parent-done"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .with_root_config("compact_prompt = \"compact\"")
        .with_provider_config("supports_websockets = false")
        .with_extra_config(
            "[subagent_context_reduction]\n\
             enabled = true\n\
             threshold_tokens = 120000\n\
             \n\
             [features.multi_agent_v2]\n\
             enabled = true\n\
             agent_polling = \"enabled\"\n\
             typed_reports = false",
        )
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let ThreadStartResponse { thread: parent, .. } = mcp
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;
    let _: TurnStartResponse = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: parent.id.clone(),
                input: vec![V2UserInput::Text {
                    text: PARENT_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;

    let child_thread_id = timeout(DEFAULT_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                mcp.read_notification("item/completed").await?;
            if let ThreadItemPayload::SubAgentActivity {
                id,
                kind: SubAgentActivityKind::Started,
                agent_thread_id,
                ..
            } = completed.item.payload
                && id == SPAWN_CALL_ID
            {
                return Ok::<String, anyhow::Error>(agent_thread_id);
            }
        }
    })
    .await??;

    for finished_thread in [&parent.id, &child_thread_id] {
        timeout(
            DEFAULT_TIMEOUT,
            mcp.read_stream_until_matching_notification("initial turn completed", |notification| {
                notification.method == "turn/completed"
                    && notification.params.as_ref().is_some_and(|params| {
                        params["threadId"].as_str() == Some(finished_thread.as_str())
                    })
            }),
        )
        .await??;
    }

    let requests_before = received_response_bodies(&server).await?.len();

    let parent_before: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: parent.id.clone(),
            },
        })
        .await?;

    // Operator v2 read succeeds on the owner-configured loaded V2 child.
    let child_before: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: child_thread_id.clone(),
            },
        })
        .await?;
    assert_eq!(child_before.applies_at, "next_uncaptured_request");
    assert_eq!(
        child_before.snapshot.policy.inherited_child_default_tokens,
        Some(120_000)
    );

    // Narrow context-settings-only thread/settings/update succeeds on the V2 child and
    // raises above the inherited 120k cap without touching the parent or launching a model.
    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Patch {
                overrides: ThreadContextSettingsOverrides {
                    shake_threshold: Some(ThreadShakeThreshold::Percent { percent: 50 }),
                    child_reduction_threshold_tokens: Some(250_000),
                    ..Default::default()
                },
            }),
            ..Default::default()
        },
    )
    .await?;

    let child_after_patch: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: child_thread_id.clone(),
            },
        })
        .await?;
    assert_eq!(
        child_after_patch.snapshot.published_revision,
        child_before.snapshot.published_revision + 1
    );
    assert_eq!(
        child_after_patch.snapshot.policy.effective.shake_threshold,
        ThreadShakeThreshold::Percent { percent: 50 }
    );
    assert_eq!(
        child_after_patch
            .snapshot
            .policy
            .effective
            .child_reduction_threshold_tokens,
        250_000
    );

    let parent_after: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: parent.id.clone(),
            },
        })
        .await?;
    assert_eq!(parent_after.snapshot, parent_before.snapshot);

    // Non-context-settings updates and mixed updates remain blocked on V2 children.
    for blocked_params in [
        ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        },
        ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            model: Some("gpt-5.4".to_string()),
            context_settings: Some(ThreadContextSettingsUpdate::Reset),
            ..Default::default()
        },
    ] {
        let req_id = mcp
            .send_thread_settings_update_request(blocked_params)
            .await?;
        let err: JSONRPCError = timeout(
            DEFAULT_TIMEOUT,
            mcp.read_stream_until_error_message(RequestId::Integer(req_id)),
        )
        .await??;
        assert_eq!(err.error.code, INVALID_REQUEST_ERROR_CODE);
        assert_eq!(err.error.message, DIRECT_INPUT_ERROR);
    }

    // Ordinary direct user input, revert/rollback, and manual shake preview remain blocked.
    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: child_thread_id.clone(),
            input: vec![V2UserInput::Text {
                text: "direct turn".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let turn_err = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(turn_req)),
    )
    .await??;
    assert_eq!(turn_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(turn_err.error.message, DIRECT_INPUT_ERROR);

    let revert_req = mcp
        .send_raw_request(
            "thread/revert",
            Some(serde_json::to_value(ThreadRevertParams {
                thread_id: child_thread_id.clone(),
                before_turn_id: "any-turn".to_string(),
            })?),
        )
        .await?;
    let revert_err = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(revert_req)),
    )
    .await??;
    assert_eq!(revert_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(revert_err.error.message, DIRECT_INPUT_ERROR);

    let shake_req = mcp
        .send_raw_request(
            "thread/shake/preview",
            Some(serde_json::to_value(ThreadShakePreviewParams {
                thread_id: child_thread_id.clone(),
                mode: "elide".to_string(),
            })?),
        )
        .await?;
    let shake_err = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(shake_req)),
    )
    .await??;
    assert_eq!(shake_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(shake_err.error.message, DIRECT_INPUT_ERROR);

    // Narrow reset succeeds and restores the child's inherited 120k baseline.
    send_thread_settings_update(
        &mut mcp,
        ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Reset),
            ..Default::default()
        },
    )
    .await?;
    let child_after_reset: ThreadContextSettingsReadResponse = mcp
        .request(|request_id| ClientRequest::ThreadContextSettingsRead {
            request_id,
            params: ThreadContextSettingsReadParams {
                thread_id: child_thread_id.clone(),
            },
        })
        .await?;
    assert_eq!(
        child_after_reset.snapshot.policy,
        child_before.snapshot.policy
    );

    assert_eq!(
        received_response_bodies(&server).await?.len(),
        requests_before,
        "operator context settings RPC must not launch any model requests"
    );

    // Restart app-server so the child is unloaded; read and update must explicitly report
    // unavailable without silently restoring the child from caller configuration.
    mcp.shutdown_gracefully().await?;
    let mut restarted = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let unloaded_read_req = restarted
        .send_raw_request(
            "thread/contextSettings/read",
            Some(json!({ "threadId": child_thread_id })),
        )
        .await?;
    let unloaded_read_err = timeout(
        DEFAULT_TIMEOUT,
        restarted.read_stream_until_error_message(RequestId::Integer(unloaded_read_req)),
    )
    .await??;
    assert_eq!(unloaded_read_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(
        unloaded_read_err.error.message.contains("not loaded"),
        "expected unloaded V2 child error, got: {}",
        unloaded_read_err.error.message
    );

    let unloaded_update_req = restarted
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Reset),
            ..Default::default()
        })
        .await?;
    let unloaded_update_err = timeout(
        DEFAULT_TIMEOUT,
        restarted.read_stream_until_error_message(RequestId::Integer(unloaded_update_req)),
    )
    .await??;
    assert_eq!(unloaded_update_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(
        unloaded_update_err.error.message.contains("not loaded"),
        "expected unloaded V2 child error, got: {}",
        unloaded_update_err.error.message
    );

    let loaded_list: ThreadLoadedListResponse = restarted
        .request(|request_id| ClientRequest::ThreadLoadedList {
            request_id,
            params: ThreadLoadedListParams::default(),
        })
        .await?;
    assert!(
        loaded_list.data.is_empty(),
        "unloaded V2 child must not be silently restored: {:?}",
        loaded_list.data
    );
    assert_eq!(
        received_response_bodies(&server).await?.len(),
        requests_before
    );
    Ok(())
}

#[tokio::test]
async fn operator_v2_rpc_reports_closed_unloaded_v2_child_as_closed_not_unloaded() -> Result<()> {
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_app_server_protocol::SubAgentActivityKind;
    use codex_app_server_protocol::ThreadContextSettingsUpdate;
    use codex_app_server_protocol::ThreadItemPayload;
    use codex_app_server_protocol::ThreadLoadedListParams;
    use codex_app_server_protocol::ThreadLoadedListResponse;

    const PARENT_SPAWN_PROMPT: &str = "spawn a worker then finish";
    const PARENT_CLOSE_PROMPT: &str = "close the worker now";
    const CHILD_PROMPT: &str = "worker ready for close test";
    const SPAWN_CALL_ID: &str = "spawn-call-closed-v2-child";
    const CLOSE_CALL_ID: &str = "close-call-closed-v2-child";

    let server = responses::start_mock_server().await;
    let spawn_args = serde_json::to_string(&json!({
        "message": CHILD_PROMPT,
        "task_name": "worker",
    }))?;
    let close_args = serde_json::to_string(&json!({
        "targets": ["/root/worker"],
    }))?;
    let body_contains = |req: &wiremock::Request, needle: &str| {
        std::str::from_utf8(&req.body).is_ok_and(|body| body.contains(needle))
    };
    let _parent_spawn_turn = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| {
            body_contains(req, PARENT_SPAWN_PROMPT)
                && !body_contains(req, SPAWN_CALL_ID)
                && !body_contains(req, PARENT_CLOSE_PROMPT)
        },
        responses::sse(vec![
            responses::ev_response_created("resp-spawn-1"),
            responses::ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                "collaboration",
                "spawn_agent",
                &spawn_args,
            ),
            responses::ev_completed("resp-spawn-1"),
        ]),
    )
    .await;
    let _child_turn = responses::mount_sse_once_match(
        &server,
        |req: &wiremock::Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return false;
            };
            body["input"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["type"] == "agent_message" && item["recipient"] == "/root/worker"
                })
            })
        },
        responses::sse(vec![
            responses::ev_assistant_message("msg-child-close", "Worker ready."),
            responses::ev_completed("resp-child-close"),
        ]),
    )
    .await;
    let _parent_spawn_followup = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return false;
            };
            body_contains(req, SPAWN_CALL_ID)
                && !body_contains(req, PARENT_CLOSE_PROMPT)
                && !body["input"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["type"] == "agent_message" && item["recipient"] == "/root/worker"
                    })
                })
        },
        responses::sse(vec![
            responses::ev_assistant_message("msg-parent-spawned", "Spawned."),
            responses::ev_completed("resp-parent-spawned"),
        ]),
    )
    .await;
    let _parent_close_turn = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| {
            body_contains(req, PARENT_CLOSE_PROMPT) && !body_contains(req, CLOSE_CALL_ID)
        },
        responses::sse(vec![
            responses::ev_response_created("resp-close-1"),
            responses::ev_function_call(CLOSE_CALL_ID, "close_agents", &close_args),
            responses::ev_completed("resp-close-1"),
        ]),
    )
    .await;
    let _parent_close_followup = responses::mount_sse_once_match(
        &server,
        move |req: &wiremock::Request| body_contains(req, CLOSE_CALL_ID),
        responses::sse(vec![
            responses::ev_assistant_message("msg-parent-closed", "Closed."),
            responses::ev_completed("resp-parent-closed"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .with_root_config("compact_prompt = \"compact\"")
        .with_provider_config("supports_websockets = false")
        .with_extra_config(
            "[features.multi_agent_v2]\n\
             enabled = true\n\
             agent_polling = \"enabled\"\n\
             typed_reports = false",
        )
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let ThreadStartResponse { thread: parent, .. } = mcp
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        })
        .await?;

    let _: TurnStartResponse = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: parent.id.clone(),
                input: vec![V2UserInput::Text {
                    text: PARENT_SPAWN_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;

    let child_thread_id = timeout(DEFAULT_TIMEOUT, async {
        loop {
            let completed: ItemCompletedNotification =
                mcp.read_notification("item/completed").await?;
            if let ThreadItemPayload::SubAgentActivity {
                id,
                kind: SubAgentActivityKind::Started,
                agent_thread_id,
                ..
            } = completed.item.payload
                && id == SPAWN_CALL_ID
            {
                return Ok::<String, anyhow::Error>(agent_thread_id);
            }
        }
    })
    .await??;

    for finished_thread in [&parent.id, &child_thread_id] {
        timeout(
            DEFAULT_TIMEOUT,
            mcp.read_stream_until_matching_notification("initial turn completed", |notification| {
                notification.method == "turn/completed"
                    && notification.params.as_ref().is_some_and(|params| {
                        params["threadId"].as_str() == Some(finished_thread.as_str())
                    })
            }),
        )
        .await??;
    }

    // Close the child via `close_agents`, which persists `ThreadSpawnEdgeStatus::Closed` and
    // unloads the child without archiving it (`archived_at == None`).
    let _: TurnStartResponse = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: parent.id.clone(),
                input: vec![V2UserInput::Text {
                    text: PARENT_CLOSE_PROMPT.to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_matching_notification("close turn completed", |notification| {
            notification.method == "turn/completed"
                && notification
                    .params
                    .as_ref()
                    .is_some_and(|params| params["threadId"].as_str() == Some(parent.id.as_str()))
        }),
    )
    .await??;

    let requests_before = received_response_bodies(&server).await?.len();

    // Closed V2 child must fail as closed (not "not loaded") while parent is still loaded.
    let read_req = mcp
        .send_raw_request(
            "thread/contextSettings/read",
            Some(json!({ "threadId": child_thread_id })),
        )
        .await?;
    let read_err = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(read_req)),
    )
    .await??;
    assert_eq!(read_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(
        read_err.error.message.contains("closed") && !read_err.error.message.contains("not loaded"),
        "before restart: expected closed error on read, got: {}",
        read_err.error.message
    );

    let update_req = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Reset),
            ..Default::default()
        })
        .await?;
    let update_err = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(update_req)),
    )
    .await??;
    assert_eq!(update_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(
        update_err.error.message.contains("closed")
            && !update_err.error.message.contains("not loaded"),
        "before restart: expected closed error on update, got: {}",
        update_err.error.message
    );

    // Restart app-server so live registry tombstones are gone and only persisted
    // `ThreadSpawnEdgeStatus::Closed` (with `archived_at == None`) remains.
    mcp.shutdown_gracefully().await?;
    let mut restarted = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let read_req = restarted
        .send_raw_request(
            "thread/contextSettings/read",
            Some(json!({ "threadId": child_thread_id })),
        )
        .await?;
    let read_err = timeout(
        DEFAULT_TIMEOUT,
        restarted.read_stream_until_error_message(RequestId::Integer(read_req)),
    )
    .await??;
    assert_eq!(read_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(
        read_err.error.message.contains("closed") && !read_err.error.message.contains("not loaded"),
        "after restart: expected closed error on read, got: {}",
        read_err.error.message
    );

    let update_req = restarted
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: child_thread_id.clone(),
            context_settings: Some(ThreadContextSettingsUpdate::Reset),
            ..Default::default()
        })
        .await?;
    let update_err = timeout(
        DEFAULT_TIMEOUT,
        restarted.read_stream_until_error_message(RequestId::Integer(update_req)),
    )
    .await??;
    assert_eq!(update_err.error.code, INVALID_REQUEST_ERROR_CODE);
    assert!(
        update_err.error.message.contains("closed")
            && !update_err.error.message.contains("not loaded"),
        "after restart: expected closed error on update, got: {}",
        update_err.error.message
    );

    let loaded_list: ThreadLoadedListResponse = restarted
        .request(|request_id| ClientRequest::ThreadLoadedList {
            request_id,
            params: ThreadLoadedListParams::default(),
        })
        .await?;
    assert!(
        loaded_list.data.is_empty(),
        "closed V2 child must not be restored: {:?}",
        loaded_list.data
    );
    assert_eq!(
        received_response_bodies(&server).await?.len(),
        requests_before
    );
    Ok(())
}
