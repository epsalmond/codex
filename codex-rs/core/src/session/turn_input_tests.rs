use super::*;
use crate::config::Constrained;
use crate::session::step_settings::StepSettingsUpdate;
use crate::session::tests::NeverEndingTask;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::tests::submit_steer_only;
use crate::state::TaskKind;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::Settings;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnAbortReason;
use codex_user_input::ResolvedUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::test_codex::local_selections;
use pretty_assertions::assert_eq;
use test_case::test_case;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn user_message(text: &str) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

async fn submit_start_only(
    session: &Arc<Session>,
    input: SubmittedTurnInput,
) -> TurnInputSubmission {
    handle(
        session,
        TurnInputRequest::new(input),
        TurnInputMode::StartIfIdle,
        "test-submission".to_string(),
    )
    .await
    .expect("start-only submission should be valid")
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "simulate an in-flight realtime append while checking input admission"
)]
async fn steering_does_not_wait_for_realtime_history() {
    let (mut session, turn_context) = make_session_and_context().await;
    session.realtime_history = Some(tokio::sync::Mutex::new(Default::default()));
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask::regular(),
        )
        .await;

    let history = session
        .realtime_history
        .as_ref()
        .expect("realtime history")
        .lock()
        .await;
    for mode in [
        TurnInputMode::StartOrSteer,
        TurnInputMode::Steer {
            expected_turn_id: turn_context.sub_id.clone(),
        },
    ] {
        let submission = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle(
                &session,
                TurnInputRequest::user_input(vec![ResolvedUserInput::text(
                    "steer without waiting for persistence".to_string(),
                )]),
                mode,
                "steer-submission".to_string(),
            ),
        )
        .await
        .expect("steering must not wait for the realtime recorder")
        .expect("steering should succeed");
        assert_eq!(
            submission,
            TurnInputSubmission::Steered {
                root_turn_id: turn_context.sub_id.clone(),
                turn_id: turn_context.sub_id.clone()
            }
        );
    }
    drop(history);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn accepted_input_applies_thread_settings() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let config = session.get_config().await;
    handle(
        &session,
        TurnInputRequest::user_input(vec![ResolvedUserInput::text("hello".to_string())])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_selections(config.cwd.clone()).into_requests()),
                approval_policy: Some(config.permissions.approval_policy.value()),
                approvals_reviewer: Some(codex_config::types::ApprovalsReviewer::AutoReview),
                permission_profile: Some(config.permissions.effective_permission_profile()),
                summary: config.model_reasoning_summary,
                personality: config.personality,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: turn_context.model_info().slug.clone(),
                        reasoning_effort: config.model_reasoning_effort.clone(),
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        TurnInputMode::StartOrSteer,
        "sub-1".to_string(),
    )
    .await
    .expect("submit user turn");

    let state = session.state.lock().await;
    assert_eq!(
        state.session_configuration.step_settings.approvals_reviewer,
        codex_config::types::ApprovalsReviewer::AutoReview
    );
    assert!(
        session.mcp_refresh.is_pending(),
        "server elicitation authority changes must refresh MCP state"
    );
}

#[tokio::test]
async fn start_only_rejects_active_turn_without_injecting() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask::regular(),
        )
        .await;

    let input = SubmittedTurnInput::ResponseItem(user_message("synthetic idle input"));
    let submission = submit_start_only(&session, input).await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        },
        submission
    );
    assert_eq!(
        Vec::<InputQueueEntry>::new(),
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn saved_message_wake_checks_the_last_started_turn_during_admission() {
    let (session, _, _rx) = make_session_and_context_with_rx().await;
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    for (last_started, reason) in [
        ("original", NotSubmittedReason::NotIdle),
        ("successor", NotSubmittedReason::Superseded),
    ] {
        session.state.lock().await.last_started_turn_id = Some(last_started.into());
        let result = handle(
            &session,
            TurnInputRequest::user_input(vec![]),
            TurnInputMode::ContinueIfIdle {
                expected_previous_turn_id: "original".into(),
            },
            "wake".into(),
        )
        .await
        .unwrap();
        assert_eq!(result, TurnInputSubmission::NotSubmitted { reason });
    }
}

#[tokio::test]
async fn recovery_rejects_active_turn_without_injecting_or_applying_settings() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let original_approval_policy = session
        .get_config()
        .await
        .permissions
        .approval_policy
        .value();
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask::regular(),
        )
        .await;

    let submission = handle_recovery(
        &session,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
        TurnStartOptions::default(),
        "recovered-turn".to_string(),
    )
    .await
    .expect("recovery should return a typed rejection");

    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        }
    );
    assert_eq!(
        session
            .get_config()
            .await
            .permissions
            .approval_policy
            .value(),
        original_approval_policy
    );
    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0,
        Vec::<InputQueueEntry>::new()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_only_rejects_current_plan_before_validating_settings() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let default_mode = session.collaboration_mode().await;
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.collaboration_mode.mode = ModeKind::Plan;
        settings.approval_policy = Constrained::allow_only(AskForApproval::OnRequest);
    }
    let desired_settings = session.thread_settings_snapshot().await;
    let invalid_override = ThreadSettingsOverrides {
        collaboration_mode: Some(default_mode.clone()),
        approval_policy: Some(AskForApproval::Never),
        ..Default::default()
    };

    // Current Plan takes precedence even when the request would leave Plan or
    // fail settings validation. Nothing has been reserved or applied yet.
    let submission = handle(
        &session,
        TurnInputRequest::new(SubmittedTurnInput::ResponseItem(user_message(
            "synthetic idle input",
        )))
        .with_thread_settings(invalid_override.clone()),
        TurnInputMode::StartIfIdle,
        "automatic-plan-submission".to_string(),
    )
    .await
    .expect("current Plan must reject before settings validation");
    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        }
    );
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());

    session
        .update_settings(SessionSettingsUpdate {
            step_settings: StepSettingsUpdate {
                collaboration_mode: Some(default_mode),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("explicit settings may leave Plan mode");
    let desired_settings = session.thread_settings_snapshot().await;
    let result = handle(
        &session,
        TurnInputRequest::new(SubmittedTurnInput::ResponseItem(user_message(
            "invalid automatic input",
        )))
        .with_thread_settings(invalid_override),
        TurnInputMode::StartIfIdle,
        "invalid-automatic-submission".to_string(),
    )
    .await;
    let error = result.expect_err("invalid automatic settings must be rejected");
    assert!(matches!(
        error.details(),
        CodexErrorDetails::InvalidRequest(_)
    ));
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        Vec::<InputQueueEntry>::new(),
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0
    );
}

#[tokio::test]
async fn prepared_user_updates_merge_with_settings_at_turn_start() {
    for (requested, intervening) in [
        (
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
            ThreadSettingsOverrides {
                model: Some("gpt-5.2".to_string()),
                ..Default::default()
            },
        ),
        (
            ThreadSettingsOverrides {
                model: Some("gpt-5.2".to_string()),
                ..Default::default()
            },
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
        ),
    ] {
        let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
        let initial = CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model: "gpt-5.4".to_string(),
                reasoning_effort: Some(ReasoningEffort::Low),
                developer_instructions: None,
            },
        };
        session
            .update_settings(thread_settings::prepare_update(
                ThreadSettingsOverrides {
                    collaboration_mode: Some(initial.clone()),
                    ..Default::default()
                },
                &session.services.selected_capability_roots,
            ))
            .await
            .expect("set initial model and effort");
        let prepared =
            PreparedTurnInputSettings::prepare(&session, requested, TurnStartOptions::default())
                .await
                .expect("prepare partial protocol update");
        session
            .update_settings(thread_settings::prepare_update(
                intervening,
                &session.services.selected_capability_roots,
            ))
            .await
            .expect("commit intervening settings");

        let turn_context = prepared
            .apply_started(
                &session,
                "sparse-user-start".to_string(),
                TurnStartKind::User,
            )
            .await
            .expect("apply prepared settings")
            .expect("user start is permitted");
        let expected = initial.with_updates(
            Some("gpt-5.2".to_string()),
            Some(Some(ReasoningEffort::High)),
            /*developer_instructions*/ None,
        );
        assert_eq!(session.collaboration_mode().await, expected);
        assert_eq!(turn_context.collaboration_mode(), expected);
        assert_eq!(
            turn_context.initial_settings.selected_collaboration_mode(),
            &expected
        );
        assert!(Arc::ptr_eq(
            &turn_context.initial_settings.model_info,
            turn_context.model_info(),
        ));
    }
}

