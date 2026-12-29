use super::ThreadEvictionOutcome;
use super::ThreadEvictionPolicy;
use super::V2Residency;
use super::V2ResidencySlot;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::agent::LocalAgentControl;
use crate::agent::control::AssignmentPhase;
use crate::agent::control::TurnEndDisposition;
use crate::agent::control::coordinator::AgentWakeCoordinator;
use crate::agent::types::AgentMetadata;
use crate::codex_thread::CodexThread;
use crate::config::Config;
use crate::config::test_config;
use crate::session::SUBMISSION_CHANNEL_CAPACITY;
use crate::thread_manager::ThreadManagerState;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::turn_input::TurnStartOptions;
use pretty_assertions::assert_eq;
use std::sync::Arc;

#[tokio::test]
async fn residency_slot_reservation_unloads_oldest_idle_v2_agent() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, first_slot).await;
    mark_thread_completed(first.thread.as_ref()).await;

    // Public message submission must honor the same eviction gate as MAv2 sends.
    let eviction_gate = Arc::clone(&first.thread.residency_gate).write_owned().await;
    let communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker_1").unwrap(),
        Vec::new(),
        "queued notice".into(),
        /*trigger_turn*/ false,
    );
    let delivery = first.thread.submit(Op::InterAgentCommunication {
        communication: communication.clone(),
        start_options: Default::default(),
    });
    let injected = (0..=SUBMISSION_CHANNEL_CAPACITY)
        .map(|index| {
            let mut message = communication.clone();
            message.content = format!("injected notice {index}");
            message
        })
        .collect::<Vec<_>>();
    let injection = first.thread.inject_response_items(
        injected
            .iter()
            .map(InterAgentCommunication::to_model_input_item)
            .collect(),
    );
    tokio::pin!(delivery);
    tokio::pin!(injection);
    assert!(futures::poll!(delivery.as_mut()).is_pending());
    assert!(futures::poll!(injection.as_mut()).is_pending());
    drop(eviction_gate);
    delivery.await.expect("submit after eviction gate releases");
    // Drain each accepted prefix while the batch yields, then attempt capacity eviction.
    loop {
        tokio::task::yield_now().await;
        tokio::task::consume_budget().await;
        if let std::task::Poll::Ready(result) = futures::poll!(injection.as_mut()) {
            result.expect("inject after eviction gate releases");
            break;
        }
        first
            .thread
            .update_thread_settings(ThreadSettingsOverrides::default())
            .await
            .expect("dispatch the accepted prefix");
        assert_eq!(
            state
                .try_evict_v2_thread(
                    Arc::clone(&first.thread),
                    &membership,
                    ThreadEvictionPolicy::Standard
                )
                .await
                .unwrap(),
            ThreadEvictionOutcome::Busy,
        );
    }
    first
        .thread
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await
        .expect("dispatch queued notice before eviction");

    // Passive progress observers must not cause the session to discard a running
    // hook. Explicit capacity pressure below still uses the standard eviction policy.
    first
        .thread
        .session
        .hooks()
        .schedule_async_task(std::future::pending());
    assert_eq!(
        manager
            .try_evict_v2_thread_with_policy(
                Arc::clone(&first.thread),
                ThreadEvictionPolicy::PreserveSessionState,
            )
            .await
            .unwrap(),
        ThreadEvictionOutcome::Busy,
    );

    let second_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("second resident slot should evict the first idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    // A wake that began before eviction can still look for mail.
    let queue = &first.thread.session.input_queue;
    assert!(!queue.has_trigger_turn_mailbox_items().await);
    let retained = first
        .thread
        .session
        .services
        .local_agent_runtime
        .mailboxes
        .take(first.thread_id, |_| true);
    let expected = std::iter::once(communication)
        .chain(injected)
        .map(Into::into)
        .collect::<Vec<_>>();
    assert_eq!(retained, expected);
    let second = spawn_v2_subagent(&control, &state, config, root.thread_id, second_slot).await;

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
}

