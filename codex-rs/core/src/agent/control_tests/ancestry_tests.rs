use super::*;
use crate::agent::control::AuthorizedRelationship;
use crate::agent::control::AuthorizedTarget;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn authorize_self_and_direct_transitive_descendants_and_refuse_non_descendants() {
    let (home, mut config) = test_config().await;
    config.features.enable(Feature::MultiAgentV2).unwrap();
    config.features.enable(Feature::Sqlite).unwrap();
    config.multi_agent_v2.agent_polling = AgentPolling::Enabled;
    config.multi_agent_v2.max_concurrent_threads_per_session = 8;
    config.agent_max_depth = 3;
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let (root_id, root) = harness.start_paginated_thread().await;
    let runtime = root.session.services.local_agent_runtime.clone();
    let control = runtime.control(root.session.session_id());

    let worker =
        spawn_v2_reload_test_child(&control, harness.config.clone(), &root, "worker").await;
    let worker_2 =
        spawn_v2_reload_test_child(&control, harness.config.clone(), &root, "worker_2").await;
    let worker_thread = harness.manager.get_thread(worker.thread_id).await.unwrap();
    let grandchild =
        spawn_v2_reload_test_child(&control, harness.config.clone(), &worker_thread, "sub").await;
    let worker_2_thread = harness
        .manager
        .get_thread(worker_2.thread_id)
        .await
        .unwrap();
    let cousin =
        spawn_v2_reload_test_child(&control, harness.config.clone(), &worker_2_thread, "sub").await;

    // Self allowed for root and subagent.
    let self_root = runtime
        .authorize_self_or_descendant(root_id, root_id)
        .await
        .expect("root self authorized");
    assert_eq!(self_root.relationship(), AuthorizedRelationship::SelfThread);
    assert_eq!(
        self_root.thread().map(|t| t.session.thread_id),
        Some(root_id)
    );

    let self_worker = runtime
        .authorize_self_or_descendant(worker.thread_id, worker.thread_id)
        .await
        .expect("worker self authorized");
    assert_eq!(
        self_worker.relationship(),
        AuthorizedRelationship::SelfThread
    );

    // authorize_descendant_only rejects self.
    assert!(
        runtime
            .authorize_descendant_only(root_id, root_id)
            .await
            .is_err()
    );

    // Direct and transitive descendants authorized.
    let direct = runtime
        .authorize_self_or_descendant(root_id, worker.thread_id)
        .await
        .expect("root -> worker authorized");
    assert_eq!(direct.relationship(), AuthorizedRelationship::Descendant);
    assert_eq!(
        direct.thread().map(|t| t.session.thread_id),
        Some(worker.thread_id)
    );

    let transitive = runtime
        .authorize_self_or_descendant(root_id, grandchild.thread_id)
        .await
        .expect("root -> grandchild authorized");
    assert_eq!(
        transitive.relationship(),
        AuthorizedRelationship::Descendant
    );
    assert_eq!(
        transitive.thread().map(|t| t.session.thread_id),
        Some(grandchild.thread_id)
    );

    let child_to_grandchild = runtime
        .authorize_descendant_only(worker.thread_id, grandchild.thread_id)
        .await
        .expect("worker -> grandchild authorized");
    assert_eq!(
        child_to_grandchild.relationship(),
        AuthorizedRelationship::Descendant
    );

    // Sibling, prefix-collision sibling, cousin, parent, and grandparent are refused.
    assert!(
        runtime
            .authorize_self_or_descendant(worker.thread_id, worker_2.thread_id)
            .await
            .is_err(),
        "sibling with shared path prefix must be refused"
    );
    assert!(
        runtime
            .authorize_self_or_descendant(worker.thread_id, cousin.thread_id)
            .await
            .is_err(),
        "cousin must be refused"
    );
    assert!(
        runtime
            .authorize_self_or_descendant(worker.thread_id, root_id)
            .await
            .is_err(),
        "parent must be refused"
    );
    assert!(
        runtime
            .authorize_self_or_descendant(grandchild.thread_id, root_id)
            .await
            .is_err(),
        "grandparent must be refused"
    );
    assert!(
        runtime
            .authorize_self_or_descendant(grandchild.thread_id, worker.thread_id)
            .await
            .is_err(),
        "direct parent must be refused"
    );

    // Explicitly closed descendant is refused.
    control.close_v2_agent(worker_2.thread_id).await.unwrap();
    assert!(
        runtime
            .authorize_self_or_descendant(root_id, worker_2.thread_id)
            .await
            .is_err(),
        "closed descendant must be refused"
    );
}