#[tokio::test]
async fn automatic_admission_uses_current_candidate_after_plan_preview() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let default_mode = session.collaboration_mode().await;
    let mut plan_mode = default_mode.clone();
    plan_mode.mode = ModeKind::Plan;
    session
        .update_settings(thread_settings::prepare_update(
            ThreadSettingsOverrides {
                collaboration_mode: Some(plan_mode),
                ..Default::default()
            },
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("enter Plan after the initial admission check");
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
        TurnStartOptions::default(),
    )
    .await
    .expect("validate the patch while the preview is Plan");
    session
        .update_settings(thread_settings::prepare_update(
            ThreadSettingsOverrides {
                collaboration_mode: Some(default_mode.clone()),
                ..Default::default()
            },
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("leave Plan before atomic admission");

    let turn_context = prepared
        .apply_started(
            &session,
            "automatic-after-plan-preview".to_string(),
            TurnStartKind::Automatic,
        )
        .await
        .expect("automatic admission should succeed")
        .expect("current and proposed modes are both Default");
    let expected = default_mode.with_updates(
        /*model*/ None,
        Some(Some(ReasoningEffort::High)),
        /*developer_instructions*/ None,
    );
    assert_eq!(session.collaboration_mode().await, expected);
    assert_eq!(turn_context.collaboration_mode(), expected);
    assert_eq!(
        turn_context.initial_settings.selected_collaboration_mode(),
        &expected
    );
}

#[tokio::test]
async fn automatic_admission_rechecks_plan_mode_without_committing_sparse_settings() {
    struct ConfigRecorder(Arc<std::sync::Mutex<Vec<(AskForApproval, ApprovalsReviewer)>>>);

    impl codex_extension_api::ConfigContributor<crate::config::Config> for ConfigRecorder {
        fn on_config_changed(
            &self,
            _session_store: &codex_extension_api::ExtensionData,
            _thread_store: &codex_extension_api::ExtensionData,
            _previous_config: &crate::config::Config,
            new_config: &crate::config::Config,
        ) {
            self.0.lock().expect("config records lock").push((
                new_config.permissions.approval_policy.value(),
                new_config.approvals_reviewer,
            ));
        }
    }

    let (mut session, _turn_context, rx) = make_session_and_context_with_rx().await;
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut extensions =
        codex_extension_api::ExtensionRegistryBuilder::<crate::config::Config>::new();
    extensions.config_contributor(Arc::new(ConfigRecorder(Arc::clone(&records))));
    Arc::get_mut(&mut session)
        .expect("unique test session")
        .services
        .extensions = Arc::new(extensions.build());
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        settings.approvals_reviewer = ApprovalsReviewer::User;
    }
    let original_environments = session.services.turn_environments.selections();
    let workspace = tempfile::tempdir().expect("create proposed workspace");
    let proposed_environments = local_selections(
        AbsolutePathBuf::try_from(workspace.path()).expect("absolute workspace path"),
    );
    assert_ne!(original_environments, proposed_environments.environments);
    let default_mode = session.collaboration_mode().await;
    let overrides = ThreadSettingsOverrides {
        model: Some("automatic-model-must-not-be-applied".to_string()),
        service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
        environments: Some(proposed_environments.clone().into_requests()),
        approval_policy: Some(AskForApproval::Never),
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        ..Default::default()
    };
    let default_override = ThreadSettingsOverrides {
        collaboration_mode: Some(default_mode.clone()),
        ..overrides.clone()
    };
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        overrides.clone(),
        TurnStartOptions::default(),
    )
    .await
    .expect("sparse settings should preview successfully");
    let prepared_default =
        PreparedTurnInputSettings::prepare(&session, default_override, TurnStartOptions::default())
            .await
            .expect("Default replacement should preview successfully");

    // Another settings writer changes the effective mode after preview. The
    // sparse patch must not commit in Plan, and a full Default replacement
    // must not let automatic work escape the now-current Plan configuration.
    let mut collaboration_mode = default_mode;
    collaboration_mode.mode = ModeKind::Plan;
    session
        .update_settings(SessionSettingsUpdate {
            step_settings: StepSettingsUpdate {
                collaboration_mode: Some(collaboration_mode),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("Plan mode should be allowed for explicit settings updates");
    let desired_settings = session.thread_settings_snapshot().await;
    records.lock().expect("config records lock").clear();
    // Keep the existing refresh worker from consuming invalidation while the
    // rejection and its positive control inspect MCP's dirty state.
    let _mcp_refresh = session
        .mcp_refresh
        .acquire("test")
        .await
        .expect("acquire MCP refresh gate");
    session.mcp_refresh.take_pending();
    assert!(!session.mcp_refresh.is_pending());

    for (submission_id, prepared) in [
        ("automatic-after-preview", prepared),
        ("automatic-default-after-preview", prepared_default),
    ] {
        let outcome = prepared
            .apply_started(
                &session,
                submission_id.to_string(),
                TurnStartKind::Automatic,
            )
            .await
            .expect("automatic admission should return a typed rejection");
        assert!(outcome.is_none());
        assert_eq!(session.thread_settings_snapshot().await, desired_settings);
        assert!(session.active_turn.lock().await.is_none());
        assert_eq!(
            session.services.turn_environments.selections(),
            original_environments
        );
        assert!(!session.mcp_refresh.is_pending());
        assert_eq!(*records.lock().expect("config records lock"), Vec::new());
        while let Ok(event) = rx.try_recv() {
            assert_ne!(event.id, submission_id);
        }
    }

    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0,
        Vec::<InputQueueEntry>::new()
    );

    // The rejected candidate is valid and would have real runtime effects if
    // accepted by an ordinary settings update.
    session
        .update_settings(thread_settings::prepare_update(
            overrides,
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("explicit settings update accepts the same patch");
    assert_eq!(
        session.configured_environment_selections().await,
        proposed_environments.environments
    );
    assert!(session.mcp_refresh.is_pending());
    assert_eq!(
        *records.lock().expect("config records lock"),
        vec![(AskForApproval::Never, ApprovalsReviewer::AutoReview)]
    );
}

#[test_case(TurnStartKind::User; "ordinary constructor")]
#[test_case(TurnStartKind::Automatic; "conditional constructor")]
#[tokio::test]
async fn admission_revalidates_constraints_before_committing(kind: TurnStartKind) {
    let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).approval_policy =
            Constrained::allow_any(AskForApproval::OnRequest);
    }
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
            ..Default::default()
        },
        TurnStartOptions::default(),
    )
    .await
    .expect("approval-policy edit should initially be valid");

    let approval_policy = Constrained::allow_only(AskForApproval::OnRequest);
    let expected_message = CodexErr::InvalidRequest(
        approval_policy
            .can_set(&AskForApproval::Never)
            .expect_err("new constraint must reject the prepared edit")
            .to_string(),
    )
    .to_string();
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).approval_policy =
            approval_policy;
    }
    let desired_settings = session.thread_settings_snapshot().await;
    let submission_id = "constraints-after-preview";
    let result = prepared
        .apply_started(&session, submission_id.to_string(), kind)
        .await;
    let Err(error) = result else {
        panic!("commit-time constraint failure must return InvalidRequest");
    };
    let CodexErrorDetails::InvalidRequest(message) = error.details() else {
        panic!("unexpected commit-time error: {error}");
    };
    assert_eq!(message, &expected_message);
    let errors: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| event.id == submission_id)
        .map(|event| match event.msg {
            EventMsg::Error(error) => error,
            other => panic!("unexpected rejected-turn event: {other:?}"),
        })
        .collect();
    assert_eq!(
        errors,
        vec![ErrorEvent {
            misalignment: None,
            message: expected_message,
            codex_error_info: Some(CodexErrorInfo::BadRequest),
        }]
    );
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0,
        Vec::<InputQueueEntry>::new()
    );
}