#[tokio::test]
async fn paused_v2_agent_holding_trigger_mail_is_not_unloadable() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let child =
        spawn_v2_subagent_unreserved(&control, &state, config, root.thread_id, "worker").await;
    mark_thread_completed(child.thread.as_ref()).await;
    assert!(super::is_unloadable(child.thread.as_ref()).await);

    // A wake turn that failed to bind pauses wakeups and holds its accepted trigger mail.
    let input_queue = &child.thread.session.input_queue;
    input_queue.pause_wakeups();
    input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                AgentPath::root(),
                AgentPath::try_from("/root/worker").expect("agent path"),
                Vec::new(),
                "held wake".to_string(),
                /*trigger_turn*/ true,
            )
            .into(),
            TurnStartOptions::default(),
        )
        .await;
    assert!(input_queue.wakeups_paused());
    assert_eq!(input_queue.trigger_turn_mailbox_count().await, 1);

    assert!(!super::is_unloadable(child.thread.as_ref()).await);
}

/// Unread controller mail can wake a paused durable sleep only to turn out to be a held report.
/// That wake releases its reservation and starts no empty turn; the report stays held.
#[tokio::test]
async fn paused_durable_sleep_wake_with_only_held_reports_starts_no_turn() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let child =
        spawn_v2_subagent_unreserved(&control, &state, config, root.thread_id, "worker").await;
    mark_thread_completed(child.thread.as_ref()).await;
    let session = &child.thread.session;
    session.input_queue.pause_wakeups();
    session
        .services
        .thread_extension_data
        .insert(codex_extension_items::sleep::SleepItem {
            id: "held-durable-sleep".to_string(),
            duration_ms: 60_000,
        });
    control
        .runtime
        .mailboxes
        .enqueue(
            child.thread_id,
            /*id*/ None,
            vec![
                InterAgentCommunication::new(
                    AgentPath::try_from("/root/worker/helper").expect("agent path"),
                    AgentPath::try_from("/root/worker").expect("agent path"),
                    Vec::new(),
                    "held report".to_string(),
                    /*trigger_turn*/ true,
                )
                .into(),
            ],
        )
        .expect("enqueue controller mail");

    let started = session.maybe_start_turn_for_pending_work().await;
    let no_active_turn = session.active_turn.lock().await.is_none();

    assert_eq!(
        (
            started,
            no_active_turn,
            session.input_queue.wakeups_paused(),
            session.input_queue.trigger_turn_mailbox_count().await,
        ),
        (crate::tasks::PendingWorkStartResult::Stale, true, true, 1)
    );
}

#[tokio::test]
async fn interrupted_v2_agent_is_lost_after_residency_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, first_slot).await;
    mark_thread_interrupted(first.thread.as_ref()).await;

    let second_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("second resident slot should evict the first interrupted idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    let second = spawn_v2_subagent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        second_slot,
    )
    .await;
    mark_thread_completed(second.thread.as_ref()).await;

    let err = control
        .ensure_v2_agent_loaded(config, first.thread_id, /*parent*/ None)
        .await
        .expect_err("evicted interrupted agent should stay lost");
    match err.details() {
        CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
        _ => panic!("expected ThreadNotFound, got {err:?}"),
    }

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
}