#[tokio::test]
async fn authorize_unloaded_open_descendant_does_not_reload() {
    let (home, mut config) = test_config().await;
    config.features.enable(Feature::MultiAgentV2).unwrap();
    config.features.enable(Feature::Sqlite).unwrap();
    config.multi_agent_v2.agent_polling = AgentPolling::Enabled;
    let harness = AgentControlHarness::new_with_config(home, config).await;
    let (root_id, root) = harness.start_paginated_thread().await;
    let runtime = root.session.services.local_agent_runtime.clone();
    let control = runtime.control(root.session.session_id());

    let idle = spawn_v2_reload_test_child(&control, harness.config.clone(), &root, "idle").await;
    let idle_thread = harness.manager.get_thread(idle.thread_id).await.unwrap();
    idle_thread
        .inject_response_items(vec![assistant_message(
            "idle persisted",
            Some(MessagePhase::FinalAnswer),
        )])
        .await
        .unwrap();
    idle_thread.session.mark_interrupted();
    *idle_thread.session.active_turn.lock().await = None;
    assert_eq!(
        harness
            .manager
            .try_evict_v2_thread(idle_thread)
            .await
            .unwrap(),
        ThreadEvictionOutcome::Evicted
    );
    assert!(harness.manager.get_thread(idle.thread_id).await.is_err());

    let authorized = runtime
        .authorize_self_or_descendant(root_id, idle.thread_id)
        .await
        .expect("unloaded open descendant must still authorize");
    assert!(matches!(
        authorized,
        AuthorizedTarget::Unloaded {
            relationship: AuthorizedRelationship::Descendant,
            ..
        }
    ));
    assert_eq!(
        authorized
            .metadata()
            .and_then(|meta| meta.agent_path.as_ref())
            .map(AgentPath::as_str),
        Some("/root/idle")
    );
    // Authorization must not reload the evicted child.
    assert!(harness.manager.get_thread(idle.thread_id).await.is_err());
}

#[tokio::test]
async fn authorize_refuses_cross_root_target_and_subscribed_unrelated_caller() {
    let (home, mut config) = test_config().await;
    config.features.enable(Feature::MultiAgentV2).unwrap();
    config.features.enable(Feature::Sqlite).unwrap();
    config.multi_agent_v2.agent_polling = AgentPolling::Enabled;
    let harness = AgentControlHarness::new_with_config(home, config).await;

    let (root_a_id, root_a) = harness.start_paginated_thread().await;
    let (root_b_id, root_b) = harness.start_paginated_thread().await;
    let runtime_a = root_a.session.services.local_agent_runtime.clone();
    let control_a = runtime_a.control(root_a.session.session_id());
    let runtime_b = root_b.session.services.local_agent_runtime.clone();
    let control_b = runtime_b.control(root_b.session.session_id());

    let child_b =
        spawn_v2_reload_test_child(&control_b, harness.config.clone(), &root_b, "child_b").await;

    // Cross-root target refusal: root A cannot inspect root B or root B's child.
    assert!(
        runtime_a
            .authorize_self_or_descendant(root_a_id, root_b_id)
            .await
            .is_err(),
        "cross-root root target must be refused"
    );
    assert!(
        runtime_a
            .authorize_self_or_descendant(root_a_id, child_b.thread_id)
            .await
            .is_err(),
        "cross-root descendant target must be refused"
    );

    // Even when runtime A holds a status subscription on root B, subscription is NOT ownership:
    // acting through unrelated caller root B must be refused.
    let _subscription = control_a
        .subscribe_status(root_b_id)
        .await
        .expect("status subscription succeeds");
    assert!(
        runtime_a
            .authorize_self_or_descendant(root_b_id, root_b_id)
            .await
            .is_err(),
        "subscribed unrelated caller inspecting itself through runtime A must be refused"
    );
    assert!(
        runtime_a
            .authorize_self_or_descendant(root_b_id, child_b.thread_id)
            .await
            .is_err(),
        "subscribed unrelated caller inspecting its own child through runtime A must be refused"
    );
    assert!(
        runtime_a
            .authorize_self_or_descendant(ThreadId::new(), root_a_id)
            .await
            .is_err(),
        "forged unknown caller id must be refused"
    );

    // Meanwhile, owned caller root B succeeds on its own child through runtime B.
    let owned = runtime_b
        .authorize_self_or_descendant(root_b_id, child_b.thread_id)
        .await
        .expect("owned caller root B succeeds on child_b");
    assert_eq!(owned.relationship(), AuthorizedRelationship::Descendant);
}