#[tokio::test]
async fn start_only_accepts_user_input_in_plan_mode() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut collaboration_mode = session.collaboration_mode().await;
    collaboration_mode.mode = ModeKind::Plan;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).collaboration_mode =
            collaboration_mode;
        state.merge_connector_selection(["calendar".to_string()]);
    }

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::UserInput {
            content: vec![ResolvedUserInput::text("queued user input".to_string())],
            client_id: Some("queued-user-message".to_string()),
        },
    )
    .await;
    assert!(matches!(submission, TurnInputSubmission::Started { .. }));
    assert!(
        session
            .state
            .lock()
            .await
            .get_connector_selection()
            .is_empty()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_only_rejects_empty_user_input_in_plan_mode() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut collaboration_mode = session.collaboration_mode().await;
    collaboration_mode.mode = ModeKind::Plan;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).collaboration_mode =
            collaboration_mode;
    }

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::UserInput {
            content: Vec::new(),
            client_id: Some("empty-queued-user-message".to_string()),
        },
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        },
        submission
    );
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn start_only_rejects_pending_trigger_turn_without_injecting() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings)
            .collaboration_mode
            .mode = ModeKind::Plan;
    }
    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                AgentPath::root(),
                AgentPath::root(),
                Vec::new(),
                "pending trigger".to_string(),
                /*trigger_turn*/ true,
            )
            .into(),
            Default::default(),
        )
        .await;

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::ResponseItem(user_message("synthetic idle input")),
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        },
        submission
    );
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.input_queue.has_trigger_turn_mailbox_items().await);
    assert_eq!(session.collaboration_mode().await.mode, ModeKind::Plan);
}

/// Queue-only agent mail respects stop, Plan mode, and inherited child configuration.
#[test_case(SessionSource::Exec, true, ModeKind::Default; "interrupted_root")]
#[test_case(SessionSource::Exec, false, ModeKind::Plan; "plan_root")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Review), false, ModeKind::Default; "inherited_child_flag")]
#[tokio::test]
async fn agent_message_wake_reservation_preserves_existing_boundaries(
    source: SessionSource,
    interrupted: bool,
    mode: ModeKind,
) {
    let (mut session, _turn_context) = make_session_and_context().await;
    session
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    {
        let mut state = session.state.lock().await;
        state.session_configuration.session_source = source;
        Arc::make_mut(&mut state.session_configuration.step_settings)
            .collaboration_mode
            .mode = mode;
    }
    if interrupted {
        session.mark_interrupted();
    }
    assert_leaves_worker_mail_queued(&Arc::new(session)).await;
}

#[tokio::test]
async fn suspension_prevents_a_wake_while_joining_the_worker() {
    let (mut session, turn, _events) = make_session_and_context_with_rx().await;
    let setup = Arc::get_mut(&mut session).expect("unique session");
    setup
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    crate::session::tests::attach_thread_persistence(setup).await;
    session
        .spawn_task(turn, Vec::new(), NeverEndingTask::regular())
        .await;
    let cancel = session
        .active_turn
        .lock()
        .await
        .as_ref()
        .expect("active turn")
        .task
        .as_ref()
        .expect("running task")
        .cancellation_token
        .clone();

    // Poll only until suspension has taken the task. Hold the join open while mail arrives.
    let suspension =
        crate::session::turn_suspension::suspend_turn_and_shutdown(&session, "suspend".into());
    tokio::pin!(suspension);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        result = &mut suspension => panic!("suspension ended before joining the worker: {result:?}"),
    }
    assert_leaves_worker_mail_queued(&session).await;
    suspension.await.expect("finish suspension");
}

#[tokio::test]
async fn shutdown_prevents_a_late_idle_wake() {
    let (mut session, _turn_context) = make_session_and_context().await;
    session
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    let session = Arc::new(session);
    crate::session::handlers::shutdown_session_runtime(&session).await;
    assert_leaves_worker_mail_queued(&session).await;
}

async fn assert_leaves_worker_mail_queued(session: &Arc<Session>) {
    let communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid worker path"),
        AgentPath::root(),
        Vec::new(),
        "late worker update".to_string(),
        /*trigger_turn*/ false,
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.clone().into(), Default::default())
        .await;

    // Shutdown closes turn starts, not the wake predicate, so check the start itself.
    assert_eq!(
        session.maybe_start_turn_for_pending_work().await,
        crate::tasks::PendingWorkStartResult::Stale,
    );
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session.input_queue.drain_mailbox_input_items().await.0,
        vec![TurnInput::InterAgentCommunication(communication.into())]
    );
}

#[tokio::test]
async fn exhausted_rollout_budget_leaves_wake_mail_queued() {
    let (session, _turn_context) = make_session_and_context().await;
    let session = Arc::new(session);
    session.work_budget().stop_new_work();
    let communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid worker path"),
        AgentPath::root(),
        Vec::new(),
        "follow-up work".to_owned(),
        /*trigger_turn*/ true,
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.into(), Default::default())
        .await;

    assert_eq!(
        session.maybe_start_turn_for_pending_work().await,
        crate::tasks::PendingWorkStartResult::Stale,
    );
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.input_queue.has_trigger_turn_mailbox_items().await);
}

#[tokio::test]
async fn steer_only_requires_active_turn() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let submission = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("steer".to_string())],
        "missing-turn-id",
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NoActiveTurn,
        },
        submission
    );
}

#[tokio::test]
async fn steer_only_enforces_expected_turn_id() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    turn_context
        .turn_metadata_state
        .set_turn_trigger("composer".to_string());
    session
        .spawn_task(
            Arc::clone(&turn_context),
            vec![TurnInput::UserInput {
                metadata: Default::default(),
                content: vec![ResolvedUserInput::text("hello".to_string())],
                client_id: None,
            }],
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;

    let submission = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("steer".to_string())],
        "different-turn-id",
    )
    .await;
    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ExpectedTurnMismatch {
                expected: "different-turn-id".to_string(),
                actual: turn_context.sub_id.clone(),
            },
        },
        submission
    );

    let output: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output",
        "name": "send_message_to_thread",
        "output": "delegated work",
    }))
    .expect("valid standalone output");

    let request = TurnInputRequest::new(SubmittedTurnInput::ResponseItem(output)).on_start(
        TurnStartOptions {
            turn_trigger: Some("automation_cron_scheduled".to_string()),
            ..Default::default()
        },
    );
    let submission = handle(
        &session,
        request,
        TurnInputMode::StartOrSteer,
        "test-submission".to_string(),
    )
    .await
    .expect("standalone output should steer the active turn");

    assert_eq!(
        submission,
        TurnInputSubmission::Steered {
            root_turn_id: turn_context.sub_id.clone(),
            turn_id: turn_context.sub_id.clone()
        }
    );
    assert_eq!(
        turn_context
            .turn_metadata_state
            .current_turn_trigger()
            .as_deref(),
        Some("composer")
    );
    let turn_state = session
        .input_queue
        .turn_state_for_sub_id(&session.active_turn, &turn_context.sub_id)
        .await
        .expect("active turn state");
    assert_eq!(
        session
            .input_queue
            .subscribe_activity(Some(turn_state.as_ref()))
            .await
            .1,
        Some(crate::session::input_queue::InputQueueActivity::Steer)
    );
}

#[tokio::test]
async fn rejects_non_regular_turns() {
    for (task_kind, turn_kind) in [
        (TaskKind::Review, NonSteerableTurnKind::Review),
        (TaskKind::Compact, NonSteerableTurnKind::Compact),
    ] {
        let (session, incoming_turn_context, _rx) = make_session_and_context_with_rx().await;
        incoming_turn_context
            .turn_metadata_state
            .set_root_turn_id("incoming-root".to_string());
        let turn_context = session
            .new_turn_with_default_settings("turn".to_string(), Default::default())
            .await;
        turn_context
            .turn_metadata_state
            .set_root_turn_id("active-root".to_string());
        session
            .spawn_task(
                Arc::clone(&turn_context),
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("hello".to_string())],
                    client_id: None,
                }],
                NeverEndingTask {
                    kind: task_kind,
                    listen_to_cancellation_token: true,
                },
            )
            .await;

        let steer_input = vec![ResolvedUserInput::text("steer".to_string())];
        let steer_submission = submit_steer_only(&session, steer_input.clone(), "turn").await;
        assert_eq!(
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ActiveTurnNotSteerable { turn_kind },
            },
            steer_submission
        );
        let start_or_steer_submission = handle(
            &session,
            TurnInputRequest::user_input(steer_input),
            TurnInputMode::StartOrSteer,
            "test-submission".to_string(),
        )
        .await
        .expect("start-or-steer submission should be valid");
        assert_eq!(
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ActiveTurnNotSteerable { turn_kind },
            },
            start_or_steer_submission
        );
        assert_eq!(
            turn_context.turn_metadata_state.root_turn_id().as_deref(),
            Some("active-root")
        );

        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