#[tokio::test]
async fn evicted_waiting_wake_agent_reports_interruption_once() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    control.runtime.enable_wake_mode();

    let coordinator = &control.runtime.wake_coordinator;
    let root_assignment = coordinator
        .begin_or_continue_assignment(
            root.thread_id,
            None,
            "evicted-interrupt-root-turn",
            /*allow_new_generation*/ true,
        )
        .expect("root assignment starts");
    let first_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &control.runtime.admit_start().expect("admit residency work"),
            ThreadId::new(),
        )
        .await
        .expect("first resident slot");
    let first_agent_path = AgentPath::try_from("/root/worker_1").expect("agent path");
    let first_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root.thread_id,
        depth: 1,
        agent_path: Some(first_agent_path.clone()),
        agent_nickname: None,
        agent_role: Some("worker".to_string()),
    });
    let first = spawn_v2_thread_spawn_agent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        first_source.clone(),
        Some(first_slot),
    )
    .await;
    control
        .runtime
        .registry
        .reserve_spawn_slot(/*max_threads*/ None)
        .expect("register evicted agent identity")
        .commit(AgentMetadata {
            agent_id: Some(first.thread_id),
            agent_path: Some(first_agent_path),
            agent_role: Some("worker".to_string()),
            ..Default::default()
        });

    let turn = first.thread.session.new_default_turn().await;
    let first_assignment = coordinator
        .reserve_child_assignment(root_assignment.clone(), first.thread_id)
        .expect("first child assignment is admitted")
        .commit()
        .expect("first child assignment commits");
    coordinator
        .begin_or_continue_assignment(
            first.thread_id,
            Some(root_assignment.clone()),
            &turn.sub_id,
            /*allow_new_generation*/ false,
        )
        .expect("first child turn starts");
    turn.agent_assignment
        .set(first_assignment.clone())
        .expect("turn binds to its assignment");
    let _leaf_assignment = coordinator
        .reserve_child_assignment(first_assignment.clone(), ThreadId::new())
        .expect("waiting child has unresolved descendant work")
        .commit()
        .expect("leaf reservation commits");
    assert_eq!(
        control
            .runtime
            .classify_wake_turn_end(
                &first_assignment,
                &turn.sub_id,
                TurnEndDisposition::Succeeded,
            )
            .await,
        Ok(AssignmentPhase::Waiting)
    );
    turn.agent_assignment_waiting
        .set(true)
        .expect("turn is marked as yielding");
    first
        .thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: turn.sub_id.clone(),
                started_at: None,
                last_agent_message: Some("waiting".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
                root_turn_id: None,
                client_turn_id: None,
            }),
        )
        .await;
    clear_active_turn(first.thread.as_ref()).await;
    assert_eq!(first.thread.agent_status().await, AgentStatus::Waiting);

    let second_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &control.runtime.admit_start().expect("admit residency work"),
            ThreadId::new(),
        )
        .await
        .expect("second resident slot evicts the waiting agent");
    assert!(manager.get_thread(first.thread_id).await.is_err());
    let _second = spawn_v2_subagent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        second_slot,
    )
    .await;

    control
        .interrupt_spawned_agent(root.thread_id, first.thread_id, MultiAgentVersion::V2)
        .await
        .expect("evicted wake assignment accepts interruption");
    assert_eq!(
        control.runtime.wake_assignment_status(first.thread_id),
        Some(AgentStatus::Interrupted)
    );
    let report = control
        .runtime
        .claim_next_report_for_delivery(&root_assignment)
        .expect("evicted interruption report can be claimed through delivery");
    assert!(
        report
            .communication
            .content
            .to_lowercase()
            .contains("interrupted")
    );
    let report_id = report.id.clone();
    assert!(report.mark_enqueued());
    assert!(
        control
            .runtime
            .acknowledge_terminal_report_mailbox_delivery(&report_id, root_assignment.thread_id)
    );
    control
        .interrupt_spawned_agent(root.thread_id, first.thread_id, MultiAgentVersion::V2)
        .await
        .expect("duplicate evicted interruption remains idempotent");
    assert!(
        control
            .runtime
            .claim_next_report_for_delivery(&root_assignment)
            .is_none()
    );
}