#[test_case("automation_heartbeat_scheduled", None, UserInputOrigin::User; "human")]
#[test_case("composer", Some("automation_heartbeat_scheduled"), UserInputOrigin::Heartbeat; "scheduled")]
#[tokio::test]
async fn steer_preserves_request_origin(
    active_trigger: &str,
    request_trigger: Option<&str>,
    origin: UserInputOrigin,
) {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    turn_context
        .turn_metadata_state
        .set_turn_trigger(active_trigger.to_owned());
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let content = vec![ResolvedUserInput::text(
        "Create the worktree now.".to_owned(),
    )];
    handle(
        &session,
        TurnInputRequest::user_input(content.clone()).on_start(TurnStartOptions {
            turn_trigger: request_trigger.map(str::to_owned),
            ..Default::default()
        }),
        TurnInputMode::Steer {
            expected_turn_id: turn_context.sub_id.clone(),
        },
        "steer-submission".to_owned(),
    )
    .await
    .unwrap();
    let pending = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await
        .0
        .into_iter()
        .map(|entry| entry.input)
        .collect::<Vec<_>>();
    assert_eq!(
        pending,
        vec![TurnInput::UserInput {
            content,
            client_id: None,
            metadata: crate::session::UserInputMetadata {
                acceptance_order: Some(0),
                origin,
                native_realtime_origin: NativeRealtimeOrigin::Typed,
                ..Default::default()
            },
        }]
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

fn explicit_turn(text: &str) -> TurnInputRequest {
    TurnInputRequest::user_input(vec![ResolvedUserInput::text(text.to_string())])
}

// Shorter than `STARTING_TURN_WAIT_TIMEOUT`, so input that waited out the bound fails the check.
const PROMPT_SUBMISSION: std::time::Duration = std::time::Duration::from_secs(2);

#[tokio::test]
async fn explicit_input_steers_into_a_starting_turn_once_its_task_is_installed() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    // A starting turn holds the slot before its task is installed, as an idle wake does.
    let starting = ActiveTurn::default();
    let starting_state = Arc::clone(&starting.turn_state);
    *session.active_turn.lock().await = Some(starting);

    let (submission, started) = tokio::join!(
        tokio::time::timeout(
            PROMPT_SUBMISSION,
            handle(
                &session,
                explicit_turn("arrives while the turn starts"),
                TurnInputMode::StartOrSteer,
                "explicit".to_string(),
            ),
        ),
        async {
            sleep(std::time::Duration::from_millis(50)).await;
            session
                .start_task(
                    Arc::clone(&turn_context),
                    Vec::new(),
                    NeverEndingTask {
                        kind: TaskKind::Regular,
                        listen_to_cancellation_token: true,
                    },
                    TurnReservation {
                        turn_state: starting_state,
                        mail_start_options: Default::default(),
                        return_input_if_lost: false,
                    },
                )
                .await
        },
    );

    assert!(matches!(started, TaskStartOutcome::Started));
    assert_eq!(
        submission
            .expect("input must resume once the task is installed")
            .expect("input should be valid"),
        TurnInputSubmission::Steered {
            turn_id: turn_context.sub_id.clone(),
            root_turn_id: turn_context.sub_id.clone(),
        }
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn explicit_input_replaces_a_finishing_turn_without_waiting() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    // The finished task's end-of-turn work (stop hooks, TurnComplete, flush) still holds the slot.
    let finishing = ActiveTurn {
        finishing: Some(CancellationToken::new()),
        ..Default::default()
    };
    let finishing_state = Arc::clone(&finishing.turn_state);
    *session.active_turn.lock().await = Some(finishing);

    let submission = tokio::time::timeout(
        PROMPT_SUBMISSION,
        handle(
            &session,
            explicit_turn("cuts in while the turn finishes"),
            TurnInputMode::StartOrSteer,
            "explicit".to_string(),
        ),
    )
    .await
    .expect("input must not wait for a finishing turn")
    .expect("input should be valid");

    assert_eq!(
        submission,
        TurnInputSubmission::Started {
            turn_id: "explicit".to_string(),
            root_turn_id: "explicit".to_string(),
        }
    );
    assert!(
        session
            .active_turn
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| {
                turn.task.is_some() && !Arc::ptr_eq(&turn.turn_state, &finishing_state)
            })
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test(start_paused = true)]
async fn explicit_input_replaces_a_starting_turn_that_never_installs_its_task() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let stuck = ActiveTurn::default();
    let stuck_state = Arc::clone(&stuck.turn_state);
    *session.active_turn.lock().await = Some(stuck);

    let submission = handle(
        &session,
        explicit_turn("must not wait forever"),
        TurnInputMode::StartOrSteer,
        "explicit".to_string(),
    )
    .await
    .expect("input should be valid");

    assert_eq!(
        submission,
        TurnInputSubmission::Started {
            turn_id: "explicit".to_string(),
            root_turn_id: "explicit".to_string(),
        }
    );
    assert!(
        session
            .active_turn
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| {
                turn.task.is_some() && !Arc::ptr_eq(&turn.turn_state, &stuck_state)
            })
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[derive(Clone, Copy)]
enum Replacer {
    SpawnTask,
    LaterInput,
    Interrupt,
}

/// Parks `mode` input after it reserved the slot and bound its assignment, lets `replacer` take
/// or clear the slot, then lets the input try to install its task. Returns the input's
/// submission and the replacing turn's id, if any.
async fn replace_reservation_before_install(
    session: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    mode: TurnInputMode,
    replacer: Replacer,
) -> (TurnInputSubmission, Option<String>) {
    let mut hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );
    let (submission, replacing_turn_id) = tokio::join!(
        handle(
            session,
            explicit_turn("must stay with its caller"),
            mode,
            "replaced".to_string(),
        ),
        async {
            hold.reached().await;
            let replacing_turn_id = match replacer {
                Replacer::SpawnTask => {
                    session
                        .spawn_task(
                            Arc::clone(turn_context),
                            Vec::new(),
                            NeverEndingTask {
                                kind: TaskKind::Regular,
                                listen_to_cancellation_token: true,
                            },
                        )
                        .await;
                    Some(turn_context.sub_id.clone())
                }
                Replacer::LaterInput => {
                    // Waits out the starting-turn bound, then takes the slot.
                    assert_eq!(
                        handle(
                            session,
                            explicit_turn("later input"),
                            TurnInputMode::StartOrSteer,
                            "later".to_string(),
                        )
                        .await
                        .expect("later input should be valid"),
                        TurnInputSubmission::Started {
                            turn_id: "later".to_string(),
                            root_turn_id: "later".to_string(),
                        }
                    );
                    Some("later".to_string())
                }
                Replacer::Interrupt => {
                    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
                    None
                }
            };
            hold.release();
            replacing_turn_id
        },
    );
    (
        submission.expect("input should be valid"),
        replacing_turn_id,
    )
}

#[tokio::test(start_paused = true)]
async fn start_if_idle_whose_reservation_is_replaced_before_its_task_starts_is_not_submitted() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let (submission, _) = replace_reservation_before_install(
        &session,
        &turn_context,
        TurnInputMode::StartIfIdle,
        Replacer::SpawnTask,
    )
    .await;
    // Reporting `Started` would let the caller drop input that no turn received.
    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        }
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[test_case(Replacer::LaterInput; "replaced_by_later_input")]
#[test_case(Replacer::SpawnTask; "replaced_by_spawn_task")]
#[test_case(Replacer::Interrupt; "slot_cleared_by_interrupt")]
#[tokio::test(start_paused = true)]
async fn start_or_steer_whose_reservation_is_lost_before_its_task_starts_steers_or_starts_again(
    replacer: Replacer,
) {
    let (session, turn_context, rx) = make_session_and_context_with_rx().await;
    let (submission, replacing_turn_id) = replace_reservation_before_install(
        &session,
        &turn_context,
        TurnInputMode::StartOrSteer,
        replacer,
    )
    .await;
    match replacing_turn_id {
        // Steers into the turn that took its slot.
        Some(turn_id) => {
            assert_eq!(
                submission,
                TurnInputSubmission::Steered {
                    root_turn_id: turn_id.clone(),
                    turn_id,
                }
            );
        }
        // Starts in the slot the interrupt freed, under the id it was submitted with.
        None => assert_eq!(
            submission,
            TurnInputSubmission::Started {
                turn_id: "replaced".to_string(),
                root_turn_id: "replaced".to_string(),
            }
        ),
    }
    if matches!(replacer, Replacer::SpawnTask) {
        // The never-ending task leaves steered input queued for it.
        let pending = session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0;
        assert!(
            pending.iter().any(|entry| matches!(
                &entry.input,
                TurnInput::UserInput { content, .. }
                    if content == &vec![ResolvedUserInput::text("must stay with its caller".to_string())]
            )),
            "steered input must reach the replacing turn: {pending:?}"
        );
    }
    // The first attempt's turn was never reported, so nothing may abort it.
    while let Ok(event) = rx.try_recv() {
        if let EventMsg::TurnAborted(aborted) = &event.msg {
            assert_ne!(
                aborted.turn_id.as_deref(),
                Some("replaced"),
                "no TurnAborted for a turn the client never saw"
            );
        }
    }
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// A V2 wake-mode child session at `/root/worker` and its parent's running assignment.
async fn delegated_child_session() -> (Arc<Session>, crate::agent::control::AgentAssignmentId) {
    let parent_thread_id = codex_protocol::ThreadId::new();
    let source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id,
        depth: 1,
        agent_path: Some(AgentPath::try_from("/root/worker").expect("agent path")),
        agent_nickname: None,
        agent_role: None,
    });
    let (mut session, _) =
        crate::session::tests::make_session_and_context_with_session_source(source).await;
    session.multi_agent_version =
        std::sync::OnceLock::from(codex_protocol::protocol::MultiAgentVersion::V2);
    let session = Arc::new(session);
    let runtime = &session.services.local_agent_runtime;
    runtime.enable_wake_mode();
    let parent = runtime
        .begin_wake_assignment_for_turn(
            parent_thread_id,
            &SessionSource::Cli,
            "parent-turn",
            /*allow_new_generation*/ true,
        )
        .expect("parent assignment starts")
        .expect("wake mode binds the parent");
    (session, parent)
}