#[tokio::test]
async fn closing_interrupted_parent_cancels_and_releases_evicted_grandchild() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 3;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control.runtime.upgrade().expect("thread manager is live");
    control
        .runtime
        .registry
        .register_root_thread(root.thread_id);

    let child_path = AgentPath::try_from("/root/worker").expect("child path");
    let grandchild_path = AgentPath::try_from("/root/worker/helper").expect("grandchild path");
    let child_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &control.runtime.admit_start().expect("admit residency work"),
            ThreadId::new(),
        )
        .await
        .expect("reserve child residency");
    let child = spawn_v2_thread_spawn_agent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: root.thread_id,
            depth: 1,
            agent_path: Some(child_path.clone()),
            agent_nickname: None,
            agent_role: Some("worker".to_string()),
        }),
        Some(child_slot),
    )
    .await;
    control
        .runtime
        .registry
        .reserve_spawn_slot(/*max_threads*/ None)
        .expect("register child identity")
        .commit(AgentMetadata {
            agent_id: Some(child.thread_id),
            agent_path: Some(child_path.clone()),
            agent_role: Some("worker".to_string()),
            ..Default::default()
        });

    let grandchild_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &control.runtime.admit_start().expect("admit residency work"),
            ThreadId::new(),
        )
        .await
        .expect("reserve grandchild residency");
    let grandchild = spawn_v2_thread_spawn_agent(
        &control,
        &state,
        config.clone(),
        child.thread_id,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: child.thread_id,
            depth: 2,
            agent_path: Some(grandchild_path.clone()),
            agent_nickname: None,
            agent_role: Some("worker".to_string()),
        }),
        Some(grandchild_slot),
    )
    .await;
    control
        .runtime
        .registry
        .reserve_spawn_slot(/*max_threads*/ None)
        .expect("register grandchild identity")
        .commit(AgentMetadata {
            agent_id: Some(grandchild.thread_id),
            agent_path: Some(grandchild_path),
            agent_role: Some("worker".to_string()),
            ..Default::default()
        });
    mark_thread_completed(child.thread.as_ref()).await;
    mark_thread_completed(grandchild.thread.as_ref()).await;
    // Touch the child's residency, then release the pin so it stays evictable.
    drop(
        control
            .runtime
            .pin_v2_residency(&child.thread)
            .await
            .expect("pin child residency"),
    );

    let eviction_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &control.runtime.admit_start().expect("admit residency work"),
            ThreadId::new(),
        )
        .await
        .expect("third reservation evicts the least-recently-used grandchild");
    drop(eviction_slot);
    assert!(manager.get_thread(grandchild.thread_id).await.is_err());
    assert!(
        control
            .runtime
            .registry
            .agent_metadata_for_thread(grandchild.thread_id)
            .is_some()
    );

    let coordinator = &control.runtime.wake_coordinator;
    let root_assignment = coordinator
        .begin_or_continue_assignment(
            root.thread_id,
            None,
            "close-tree-root-turn",
            /*allow_new_generation*/ true,
        )
        .expect("root assignment starts");
    let child_assignment = coordinator
        .reserve_child_assignment(root_assignment.clone(), child.thread_id)
        .expect("child assignment is admitted")
        .commit()
        .expect("child assignment commits");
    coordinator
        .begin_or_continue_assignment(
            child.thread_id,
            Some(root_assignment.clone()),
            "close-tree-child-turn",
            /*allow_new_generation*/ false,
        )
        .expect("child turn starts");
    let grandchild_assignment = coordinator
        .reserve_child_assignment(child_assignment.clone(), grandchild.thread_id)
        .expect("grandchild assignment is admitted")
        .commit()
        .expect("grandchild assignment commits");
    coordinator
        .begin_or_continue_assignment(
            grandchild.thread_id,
            Some(child_assignment.clone()),
            "close-tree-grandchild-turn",
            /*allow_new_generation*/ false,
        )
        .expect("grandchild turn starts");
    assert_eq!(
        coordinator.classify_turn_end(
            &child_assignment,
            "close-tree-child-turn",
            TurnEndDisposition::Succeeded,
        ),
        Ok(AssignmentPhase::Waiting)
    );
    assert!(
        coordinator
            .interrupt_idle_assignment(&child_assignment, "close-tree-interrupt")
            .expect("interrupted child is still current")
    );
    assert!(control.runtime.publish_interrupted_assignment(
        &child_assignment,
        "close-tree-interrupt",
        child_path.clone(),
        /*note*/ None,
    ));

    let _ = control
        .close_agent(child.thread_id)
        .await
        .expect("close cancels the full registered subtree");

    assert!(manager.get_thread(grandchild.thread_id).await.is_err());
    assert!(
        control
            .runtime
            .registry
            .agent_metadata_for_thread(grandchild.thread_id)
            .is_none()
    );
    assert!(
        coordinator
            .current_assignment(grandchild.thread_id)
            .is_none()
    );
    let report = control
        .runtime
        .claim_next_report_for_delivery(&root_assignment)
        .expect("published interruption report remains deliverable after close");
    assert_eq!(report.sender_thread_id, child.thread_id);
    assert_eq!(report.communication.author, child_path);
    assert_eq!(report.communication.recipient, AgentPath::root());
    assert!(
        report
            .communication
            .content
            .to_lowercase()
            .contains("interrupted")
    );
    let report_id = report.id.clone();
    assert!(report.mark_enqueued());
    assert!(
        control
            .runtime
            .acknowledge_terminal_report_mailbox_delivery(&report_id, root_assignment.thread_id)
    );
    assert!(
        control
            .runtime
            .claim_next_report_for_delivery(&root_assignment)
            .is_none()
    );
    let _ = control.shutdown_live_agent(root.thread_id).await;
    let _ = grandchild_assignment;
}