fn delegated_followup() -> TurnInputRequest {
    explicit_turn("followup").on_start(TurnStartOptions {
        parent_turn_id: Some("parent-turn".to_string()),
        ..Default::default()
    })
}

/// Every report published to `parent`. A report a dropped claim gives back is claimable again,
/// so all claims are held until every report is seen.
fn published_reports(
    session: &Session,
    parent: &crate::agent::control::AgentAssignmentId,
) -> Vec<InterAgentCommunication> {
    let runtime = &session.services.local_agent_runtime;
    let claims =
        std::iter::from_fn(|| runtime.claim_next_report_for_delivery(parent)).collect::<Vec<_>>();
    claims
        .iter()
        .map(|claim| {
            assert_eq!(claim.sender_thread_id, session.thread_id);
            claim.communication.clone()
        })
        .collect()
}

/// Waits for reports to `parent`, giving a turn that ended on its own time to publish.
async fn wait_for_published_reports(
    session: &Session,
    parent: &crate::agent::control::AgentAssignmentId,
) -> Vec<InterAgentCommunication> {
    for _ in 0..100 {
        let reports = published_reports(session, parent);
        if !reports.is_empty() {
            return reports;
        }
        tokio::task::yield_now().await;
    }
    Vec::new()
}

/// A delegated followup creates a fresh child generation and loses its reservation to an
/// interrupt before its task starts. The retry keeps the first attempt's binding and then fails
/// before binding anything, so its give-up releases the generation: no turn ever runs in it and
/// the running parent must not be left waiting for a report from it.
#[tokio::test(start_paused = true)]
async fn child_generation_released_by_its_lost_start_does_not_hold_its_parent() {
    let (session, parent) = delegated_child_session().await;
    let runtime = &session.services.local_agent_runtime;

    let mut install_hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );
    let (submission, ()) = tokio::join!(
        handle(
            &session,
            delegated_followup(),
            TurnInputMode::StartOrSteer,
            "followup".to_string(),
        ),
        async {
            install_hold.reached().await;
            assert!(
                runtime.current_wake_assignment(session.thread_id).is_some(),
                "the first attempt creates a generation under the parent"
            );
            // The retry fails before it binds.
            let mut bind_hold = crate::tasks::hold_next_turn_start(
                session.thread_id,
                crate::tasks::TurnStartHoldPoint::InputBeforeBind,
            );
            session.abort_all_tasks(TurnAbortReason::Interrupted).await;
            install_hold.release();
            bind_hold.reached().await;
            bind_hold.fail_and_wait().await;
        },
    );
    assert!(
        submission.is_err(),
        "the retry's bind failed: {submission:?}"
    );

    assert_eq!(runtime.current_wake_assignment(session.thread_id), None);
    assert_eq!(
        runtime
            .classify_wake_turn_end(
                &parent,
                "parent-turn",
                crate::agent::control::TurnEndDisposition::Succeeded,
            )
            .await,
        Ok(crate::agent::control::AssignmentPhase::Completed),
        "the parent must not wait on a generation no turn ran"
    );
}

/// Loses a delegated followup's first start to an interrupt after it created a fresh child
/// generation and its parent's turn ended waiting on that generation. With `fail_retry`, the
/// retry's bind fails as well. Returns the submission and the generation the first attempt made.
async fn lose_followup_start_under_waiting_parent(
    session: &Arc<Session>,
    parent: &crate::agent::control::AgentAssignmentId,
    fail_retry: bool,
) -> (
    CodexResult<TurnInputSubmission>,
    crate::agent::control::AgentAssignmentId,
) {
    let runtime = &session.services.local_agent_runtime;
    let mut install_hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );
    tokio::join!(
        handle(
            session,
            delegated_followup(),
            TurnInputMode::StartOrSteer,
            "followup".to_string(),
        ),
        async {
            install_hold.reached().await;
            let generation = runtime
                .current_wake_assignment(session.thread_id)
                .expect("the first attempt creates a generation under the parent");
            assert_eq!(
                runtime
                    .classify_wake_turn_end(
                        parent,
                        "parent-turn",
                        crate::agent::control::TurnEndDisposition::Succeeded,
                    )
                    .await,
                Ok(crate::agent::control::AssignmentPhase::Waiting),
                "the parent's turn ends waiting on the followup's generation"
            );
            let bind_hold = fail_retry.then(|| {
                crate::tasks::hold_next_turn_start(
                    session.thread_id,
                    crate::tasks::TurnStartHoldPoint::InputBeforeBind,
                )
            });
            session.abort_all_tasks(TurnAbortReason::Interrupted).await;
            install_hold.release();
            if let Some(mut bind_hold) = bind_hold {
                bind_hold.reached().await;
                bind_hold.fail_and_wait().await;
            }
            generation
        },
    )
}

/// The first start of a delegated followup is lost to an interrupt and its retry starts. The
/// retry runs in the generation the first attempt made, so the waiting parent hears nothing until
/// that turn ends, and then only its report.
#[tokio::test(start_paused = true)]
async fn waiting_parent_hears_only_from_a_followup_whose_lost_start_is_retried() {
    let (session, parent) = delegated_child_session().await;
    let runtime = &session.services.local_agent_runtime;

    let (submission, generation) =
        lose_followup_start_under_waiting_parent(&session, &parent, /*fail_retry*/ false).await;
    assert_eq!(
        submission.expect("input should be valid"),
        TurnInputSubmission::Started {
            turn_id: "followup".to_string(),
            root_turn_id: "followup".to_string(),
        }
    );
    assert_eq!(
        runtime.current_wake_assignment(session.thread_id),
        Some(generation),
        "the retry starts in the first attempt's generation"
    );
    assert!(
        runtime.is_current_waiting_assignment(&parent),
        "nothing woke the parent"
    );
    assert_eq!(
        published_reports(&session, &parent),
        Vec::new(),
        "the parent must not hear that a running followup did no work"
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    let reports = wait_for_published_reports(&session, &parent).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        !reports[0]
            .content
            .contains(crate::session_prefix::UNSTARTED_CHILD_NOTE),
        "the report is the turn's own: {reports:?}"
    );
}

/// The first start of a delegated followup is lost to an interrupt and its retry fails too. Only
/// the give-up reports, once, that the generation did no work, and that report wakes the parent.
#[tokio::test(start_paused = true)]
async fn waiting_parent_hears_once_from_a_followup_whose_retried_start_fails() {
    let (session, parent) = delegated_child_session().await;
    let runtime = &session.services.local_agent_runtime;

    let (submission, generation) =
        lose_followup_start_under_waiting_parent(&session, &parent, /*fail_retry*/ true).await;
    assert!(
        submission.is_err(),
        "the retry's bind failed: {submission:?}"
    );
    assert_eq!(
        runtime.current_wake_assignment(session.thread_id),
        Some(generation),
        "the interrupted generation stays for its report"
    );
    let reports = published_reports(&session, &parent);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0]
            .content
            .contains(crate::session_prefix::UNSTARTED_CHILD_NOTE),
        "{reports:?}"
    );
    assert_eq!(runtime.claim_next_wake_assignment(), Some(parent));
}

/// A user turn admitted while wakeups are active still fences a previous automatic failure.
#[test_case(TurnInputMode::StartOrSteer; "replace or steer path")]
#[test_case(TurnInputMode::StartIfIdle; "start only path")]
#[tokio::test]
async fn user_turn_records_recovery_even_when_wakeups_are_active(mode: TurnInputMode) {
    let (session, _, _) = make_session_and_context_with_rx().await;
    let session = Arc::new(session);
    let failed_start_generation = session.input_queue.wakeup_generation();
    let mut hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );
    let (submission, ()) = tokio::join!(
        handle(
            &session,
            explicit_turn("user recovery"),
            mode,
            "user-recovery".to_string()
        ),
        async {
            hold.reached().await;
            assert!(!session.input_queue.wakeups_paused());
            assert!(
                !session
                    .input_queue
                    .suppress_automatic_starts(failed_start_generation)
            );
            assert!(!session.input_queue.automatic_starts_suppressed());
            hold.release();
        },
    );
    assert!(matches!(
        submission,
        Ok(TurnInputSubmission::Started { .. })
    ));
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Request metadata can never claim someone else's voice session or make an unbound voice handoff typed.
#[test]
fn native_realtime_origin_is_derived_from_host_admission() {
    let mut request = TurnInputRequest::user_input(Vec::new());
    request.user_input_extension_data.insert(
        "native_realtime_origin".to_owned(),
        serde_json::json!({"kind": "voice", "media_call_id": "forged"}),
    );
    assert_eq!(
        user_input_metadata(&mut request, /*realtime_admission*/ None).native_realtime_origin,
        NativeRealtimeOrigin::Typed,
    );
    request.start.turn_trigger = Some("realtime".to_owned());
    assert_eq!(
        user_input_metadata(&mut request, /*realtime_admission*/ None).native_realtime_origin,
        NativeRealtimeOrigin::Ambiguous,
    );
    for media_call_id in [Some("invalid/session_a"), None] {
        assert_eq!(
            user_input_metadata(
                &mut request,
                Some(RealtimeAdmission {
                    handoff_id: None,
                    media_call_id,
                })
            )
            .native_realtime_origin,
            NativeRealtimeOrigin::Ambiguous,
        );
    }
}

#[test]
fn native_realtime_origin_is_not_restored_from_queued_input() {
    let metadata = UserInputMetadata {
        native_realtime_origin: NativeRealtimeOrigin::Voice {
            media_call_id: "rtc_original".into(),
        },
        ..Default::default()
    };
    let mut queued = serde_json::to_value(metadata).unwrap();
    assert!(!queued.to_string().contains("rtc_original"));
    queued["native_realtime_origin"] =
        serde_json::json!({"kind":"voice", "media_call_id":"rtc_forged"});
    let restored: UserInputMetadata = serde_json::from_value(queued).unwrap();
    assert_eq!(
        restored.native_realtime_origin,
        NativeRealtimeOrigin::Ambiguous
    );
}

#[test]
fn dictation_metadata_is_captured_per_input_and_removed_from_responses() {
    use std::collections::HashMap;

    let mut request = TurnInputRequest::user_input(Vec::new())
        .with_responses_metadata(Some(HashMap::from([
            ("source".to_owned(), "codex".to_owned()),
            ("codex_app_used_dictation".to_owned(), "true".to_owned()),
        ])))
        .with_responses_metadata_patch(Some(HashMap::from([(
            "codex_app_used_dictation".to_owned(),
            "false".to_owned(),
        )])));
    assert_eq!(
        user_input_metadata(&mut request, /*realtime_admission*/ None).used_dictation,
        Some(false)
    );
    assert_eq!(
        request.responsesapi_client_metadata.replacement,
        Some(HashMap::from([("source".to_owned(), "codex".to_owned())]))
    );
    assert_eq!(
        request.responsesapi_client_metadata.patch,
        Some(HashMap::new())
    );
}