/// Closing an interrupted child whose interruption report was already published leaves that
/// report deliverable to its parent and cleans up once acknowledged.
#[tokio::test]
async fn closing_interrupted_child_preserves_published_interruption_report_delivery() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control.runtime.upgrade().expect("thread manager is live");
    control.runtime.enable_wake_mode();
    control
        .runtime
        .registry
        .register_root_thread(root.thread_id);

    let child_path = AgentPath::try_from("/root/worker").expect("child path");
    let child = spawn_v2_thread_spawn_agent(
        &control,
        &state,
        config,
        root.thread_id,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: root.thread_id,
            depth: 1,
            agent_path: Some(child_path.clone()),
            agent_nickname: None,
            agent_role: Some("worker".to_string()),
        }),
        /*slot*/ None,
    )
    .await;
    control
        .runtime
        .registry
        .reserve_spawn_slot(/*max_threads*/ None)
        .expect("register child identity")
        .commit(AgentMetadata {
            agent_id: Some(child.thread_id),
            agent_path: Some(child_path.clone()),
            agent_role: Some("worker".to_string()),
            ..Default::default()
        });
    mark_thread_completed(child.thread.as_ref()).await;

    let coordinator = &control.runtime.wake_coordinator;
    let root_assignment = coordinator
        .begin_or_continue_assignment(
            root.thread_id,
            None,
            "close-report-root-turn",
            /*allow_new_generation*/ true,
        )
        .expect("root assignment starts");
    let child_assignment = coordinator
        .reserve_child_assignment(root_assignment.clone(), child.thread_id)
        .expect("child assignment is admitted")
        .commit()
        .expect("child assignment commits");
    coordinator
        .begin_or_continue_assignment(
            child.thread_id,
            Some(root_assignment.clone()),
            "close-report-child-turn",
            /*allow_new_generation*/ false,
        )
        .expect("child turn starts");
    assert!(
        coordinator
            .interrupt_idle_assignment(&child_assignment, "close-report-interrupt")
            .expect("interrupted child is still current")
    );
    assert!(control.runtime.publish_interrupted_assignment(
        &child_assignment,
        "close-report-interrupt",
        child_path.clone(),
        /*note*/ None,
    ));

    let _ = control
        .close_agent(child.thread_id)
        .await
        .expect("close child agent");

    let report = control
        .runtime
        .claim_next_report_for_delivery(&root_assignment)
        .expect("published interruption report remains deliverable after close");
    assert_eq!(report.sender_thread_id, child.thread_id);
    assert_eq!(report.communication.author, child_path);
    assert_eq!(report.communication.recipient, AgentPath::root());
    assert!(
        report
            .communication
            .content
            .to_lowercase()
            .contains("interrupted")
    );
    let report_id = report.id.clone();
    assert!(report.mark_enqueued());
    assert!(
        control
            .runtime
            .acknowledge_terminal_report_mailbox_delivery(&report_id, root_assignment.thread_id)
    );
    assert!(
        control
            .runtime
            .claim_next_report_for_delivery(&root_assignment)
            .is_none()
    );
    let _ = control.shutdown_live_agent(root.thread_id).await;
}