#[tokio::test]
async fn scored_prompt_keeps_its_submission_item_id() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    // A legacy steer can present the same UI client ID as an admitted steer.
    for id in [Some(first), None, Some(second)] {
        let mut request = TurnInputRequest::new(SubmittedTurnInput::UserInput {
            content: vec![ResolvedUserInput::text("identical input".into())],
            client_id: Some("same-client-id".into()),
        });
        request.user_item_uuid = id;
        handle(
            &session,
            request,
            TurnInputMode::Steer {
                expected_turn_id: turn.sub_id.clone(),
            },
            Uuid::now_v7().to_string(),
        )
        .await
        .unwrap();
    }
    let (pending, _) = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await;
    for input in pending {
        let TurnInput::UserInput {
            content,
            client_id,
            metadata,
        } = input.input
        else {
            panic!("expected admitted user input");
        };
        session
            .record_user_prompt_and_emit_turn_item(
                &turn,
                turn.model_info(),
                &content,
                client_id,
                metadata,
                codex_thread_store::PersistContext::Standard,
            )
            .await
            .expect("record user input");
    }
    let history = session.clone_history().await;
    let ids: Vec<_> = history
        .raw_items()
        .filter_map(|item| {
            if let ResponseItem::Message { role, id, .. } = item
                && role == "user"
            {
                id.as_ref().map(ToString::to_string)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], format!("msg_input_{first}"));
    assert!(!ids[1].starts_with("msg_input_"));
    assert_eq!(ids[2], format!("msg_input_{second}"));
    let ui_ids = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event.msg {
            codex_protocol::protocol::EventMsg::ItemCompleted(event) => {
                let item = codex_app_server_protocol::ThreadItemPayload::from(event.item);
                if let codex_app_server_protocol::ThreadItemPayload::UserMessage {
                    id,
                    client_id,
                    ..
                } = item
                {
                    assert_eq!(client_id.as_deref(), Some("same-client-id"));
                    return Some(id);
                }
                None
            }
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ui_ids.len(), 3);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Retried standalone `send_message_to_thread` outputs must rebind `receiver_turn_id` to the
/// turn they actually steer into, rather than keeping the abandoned turn's id.
#[tokio::test(start_paused = true)]
async fn retried_standalone_function_call_output_rebinds_receiver_turn_id_when_steered() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let output: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output",
        "name": "send_message_to_thread",
        "namespace": "codex_app",
        "output": "<codex_delegation><source_thread_id>0195b65f-9311-7d51-a211-a76f98141555</source_thread_id><input>please run tests</input></codex_delegation>",
    }))
    .expect("valid standalone send_message_to_thread output");

    let mut hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );
    let (submission, ()) = tokio::join!(
        handle(
            &session,
            TurnInputRequest::new(SubmittedTurnInput::ResponseItem(output)),
            TurnInputMode::StartOrSteer,
            "abandoned-turn".to_string(),
        ),
        async {
            hold.reached().await;
            session
                .spawn_task(
                    Arc::clone(&turn_context),
                    Vec::new(),
                    NeverEndingTask {
                        kind: TaskKind::Regular,
                        listen_to_cancellation_token: true,
                    },
                )
                .await;
            hold.release();
        },
    );

    assert_eq!(
        submission.expect("retried output should steer"),
        TurnInputSubmission::Steered {
            turn_id: turn_context.sub_id.clone(),
            root_turn_id: turn_context.sub_id.clone(),
        }
    );
    let pending = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await
        .0;
    let sender_messages = pending
        .iter()
        .find_map(|entry| match &entry.input {
            TurnInput::FunctionCallOutput {
                item,
                is_steer: true,
                ..
            } => item
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.sender_user_messages.as_deref()),
            _ => None,
        })
        .expect("steered standalone output should carry sender_user_messages");
    assert_eq!(sender_messages.receiver_turn_id, turn_context.sub_id);
    assert_ne!(sender_messages.receiver_turn_id, "abandoned-turn");

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Additional context stays unconsumed across lost reservations: context-only submissions keep
/// their context on a retried start, return `EmptyInput` without mutating session state if a
/// replacing turn wins, and prompt+context submissions preserve their context when steering.
#[tokio::test(start_paused = true)]
async fn additional_context_survives_lost_start_without_premature_consumption() {
    let context = BTreeMap::from([(
        "client_state".to_string(),
        AdditionalContextEntry::new("active tab".to_string(), AdditionalContextKind::Untrusted),
    )]);

    // 1. Context-only submission lost to an interrupt preserves context on retried start.
    {
        let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
        let mut hold = crate::tasks::hold_next_turn_start(
            session.thread_id,
            crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
        );
        let (submission, ()) = tokio::join!(
            handle(
                &session,
                TurnInputRequest::user_input(Vec::new()).with_additional_context(context.clone()),
                TurnInputMode::StartOrSteer,
                "ctx-only-retry".to_string(),
            ),
            async {
                hold.reached().await;
                session.abort_all_tasks(TurnAbortReason::Interrupted).await;
                hold.release();
            },
        );
        assert_eq!(
            submission.expect("context-only retry should start"),
            TurnInputSubmission::Started {
                turn_id: "ctx-only-retry".to_string(),
                root_turn_id: "ctx-only-retry".to_string(),
            }
        );
        let attached = session
            .active_turn
            .lock()
            .await
            .as_ref()
            .and_then(|turn| turn.task.as_ref())
            .and_then(|task| {
                task.turn_context
                    .extension_data
                    .get::<SubmittedAdditionalContext>()
            });
        assert_eq!(
            attached.as_deref(),
            Some(&SubmittedAdditionalContext(context.clone()))
        );
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }

    // 2. Context-only submission lost to a replacing turn returns EmptyInput without recording
    // context into history.
    {
        let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
        let history_before = session.clone_history().await.raw_items().len();
        let mut hold = crate::tasks::hold_next_turn_start(
            session.thread_id,
            crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
        );
        let (submission, ()) = tokio::join!(
            handle(
                &session,
                TurnInputRequest::user_input(Vec::new()).with_additional_context(context.clone()),
                TurnInputMode::StartOrSteer,
                "ctx-only-steer".to_string(),
            ),
            async {
                hold.reached().await;
                session
                    .spawn_task(
                        Arc::clone(&turn_context),
                        Vec::new(),
                        NeverEndingTask {
                            kind: TaskKind::Regular,
                            listen_to_cancellation_token: true,
                        },
                    )
                    .await;
                hold.release();
            },
        );
        assert_eq!(
            submission.expect("submission should return typed rejection"),
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::EmptyInput,
            }
        );
        assert_eq!(
            session.clone_history().await.raw_items().len(),
            history_before
        );
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }

    // 3. Prompt + context lost to a replacing turn delivers the context with the steered entry.
    {
        let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
        let mut hold = crate::tasks::hold_next_turn_start(
            session.thread_id,
            crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
        );
        let (submission, ()) = tokio::join!(
            handle(
                &session,
                explicit_turn("with context").with_additional_context(context.clone()),
                TurnInputMode::StartOrSteer,
                "prompt-with-ctx".to_string(),
            ),
            async {
                hold.reached().await;
                session
                    .spawn_task(
                        Arc::clone(&turn_context),
                        Vec::new(),
                        NeverEndingTask {
                            kind: TaskKind::Regular,
                            listen_to_cancellation_token: true,
                        },
                    )
                    .await;
                hold.release();
            },
        );
        assert_eq!(
            submission.expect("prompt+context retry should steer"),
            TurnInputSubmission::Steered {
                turn_id: turn_context.sub_id.clone(),
                root_turn_id: turn_context.sub_id.clone(),
            }
        );
        let pending = session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0;
        assert_eq!(
            pending
                .last()
                .and_then(|entry| entry.additional_context.as_ref()),
            Some(&SubmittedAdditionalContext(context))
        );
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

/// A `TaskKind::Regular` task that does not read pending input, matching `UserShellCommandTask`.
struct NonReadingRegularTask {
    release: Arc<tokio::sync::Notify>,
}

impl crate::tasks::SessionTask for NonReadingRegularTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "session_task.test_non_reading"
    }

    fn reads_pending_input(&self) -> bool {
        false
    }

    async fn run(
        self: Arc<Self>,
        _session: Arc<Session>,
        _ctx: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> crate::tasks::SessionTaskResult {
        tokio::select! {
            () = self.release.notified() => Ok(None),
            () = cancellation_token.cancelled() => Err(CodexErr::TurnAborted),
        }
    }
}