#[tokio::test]
async fn internal_agent_died_interrupt_publishes_one_upward_report() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 3;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control.runtime.upgrade().expect("thread manager is live");
    control.runtime.enable_wake_mode();
    control
        .runtime
        .registry
        .register_root_thread(root.thread_id);

    let child_path = AgentPath::try_from("/root/worker").expect("child path");
    let child_slot = control
        .reserve_v2_residency_slot(
            &state,
            &config,
            &control.runtime.admit_start().expect("admit residency work"),
            ThreadId::new(),
        )
        .await
        .expect("reserve child residency");
    let child = spawn_v2_thread_spawn_agent(
        &control,
        &state,
        config,
        root.thread_id,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: root.thread_id,
            depth: 1,
            agent_path: Some(child_path.clone()),
            agent_nickname: None,
            agent_role: Some("worker".to_string()),
        }),
        Some(child_slot),
    )
    .await;
    control
        .runtime
        .registry
        .reserve_spawn_slot(/*max_threads*/ None)
        .expect("register child identity")
        .commit(AgentMetadata {
            agent_id: Some(child.thread_id),
            agent_path: Some(child_path.clone()),
            agent_role: Some("worker".to_string()),
            ..Default::default()
        });

    let coordinator = &control.runtime.wake_coordinator;
    let root_assignment = coordinator
        .begin_or_continue_assignment(
            root.thread_id,
            None,
            "dead-child-root-turn",
            /*allow_new_generation*/ true,
        )
        .expect("root assignment starts");
    let child_assignment = coordinator
        .reserve_child_assignment(root_assignment.clone(), child.thread_id)
        .expect("child assignment is admitted")
        .commit()
        .expect("child assignment commits");
    coordinator
        .begin_or_continue_assignment(
            child.thread_id,
            Some(root_assignment.clone()),
            "dead-child-turn",
            /*allow_new_generation*/ false,
        )
        .expect("child turn starts");

    child.thread.io.tx_sub.close();
    control
        .interrupt_spawned_agent(root.thread_id, child.thread_id, MultiAgentVersion::V2)
        .await
        .expect("dead child interruption is reported as successful");

    assert!(manager.get_thread(child.thread_id).await.is_err());
    assert_eq!(
        coordinator.assignment_status(child.thread_id),
        Some(AgentStatus::Interrupted)
    );
    let report = control
        .runtime
        .claim_next_report_for_delivery(&root_assignment)
        .expect("interruption is reported to the parent");
    assert_eq!(report.sender_thread_id, child.thread_id);
    assert_eq!(report.communication.author, child_path);
    assert_eq!(report.communication.recipient, AgentPath::root());
    assert!(
        report
            .communication
            .content
            .to_lowercase()
            .contains("interrupted")
    );
    assert!(
        control
            .runtime
            .claim_next_report_for_delivery(&root_assignment)
            .is_none()
    );
    drop(report);

    let _ = control.shutdown_live_agent(root.thread_id).await;
    let _ = child_assignment;
}

#[test]
fn residency_slot_and_removal_release_wake_events() {
    let coordinator = Arc::new(AgentWakeCoordinator::default());
    let residency = Arc::new(V2Residency::new(Arc::clone(&coordinator)));
    let thread_id = ThreadId::new();
    residency.state().pending.push(thread_id);
    let slot = V2ResidencySlot {
        residency: Arc::clone(&residency),
        thread_id,
        committed: false,
    };
    let before_slot_release = coordinator.wake_event_epoch();
    drop(slot);
    assert!(coordinator.wake_event_epoch() > before_slot_release);

    residency.state().pending.push(thread_id);
    V2ResidencySlot {
        residency: Arc::clone(&residency),
        thread_id,
        committed: false,
    }
    .commit();
    let before_resident_removal = coordinator.wake_event_epoch();
    residency.remove(thread_id);
    assert!(coordinator.wake_event_epoch() > before_resident_removal);
}

async fn spawn_v2_thread_spawn_agent(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    source: SessionSource,
    slot: Option<V2ResidencySlot>,
) -> crate::thread_manager::NewThread {
    let worker = state
        .spawn_child_thread(
            crate::thread_manager::StartThreadOptions {
                session_source: Some(source),
                thread_source: Some(ThreadSource::Subagent),
                reserved_thread_id: slot.as_ref().map(|slot| slot.thread_id),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn v2 thread-spawn agent");
    if let Some(slot) = slot {
        slot.commit();
    }
    worker
}

/// Spawns a worker without a residency reservation.
async fn spawn_v2_subagent_unreserved(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    label: &str,
) -> crate::thread_manager::NewThread {
    state
        .spawn_child_thread(
            crate::thread_manager::StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Other(
                    label.to_string(),
                ))),
                thread_source: Some(ThreadSource::Subagent),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn v2 subagent")
}

async fn spawn_v2_subagent(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    slot: V2ResidencySlot,
) -> crate::thread_manager::NewThread {
    let worker = state
        .spawn_child_thread(
            crate::thread_manager::StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Other(
                    "worker".to_string(),
                ))),
                thread_source: Some(ThreadSource::Subagent),
                reserved_thread_id: Some(slot.thread_id),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn v2 subagent");
    slot.commit();
    worker
}