/// A user shell command replacing a reserved explicit start must not accept steers from the
/// retry (which would drop the held assignment and report "did no work" to a waiting parent).
/// Instead, the retry waits for the shell command to finish and starts in the same generation.
#[tokio::test(start_paused = true)]
async fn delegated_followup_waits_for_non_reading_shell_task_without_false_did_no_work_report() {
    use crate::tasks::SessionTask;
    assert!(
        !crate::tasks::UserShellCommandTask::new("true".to_string(), /*timeout_ms*/ None)
            .reads_pending_input()
    );

    let (session, parent) = delegated_child_session().await;
    let runtime = &session.services.local_agent_runtime;
    let shell_release = Arc::new(tokio::sync::Notify::new());
    let shell_turn = session.new_default_turn().await;
    let mut install_hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );

    let (submission, generation) = tokio::join!(
        handle(
            &session,
            delegated_followup(),
            TurnInputMode::StartOrSteer,
            "followup".to_string(),
        ),
        async {
            install_hold.reached().await;
            let generation = runtime
                .current_wake_assignment(session.thread_id)
                .expect("first attempt creates a child generation");
            assert_eq!(
                runtime
                    .classify_wake_turn_end(
                        &parent,
                        "parent-turn",
                        crate::agent::control::TurnEndDisposition::Succeeded,
                    )
                    .await,
                Ok(crate::agent::control::AssignmentPhase::Waiting)
            );
            session
                .spawn_task(
                    Arc::clone(&shell_turn),
                    Vec::new(),
                    NonReadingRegularTask {
                        release: Arc::clone(&shell_release),
                    },
                )
                .await;
            install_hold.release();
            // Let the retry observe the running non-reading task and block waiting for its slot.
            sleep(Duration::from_millis(50)).await;
            assert_eq!(
                published_reports(&session, &parent),
                Vec::new(),
                "waiting for a non-reading shell task must not report did-no-work"
            );
            shell_release.notify_one();
            generation
        },
    );

    assert_eq!(
        submission.expect("followup should start after shell finishes"),
        TurnInputSubmission::Started {
            turn_id: "followup".to_string(),
            root_turn_id: "followup".to_string(),
        }
    );
    assert_eq!(
        runtime.current_wake_assignment(session.thread_id),
        Some(generation),
        "followup must continue its original generation"
    );
    assert_eq!(
        published_reports(&session, &parent),
        Vec::new(),
        "waiting parent must not hear that a running followup did no work"
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// A long-running non-reading task must not be clobbered or spin-looped on when `start_or_steer`
/// times out waiting for its slot.
#[tokio::test(start_paused = true)]
async fn start_or_steer_times_out_cleanly_on_long_running_non_reading_task() {
    let (session, shell_turn, _rx) = make_session_and_context_with_rx().await;
    let shell_release = Arc::new(tokio::sync::Notify::new());
    session
        .spawn_task(
            Arc::clone(&shell_turn),
            Vec::new(),
            NonReadingRegularTask {
                release: Arc::clone(&shell_release),
            },
        )
        .await;

    let submission = handle(
        &session,
        explicit_turn("arrives during slow shell command"),
        TurnInputMode::StartOrSteer,
        "explicit".to_string(),
    )
    .await
    .expect("timeout should return typed NotIdle");

    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        }
    );
    assert!(
        session
            .active_turn
            .lock()
            .await
            .as_ref()
            .and_then(|turn| turn.task.as_ref())
            .is_some_and(|task| task.turn_context.sub_id == shell_turn.sub_id),
        "running non-reading task must not be overwritten on timeout"
    );
    shell_release.notify_one();
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Model warnings are emitted only once the regular task actually runs, not during a lost
/// reservation attempt.
#[tokio::test(start_paused = true)]
async fn lost_start_does_not_emit_model_warnings_before_task_starts() {
    // Steer case: lost reservation whose retry steers into a replacing turn emits zero warnings
    // for the lost attempt.
    {
        let (session, turn_context, rx) = make_session_and_context_with_rx().await;
        let request =
            explicit_turn("synthetic steer").with_thread_settings(ThreadSettingsOverrides {
                model: Some("synthetic-missing-model".to_string()),
                ..Default::default()
            });
        let mut hold = crate::tasks::hold_next_turn_start(
            session.thread_id,
            crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
        );
        let (submission, ()) = tokio::join!(
            handle(
                &session,
                request,
                TurnInputMode::StartOrSteer,
                "lost-warning-turn".to_string(),
            ),
            async {
                hold.reached().await;
                session
                    .spawn_task(
                        Arc::clone(&turn_context),
                        Vec::new(),
                        NeverEndingTask {
                            kind: TaskKind::Regular,
                            listen_to_cancellation_token: true,
                        },
                    )
                    .await;
                hold.release();
            },
        );
        assert_eq!(
            submission.expect("retry should steer"),
            TurnInputSubmission::Steered {
                turn_id: turn_context.sub_id.clone(),
                root_turn_id: turn_context.sub_id.clone(),
            }
        );
        let warnings: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| {
                event.id == "lost-warning-turn" && matches!(event.msg, EventMsg::Warning(_))
            })
            .collect();
        assert_eq!(
            warnings.len(),
            0,
            "lost reservation must not emit model warnings: {warnings:?}"
        );
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }

    // Retry-start case: lost reservation whose retry starts emits the synthetic model warning
    // once, not twice.
    {
        let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
        let request =
            explicit_turn("synthetic retry").with_thread_settings(ThreadSettingsOverrides {
                model: Some("synthetic-missing-model".to_string()),
                ..Default::default()
            });
        let mut hold = crate::tasks::hold_next_turn_start(
            session.thread_id,
            crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
        );
        let (submission, ()) = tokio::join!(
            handle(
                &session,
                request,
                TurnInputMode::StartOrSteer,
                "retried-warning-turn".to_string(),
            ),
            async {
                hold.reached().await;
                session.abort_all_tasks(TurnAbortReason::Interrupted).await;
                hold.release();
            },
        );
        assert_eq!(
            submission.expect("retry should start"),
            TurnInputSubmission::Started {
                turn_id: "retried-warning-turn".to_string(),
                root_turn_id: "retried-warning-turn".to_string(),
            }
        );
        let mut warning_count = 0;
        let mut saw_warning = false;
        for _ in 0..100 {
            while let Ok(event) = rx.try_recv() {
                if event.id == "retried-warning-turn"
                    && let EventMsg::Warning(warning) = event.msg
                    && warning
                        .message
                        .contains("Model metadata for `synthetic-missing-model`")
                {
                    warning_count += 1;
                    saw_warning = true;
                }
            }
            if saw_warning {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            warning_count, 1,
            "synthetic model warning must fire exactly once"
        );
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

/// Losing a reservation while waiting for worker execution admission (`admit_turn`) must not emit
/// `on_turn_start` / `on_turn_abort` lifecycle callbacks for the abandoned attempt.
#[tokio::test(start_paused = true)]
async fn lost_start_during_execution_admission_does_not_emit_turn_lifecycle() {
    struct LifecycleRecorder(Arc<std::sync::Mutex<Vec<(&'static str, String)>>>);

    impl codex_extension_api::TurnLifecycleContributor for LifecycleRecorder {
        fn on_turn_start<'a>(
            &'a self,
            input: codex_extension_api::TurnStartInput<'a>,
        ) -> codex_extension_api::ExtensionFuture<'a, ()> {
            let events = Arc::clone(&self.0);
            let turn_id = input.turn_id.to_owned();
            Box::pin(async move {
                events
                    .lock()
                    .expect("lifecycle lock")
                    .push(("start", turn_id));
            })
        }

        fn on_turn_abort<'a>(
            &'a self,
            _input: codex_extension_api::TurnAbortInput<'a>,
        ) -> codex_extension_api::ExtensionFuture<'a, ()> {
            let events = Arc::clone(&self.0);
            Box::pin(async move {
                events
                    .lock()
                    .expect("lifecycle lock")
                    .push(("abort", String::new()));
            })
        }
    }

    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut extensions =
        codex_extension_api::ExtensionRegistryBuilder::<crate::config::Config>::new();
    extensions.turn_lifecycle_contributor(Arc::new(LifecycleRecorder(Arc::clone(&events))));

    let source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: codex_protocol::ThreadId::new(),
        depth: 1,
        agent_path: Some(AgentPath::try_from("/root/worker").expect("agent path")),
        agent_nickname: None,
        agent_role: None,
    });
    let (mut session, _) =
        crate::session::tests::make_session_and_context_with_session_source(source.clone()).await;
    session.multi_agent_version =
        std::sync::OnceLock::from(codex_protocol::protocol::MultiAgentVersion::V2);
    session.services.extensions = Arc::new(extensions.build());
    let session = Arc::new(session);

    // Exhaust the single execution permit so the first start blocks in `admit_turn`.
    session
        .services
        .local_agent_runtime
        .initialize_execution_limit(/*max_threads*/ 1);
    let held_permit = session
        .services
        .agent_control
        .admit_turn(codex_protocol::protocol::MultiAgentVersion::V2, &source)
        .await
        .expect("acquire single execution permit");

    let mut install_hold = crate::tasks::hold_next_turn_start(
        session.thread_id,
        crate::tasks::TurnStartHoldPoint::InputBeforeInstall,
    );
    let (submission, ()) = tokio::join!(
        handle(
            &session,
            explicit_turn("admit-retry"),
            TurnInputMode::StartOrSteer,
            "admit-turn".to_string(),
        ),
        async {
            install_hold.reached().await;
            install_hold.release();
            // Let `start_task` enter `admit_turn` and block on the single permit.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            // Clear the reservation while blocked in `admit_turn`, then release the permit.
            session.abort_all_tasks(TurnAbortReason::Interrupted).await;
            drop(held_permit);
        },
    );

    assert_eq!(
        submission.expect("retry should start once permit is free"),
        TurnInputSubmission::Started {
            turn_id: "admit-turn".to_string(),
            root_turn_id: "admit-turn".to_string(),
        }
    );
    assert_eq!(
        *events.lock().expect("lifecycle lock"),
        vec![("start", "admit-turn".to_string())],
        "lost attempt blocked in admit_turn must not emit start->abort->start"
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}