async fn mark_thread_completed(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn.sub_id.clone(),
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
    clear_active_turn(thread).await;
}

async fn mark_thread_interrupted(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some(turn.sub_id.clone()),
                client_turn_id: None,
                started_at: None,
                reason: TurnAbortReason::Interrupted,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn clear_active_turn(thread: &CodexThread) {
    // The fixture has no task runner to clear the turn after the terminal event.
    *thread.session.active_turn.lock().await = None;
}

#[test_case::test_case(crate::agent::control::WorkKind::Task; "tty_task_without_completion_record")]
#[test_case::test_case(crate::agent::control::WorkKind::Cell; "compatibility_cell_without_completion_record")]
#[test_case::test_case(crate::agent::control::WorkKind::Service; "service_without_completion_record")]
#[tokio::test]
async fn exclusive_eviction_recheck_retains_live_registration_and_startup_pin(
    kind: crate::agent::control::WorkKind,
) {
    let mut config = test_config().await;
    config.features.enable(Feature::MultiAgentV2).unwrap();
    let temp_home = tempfile::tempdir().unwrap();
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .unwrap();
    let control = manager.agent_control();
    let state = control.runtime.upgrade().unwrap();
    let membership = control.runtime.admit_start().unwrap();
    let child =
        spawn_v2_subagent_unreserved(&control, &state, config, root.thread_id, "work-owner").await;
    mark_thread_completed(child.thread.as_ref()).await;
    assert!(super::is_unloadable(&child.thread).await);
    let session = &child.thread.session;
    let turn = session.new_default_turn().await;
    let pin = control.runtime.pin_owned_work_owner(session).await.unwrap();
    assert!(pin.is_some());
    assert_eq!(
        state
            .try_evict_v2_thread(
                Arc::clone(&child.thread),
                &membership,
                ThreadEvictionPolicy::Standard
            )
            .await
            .unwrap(),
        super::ThreadEvictionOutcome::Busy
    );
    let work = control
        .runtime
        .reserve_owned_work(session, &turn, "owned-start", kind, None)
        .unwrap();
    work.mark_started();
    drop(pin);
    assert!(!session.services.async_completions.has_owned_work());
    assert_eq!(
        state
            .try_evict_v2_thread(
                Arc::clone(&child.thread),
                &membership,
                ThreadEvictionPolicy::Standard
            )
            .await
            .unwrap(),
        super::ThreadEvictionOutcome::Busy
    );
    work.mark_terminal();
    drop(work);
    assert!(super::is_unloadable(&child.thread).await);
    // A writer already holding the gate is rejected immediately, rather than awaited by a
    // nested producer whose originating dispatch may hold another read pin.
    let exclusive = Arc::clone(&child.thread.residency_gate)
        .try_write_owned()
        .unwrap();
    assert!(control.runtime.pin_owned_work_owner(session).await.is_err());
    drop(exclusive);
    assert_eq!(
        state
            .try_evict_v2_thread(
                Arc::clone(&child.thread),
                &membership,
                ThreadEvictionPolicy::Standard
            )
            .await
            .unwrap(),
        super::ThreadEvictionOutcome::Evicted
    );
    // Eviction does not turn a previously managed runtime into a standalone one.
    assert!(control.runtime.pin_owned_work_owner(session).await.is_err());
}

#[tokio::test]
async fn pin_owned_work_owner_allows_internal_sessions_hidden_from_manager_lookup() {
    let mut config = test_config().await;
    let temp_home = tempfile::tempdir().unwrap();
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let mut options = StartThreadOptions::new(config);
    options.session_source = Some(codex_protocol::protocol::SessionSource::Internal(
        codex_protocol::protocol::InternalSessionSource::Guardian,
    ));
    let internal = manager.start_thread(options).await.unwrap();
    assert!(manager.get_thread(internal.thread_id).await.is_err());

    let pin = internal
        .thread
        .session
        .services
        .local_agent_runtime
        .pin_owned_work_owner(&internal.thread.session)
        .await
        .expect("internal sessions must not fail residency pinning");
    assert!(pin.is_none());
}

#[tokio::test]
async fn waiting_wake_child_holding_ready_owned_completion_is_not_unloadable() {
    use crate::agent::control::WorkKind;
    use crate::session::async_completion::CompletionStatus;

    let mut config = test_config().await;
    config.features.enable(Feature::MultiAgentV2).unwrap();
    config
        .features
        .enable(Feature::AsyncProcessCompletion)
        .unwrap();
    let temp_home = tempfile::tempdir().unwrap();
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .unwrap();
    let control = manager.agent_control();
    let state = control.runtime.upgrade().unwrap();
    let membership = control.runtime.admit_start().unwrap();
    control.runtime.enable_wake_mode();
    let child =
        spawn_v2_subagent_unreserved(&control, &state, config, root.thread_id, "work-owner").await;
    let session = &child.thread.session;
    // Keep the dispatcher from starting a turn against the dummy provider while the open
    // assignment holds its ready completion record.
    session.input_queue.pause_wakeups();

    let coordinator = &control.runtime.wake_coordinator;
    let root_assignment = coordinator
        .begin_or_continue_assignment(
            root.thread_id,
            None,
            "ready-completion-root-turn",
            /*allow_new_generation*/ true,
        )
        .expect("root assignment starts");
    let child_turn = session.new_default_turn().await;
    let child_assignment = coordinator
        .reserve_child_assignment(root_assignment.clone(), child.thread_id)
        .expect("child assignment admitted")
        .commit()
        .expect("child assignment commits");
    coordinator
        .begin_or_continue_assignment(
            child.thread_id,
            Some(root_assignment),
            &child_turn.sub_id,
            /*allow_new_generation*/ false,
        )
        .expect("child turn starts");
    child_turn
        .agent_assignment
        .set(child_assignment.clone())
        .expect("bind child assignment");

    let work = control
        .runtime
        .reserve_owned_work(session, &child_turn, "ready-helper", WorkKind::Task, None)
        .expect("reserve finite work");
    work.mark_started();
    work.mark_yielded(true);
    let store = &session.services.async_completions;
    let mut reservation = store
        .reserve_with_lifecycle(
            child.thread_id,
            &child_turn,
            "ready-helper",
            99,
            None,
            &work,
        )
        .expect("reserve async completion");
    let publisher = reservation.register();
    drop(reservation);
    assert_eq!(
        control
            .runtime
            .classify_wake_turn_end(
                &child_assignment,
                &child_turn.sub_id,
                TurnEndDisposition::Succeeded,
            )
            .await,
        Ok(AssignmentPhase::Waiting)
    );
    mark_thread_completed(child.thread.as_ref()).await;

    // Producer exits and publishes a deliverable completion for the still-open assignment;
    // the retained record keeps both the completion store and lifecycle registration alive until
    // ordinary acceptance.
    work.mark_terminal();
    drop(work);
    publisher.publish(CompletionStatus::Exited(0), b"ready-tail", 0);

    assert!(control.runtime.has_live_owned_work(child.thread_id));
    assert!(store.has_owned_work());
    assert!(!super::is_unloadable(&child.thread).await);
    assert_eq!(
        state
            .try_evict_v2_thread(
                Arc::clone(&child.thread),
                &membership,
                ThreadEvictionPolicy::Standard,
            )
            .await
            .unwrap(),
        ThreadEvictionOutcome::Busy
    );

    let pending = store.pending();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].ready);
    store.accept_for_test(&[codex_protocol::ResponseItemId::from_server(
        pending[0].id.clone(),
    )]);
    assert!(!control.runtime.has_live_owned_work(child.thread_id));
    assert!(!store.has_owned_work());
    assert!(super::is_unloadable(&child.thread).await);
    assert_eq!(
        state
            .try_evict_v2_thread(
                Arc::clone(&child.thread),
                &membership,
                ThreadEvictionPolicy::Standard,
            )
            .await
            .unwrap(),
        ThreadEvictionOutcome::Evicted
    );
}
