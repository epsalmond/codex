//! Trusted same-runtime descendant ownership checks shared across controller operations.
//!
//! Name or ID resolution alone never authorizes inspection or mutation. Callers derive their
//! identity from the trusted invocation and must share the same `AgentRegistry` allocation as
//! both the controller and any target runtime.

use super::LocalAgentRuntime;
use super::target::closed_agent_error;
use crate::CodexThread;
use crate::agent::types::SpawnedDescendant;
use crate::agent::types::ThreadSpawnEdgeStatus;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use std::sync::Arc;

/// Verified ownership relation between a trusted caller and a target within the same runtime.
pub(crate) enum OwnedAgentTarget {
    /// The caller targeted itself.
    SelfThread {
        thread: Arc<CodexThread>,
        agent_path: Option<AgentPath>,
    },
    /// A direct or transitive open descendant whose runtime is currently loaded.
    LoadedDescendant {
        thread: Arc<CodexThread>,
        agent_path: Option<AgentPath>,
    },
    /// A direct or transitive open descendant whose runtime is not currently loaded.
    UnloadedDescendant {
        thread_id: ThreadId,
        agent_path: Option<AgentPath>,
    },
}

/// Verified descendant target state within the same runtime, distinguishing closed descendants
/// from unauthorized targets without implicitly reloading unloaded threads.
pub(crate) enum OwnedDescendantResolution {
    /// A direct or transitive open descendant whose runtime is currently loaded.
    Loaded { thread: Arc<CodexThread> },
    /// A direct or transitive open descendant whose runtime is not currently loaded.
    Unloaded,
    /// A direct or transitive descendant that is closed (or whose intermediate ancestor is closed).
    Closed,
}

enum SameRuntimeTarget {
    SelfThread {
        thread: Arc<CodexThread>,
        agent_path: Option<AgentPath>,
    },
    LoadedDescendant {
        thread: Arc<CodexThread>,
        agent_path: Option<AgentPath>,
    },
    UnloadedDescendant {
        thread_id: ThreadId,
        agent_path: Option<AgentPath>,
    },
    ClosedDescendant {
        label: String,
    },
}

pub(crate) fn unloaded_agent_context_settings_error(
    thread_id: ThreadId,
    agent_path: Option<&AgentPath>,
) -> CodexErr {
    let label = target_label(thread_id, agent_path);
    CodexErr::UnsupportedOperation(format!(
        "agent `{label}` is currently unloaded; context settings cannot be read or updated while unloaded and will not implicitly reload or start a turn"
    ))
}

pub(crate) fn unloaded_agent_maintenance_error(
    thread_id: ThreadId,
    agent_path: Option<&AgentPath>,
) -> CodexErr {
    let label = target_label(thread_id, agent_path);
    CodexErr::UnsupportedOperation(format!(
        "agent `{label}` is currently unloaded; context maintenance cannot run while unloaded and will not implicitly reload or start a turn"
    ))
}

impl LocalAgentRuntime {
    /// Verifies that `caller` belongs to this runtime and `target` is either `caller` itself
    /// or a direct/transitive open descendant in the same runtime.
    ///
    /// Never reloads an unloaded thread, starts a turn, or reads foreign runtimes.
    pub(crate) async fn verify_same_runtime_target(
        &self,
        caller: ThreadId,
        target: ThreadId,
    ) -> CodexResult<OwnedAgentTarget> {
        match self
            .verify_same_runtime_target_inner(caller, target)
            .await?
        {
            SameRuntimeTarget::SelfThread { thread, agent_path } => {
                Ok(OwnedAgentTarget::SelfThread { thread, agent_path })
            }
            SameRuntimeTarget::LoadedDescendant { thread, agent_path } => {
                Ok(OwnedAgentTarget::LoadedDescendant { thread, agent_path })
            }
            SameRuntimeTarget::UnloadedDescendant {
                thread_id,
                agent_path,
            } => Ok(OwnedAgentTarget::UnloadedDescendant {
                thread_id,
                agent_path,
            }),
            SameRuntimeTarget::ClosedDescendant { label } => Err(closed_agent_error(&label)),
        }
    }

    /// Resolves a direct/transitive descendant of `caller` in the same runtime, classifying
    /// loaded, unloaded, and closed descendants while rejecting self and unauthorized targets.
    ///
    /// Never reloads an unloaded thread, starts a turn, or reads foreign runtimes.
    pub(crate) async fn resolve_owned_descendant_target(
        &self,
        caller: ThreadId,
        target: ThreadId,
    ) -> CodexResult<OwnedDescendantResolution> {
        match self
            .verify_same_runtime_target_inner(caller, target)
            .await?
        {
            SameRuntimeTarget::SelfThread { .. } => Err(CodexErr::InvalidRequest(format!(
                "cannot target root thread `{target}`; only owned descendant subagents can be targeted"
            ))),
            SameRuntimeTarget::LoadedDescendant { thread, .. } => {
                Ok(OwnedDescendantResolution::Loaded { thread })
            }
            SameRuntimeTarget::UnloadedDescendant { .. } => Ok(OwnedDescendantResolution::Unloaded),
            SameRuntimeTarget::ClosedDescendant { .. } => Ok(OwnedDescendantResolution::Closed),
        }
    }

    async fn verify_same_runtime_target_inner(
        &self,
        caller: ThreadId,
        target: ThreadId,
    ) -> CodexResult<SameRuntimeTarget> {
        let state = self.upgrade()?;
        let caller_thread = state.get_thread(caller).await.map_err(|_| {
            CodexErr::UnsupportedOperation(format!(
                "caller thread `{caller}` is not loaded in this runtime"
            ))
        })?;
        if !Arc::ptr_eq(
            &self.registry,
            &caller_thread.session.services.local_agent_runtime.registry,
        ) {
            return Err(CodexErr::UnsupportedOperation(
                "caller does not belong to this agent runtime".to_string(),
            ));
        }
        if !caller_thread.is_running()
            || matches!(caller_thread.agent_status().await, AgentStatus::Shutdown)
        {
            return Err(closed_agent_error(&caller.to_string()));
        }
        self.ensure_agent_not_closed(caller)?;

        let caller_path = trusted_agent_path(
            &caller_thread.session_source,
            self.registry
                .agent_metadata_for_thread(caller)
                .and_then(|metadata| metadata.agent_path),
        )?;

        if target == caller {
            return Ok(SameRuntimeTarget::SelfThread {
                thread: caller_thread,
                agent_path: caller_path,
            });
        }

        let loaded_target = match state.get_thread(target).await {
            Ok(thread) => Some(thread),
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => None,
            Err(err) => return Err(err),
        };

        if let Some(target_thread) = &loaded_target {
            // Same-runtime registry identity and session ownership must hold before checking
            // lineage so foreign runtimes are rejected without leaking metadata.
            if !Arc::ptr_eq(
                &self.registry,
                &target_thread.session.services.local_agent_runtime.registry,
            ) || target_thread.session.session_id() != caller_thread.session.session_id()
                || target_thread.session_source.is_internal()
                || !matches!(
                    target_thread.session_source,
                    SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
                )
            {
                return Err(not_owned_descendant_error(caller_path.as_ref(), target));
            }
        }

        let descendants = state.list_spawned_descendants(caller).await?;
        let spawn_edge = descendants
            .iter()
            .find(|descendant| descendant.thread_id == target);
        if let Some(closed_path) = self.registry.closed_agent_path(target) {
            let was_descendant = spawn_edge.is_some()
                || caller_path
                    .as_ref()
                    .is_some_and(|caller_path| caller_path.is_ancestor_of(&closed_path));
            if was_descendant {
                return Ok(SameRuntimeTarget::ClosedDescendant {
                    label: closed_path.to_string(),
                });
            }
            return Err(not_owned_descendant_error(caller_path.as_ref(), target));
        }
        if spawn_edge
            .is_some_and(|descendant| descendant.edge_status == ThreadSpawnEdgeStatus::Closed)
        {
            let label = self
                .registry
                .agent_metadata_for_thread(target)
                .and_then(|metadata| metadata.agent_path)
                .map(|path| path.to_string())
                .unwrap_or_else(|| target.to_string());
            return Ok(SameRuntimeTarget::ClosedDescendant { label });
        }

        let target_meta = self.registry.agent_metadata_for_thread(target);
        let registered_target_path = target_meta
            .as_ref()
            .and_then(|metadata| metadata.agent_path.clone());
        let loaded_target_path = loaded_target
            .as_ref()
            .and_then(|thread| thread.session_source.get_agent_path());
        if let (Some(registered), Some(loaded)) = (&registered_target_path, &loaded_target_path)
            && registered != loaded
        {
            return Err(not_owned_descendant_error(caller_path.as_ref(), target));
        }
        let target_path = loaded_target_path.or(registered_target_path);

        if let (Some(caller_path), Some(target_path)) = (&caller_path, &target_path)
            && !caller_path.is_ancestor_of(target_path)
        {
            return Err(not_owned_descendant_error(Some(caller_path), target));
        }

        let in_open_spawn_graph = spawn_edge
            .is_some_and(|descendant| descendant.edge_status == ThreadSpawnEdgeStatus::Open);
        let in_open_registry_subtree = match (&caller_path, &target_path) {
            (Some(caller_path), Some(target_path))
                if target_meta.as_ref().and_then(|metadata| metadata.agent_id) == Some(target)
                    && caller_path.is_ancestor_of(target_path) =>
            {
                self.all_intermediate_paths_open(caller_path, target_path, &descendants)
            }
            _ => false,
        };
        if !(in_open_spawn_graph || in_open_registry_subtree) {
            return Err(not_owned_descendant_error(caller_path.as_ref(), target));
        }

        // Defense-in-depth: even when `in_open_spawn_graph` is true (for example, while a
        // subtree close has recorded tombstones before persisted edges flush), reject any
        // intermediate ancestor carrying a closed tombstone in the registry.
        if let (Some(caller_path), Some(target_path)) = (&caller_path, &target_path)
            && self.any_intermediate_path_has_closed_tombstone(caller_path, target_path)
        {
            let label = target_label(target, Some(target_path));
            return Ok(SameRuntimeTarget::ClosedDescendant { label });
        }
        if self
            .any_live_intermediate_has_closed_tombstone(&state, caller, target)
            .await
        {
            let label = target_label(target, target_path.as_ref());
            return Ok(SameRuntimeTarget::ClosedDescendant { label });
        }

        match loaded_target {
            Some(thread) => {
                if !thread.is_running()
                    || matches!(thread.agent_status().await, AgentStatus::Shutdown)
                {
                    let label = target_label(target, target_path.as_ref());
                    return Ok(SameRuntimeTarget::ClosedDescendant { label });
                }
                Ok(SameRuntimeTarget::LoadedDescendant {
                    thread,
                    agent_path: target_path,
                })
            }
            None => Ok(SameRuntimeTarget::UnloadedDescendant {
                thread_id: target,
                agent_path: target_path,
            }),
        }
    }

    /// Resolves `caller` itself or a currently loaded direct/transitive open descendant in
    /// the same runtime, rejecting unloaded descendants explicitly without reloading them.
    pub(crate) async fn resolve_loaded_context_settings_target(
        &self,
        caller: ThreadId,
        target: ThreadId,
    ) -> CodexResult<(Arc<CodexThread>, Option<AgentPath>)> {
        match self.verify_same_runtime_target(caller, target).await? {
            OwnedAgentTarget::SelfThread { thread, agent_path }
            | OwnedAgentTarget::LoadedDescendant { thread, agent_path } => Ok((thread, agent_path)),
            OwnedAgentTarget::UnloadedDescendant {
                thread_id,
                agent_path,
            } => Err(unloaded_agent_context_settings_error(
                thread_id,
                agent_path.as_ref(),
            )),
        }
    }

    /// Resolves a currently loaded direct/transitive open descendant in the same runtime
    /// for explicit Shake/Compact maintenance, rejecting self, unauthorized threads, closed
    /// descendants, and unloaded descendants without reloading them.
    pub(crate) async fn resolve_loaded_descendant_maintenance_target(
        &self,
        caller: ThreadId,
        target: ThreadId,
    ) -> CodexResult<(Arc<CodexThread>, AgentPath, AgentPath)> {
        let caller_path = self
            .registry
            .agent_metadata_for_thread(caller)
            .and_then(|metadata| metadata.agent_path)
            .unwrap_or_else(AgentPath::root);
        match self.verify_same_runtime_target(caller, target).await? {
            OwnedAgentTarget::SelfThread { .. } => Err(CodexErr::InvalidRequest(
                "Context maintenance tools target an owned descendant agent, not the calling thread."
                    .to_string(),
            )),
            OwnedAgentTarget::LoadedDescendant { thread, agent_path } => {
                let child_path = agent_path
                    .or_else(|| thread.session_source.get_agent_path())
                    .ok_or_else(|| {
                        CodexErr::UnsupportedOperation(format!(
                            "target agent `{target}` is missing a canonical agent path"
                        ))
                    })?;
                Ok((thread, caller_path, child_path))
            }
            OwnedAgentTarget::UnloadedDescendant {
                thread_id,
                agent_path,
            } => Err(unloaded_agent_maintenance_error(
                thread_id,
                agent_path.as_ref(),
            )),
        }
    }

    fn all_intermediate_paths_open(
        &self,
        caller_path: &AgentPath,
        target_path: &AgentPath,
        descendants: &[SpawnedDescendant],
    ) -> bool {
        let Some(relative) = target_path
            .as_str()
            .strip_prefix(caller_path.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let mut current = caller_path.clone();
        let segments: Vec<&str> = relative.split('/').collect();
        // Check strictly intermediate ancestors; `target_path` itself is checked by the caller.
        for segment in segments.iter().take(segments.len().saturating_sub(1)) {
            let Ok(next) = current.join(segment) else {
                return false;
            };
            let Some(intermediate_id) = self.registry.agent_id_for_path(&next) else {
                return false;
            };
            if self.registry.closed_agent_path(intermediate_id).is_some()
                || descendants.iter().any(|descendant| {
                    descendant.thread_id == intermediate_id
                        && descendant.edge_status == ThreadSpawnEdgeStatus::Closed
                })
            {
                return false;
            }
            current = next;
        }
        true
    }

    fn any_intermediate_path_has_closed_tombstone(
        &self,
        caller_path: &AgentPath,
        target_path: &AgentPath,
    ) -> bool {
        let Some(relative) = target_path
            .as_str()
            .strip_prefix(caller_path.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let mut current = caller_path.clone();
        let segments: Vec<&str> = relative.split('/').collect();
        for segment in segments.iter().take(segments.len().saturating_sub(1)) {
            let Ok(next) = current.join(segment) else {
                return true;
            };
            match self.registry.agent_id_for_path(&next) {
                Some(intermediate_id) => {
                    if self.registry.closed_agent_path(intermediate_id).is_some() {
                        return true;
                    }
                }
                None => {
                    if self.registry.is_closed_agent_path(&next) {
                        return true;
                    }
                }
            }
            current = next;
        }
        false
    }

    async fn any_live_intermediate_has_closed_tombstone(
        &self,
        state: &crate::thread_manager::ThreadManagerState,
        caller: ThreadId,
        target: ThreadId,
    ) -> bool {
        let parent_by_child: std::collections::HashMap<ThreadId, ThreadId> = state
            .list_live_thread_spawn_edges()
            .await
            .into_iter()
            .map(|(parent, child)| (child, parent))
            .collect();
        let mut visited = std::collections::HashSet::from([target]);
        let mut current = target;
        while let Some(&parent) = parent_by_child.get(&current) {
            if parent == caller {
                break;
            }
            if self.registry.closed_agent_path(parent).is_some() {
                return true;
            }
            if !visited.insert(parent) {
                break;
            }
            current = parent;
        }
        false
    }
}

fn trusted_agent_path(
    source: &SessionSource,
    registered_path: Option<AgentPath>,
) -> CodexResult<Option<AgentPath>> {
    if !source.is_non_root_agent() {
        return Ok(Some(AgentPath::root()));
    }
    let Some(source_path) = source.get_agent_path() else {
        return Ok(None);
    };
    if registered_path
        .as_ref()
        .is_some_and(|registered| registered != &source_path)
    {
        return Err(CodexErr::UnsupportedOperation(
            "caller agent path metadata is inconsistent with the runtime registry".to_string(),
        ));
    }
    Ok(Some(source_path))
}

fn target_label(thread_id: ThreadId, agent_path: Option<&AgentPath>) -> String {
    agent_path
        .map(ToString::to_string)
        .unwrap_or_else(|| thread_id.to_string())
}

fn not_owned_descendant_error(caller_path: Option<&AgentPath>, target: ThreadId) -> CodexErr {
    match caller_path {
        Some(caller_path) => CodexErr::UnsupportedOperation(format!(
            "target `{target}` is not an owned open descendant of `{caller_path}`"
        )),
        None => CodexErr::UnsupportedOperation(format!(
            "target `{target}` is not an owned open descendant"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThreadManager;
    use crate::agent::api::AgentInput;
    use crate::agent::api::SpawnRequest;
    use crate::agent::types::AgentMessage;
    use crate::agent::types::MessageDeliveryMode;
    use crate::agent::types::SpawnAgentOptions;
    use crate::config::Config;
    use crate::config::ConfigBuilder;
    use crate::init_state_db;
    use crate::thread_manager::StartThreadOptions;
    use codex_features::AgentPolling;
    use codex_features::Feature;
    use codex_login::CodexAuth;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::SubAgentSource;
    use tempfile::TempDir;

    async fn test_config() -> (TempDir, Config) {
        let home = TempDir::new().expect("tempdir");
        let mut config = ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .build()
            .await
            .expect("config");
        config
            .features
            .enable(Feature::MultiAgentV2)
            .expect("enable multi-agent v2");
        config.multi_agent_v2.agent_polling = AgentPolling::Enabled;
        config.multi_agent_v2.max_concurrent_threads_per_session = 8;
        config.agent_max_depth = 3;
        config.model_provider.base_url = Some("http://127.0.0.1:0/v1".to_string());
        (home, config)
    }

    async fn make_manager(config: &Config) -> ThreadManager {
        let state_db = init_state_db(config).await;
        ThreadManager::with_models_provider_home_and_state_for_tests(
            CodexAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.codex_home.to_path_buf(),
            Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
            state_db,
        )
    }

    async fn spawn_v2_child(
        parent: &Arc<CodexThread>,
        config: &Config,
        name: &str,
        depth: i32,
    ) -> Arc<CodexThread> {
        let parent_path = parent
            .session_source
            .get_agent_path()
            .unwrap_or_else(AgentPath::root);
        let child_path = parent_path.join(name).expect("valid child path");
        let source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: parent.session.thread_id,
            depth,
            agent_path: Some(child_path),
            agent_nickname: None,
            agent_role: None,
        });
        let (live, _) = parent
            .session
            .services
            .agent_control
            .spawn(SpawnRequest {
                caller: parent.session.thread_id,
                config: config.clone(),
                input: AgentInput::Message {
                    message: AgentMessage::Plaintext("work".to_string()),
                    mode: MessageDeliveryMode::TriggerTurn,
                    source_tool_call_id: None,
                    source_response_id: None,
                },
                source,
                options: SpawnAgentOptions::default(),
            })
            .await
            .expect("spawn child");
        parent
            .session
            .services
            .local_agent_runtime
            .upgrade()
            .expect("manager")
            .get_thread(live.thread_id)
            .await
            .expect("loaded child")
    }

    #[tokio::test]
    async fn verifies_self_direct_transitive_and_rejects_non_descendants_and_foreign_runtimes() {
        let (_home, config) = test_config().await;
        let manager = make_manager(&config).await;

        let root_a = manager
            .start_thread(StartThreadOptions::new(config.clone()))
            .await
            .expect("start root A")
            .thread;
        let root_b = manager
            .start_thread(StartThreadOptions::new(config.clone()))
            .await
            .expect("start root B")
            .thread;

        let worker = spawn_v2_child(&root_a, &config, "worker", 1).await;
        let worker_2 = spawn_v2_child(&root_a, &config, "worker_2", 1).await;
        let sub = spawn_v2_child(&worker, &config, "sub", 2).await;
        let cousin = spawn_v2_child(&worker_2, &config, "cousin", 2).await;
        let foreign_child = spawn_v2_child(&root_b, &config, "worker", 1).await;

        let runtime_a = &root_a.session.services.local_agent_runtime;
        let runtime_b = &root_b.session.services.local_agent_runtime;

        // Self succeeds.
        assert!(matches!(
            runtime_a
                .verify_same_runtime_target(root_a.session.thread_id, root_a.session.thread_id)
                .await
                .expect("root self"),
            OwnedAgentTarget::SelfThread { agent_path: Some(p), .. } if p == AgentPath::root()
        ));
        assert!(matches!(
            runtime_a
                .verify_same_runtime_target(worker.session.thread_id, worker.session.thread_id)
                .await
                .expect("worker self"),
            OwnedAgentTarget::SelfThread { agent_path: Some(p), .. } if p.as_str() == "/root/worker"
        ));

        // Direct and transitive open descendants succeed.
        assert!(matches!(
            runtime_a
                .verify_same_runtime_target(root_a.session.thread_id, worker.session.thread_id)
                .await
                .expect("direct child"),
            OwnedAgentTarget::LoadedDescendant { agent_path: Some(p), .. } if p.as_str() == "/root/worker"
        ));
        assert!(matches!(
            runtime_a
                .verify_same_runtime_target(root_a.session.thread_id, sub.session.thread_id)
                .await
                .expect("transitive grandchild"),
            OwnedAgentTarget::LoadedDescendant { agent_path: Some(p), .. } if p.as_str() == "/root/worker/sub"
        ));
        assert!(matches!(
            runtime_a
                .verify_same_runtime_target(worker.session.thread_id, sub.session.thread_id)
                .await
                .expect("child to grandchild"),
            OwnedAgentTarget::LoadedDescendant { agent_path: Some(p), .. } if p.as_str() == "/root/worker/sub"
        ));

        // Sibling and prefix-collision sibling (`/root/worker_2` from `/root/worker`) fail.
        assert!(
            runtime_a
                .verify_same_runtime_target(worker.session.thread_id, worker_2.session.thread_id)
                .await
                .is_err()
        );
        assert!(
            runtime_a
                .verify_same_runtime_target(worker_2.session.thread_id, worker.session.thread_id)
                .await
                .is_err()
        );

        // Cousin fails.
        assert!(
            runtime_a
                .verify_same_runtime_target(sub.session.thread_id, cousin.session.thread_id)
                .await
                .is_err()
        );
        assert!(
            runtime_a
                .verify_same_runtime_target(worker.session.thread_id, cousin.session.thread_id)
                .await
                .is_err()
        );

        // Ancestors (parent and root) fail.
        assert!(
            runtime_a
                .verify_same_runtime_target(worker.session.thread_id, root_a.session.thread_id)
                .await
                .is_err()
        );
        assert!(
            runtime_a
                .verify_same_runtime_target(sub.session.thread_id, worker.session.thread_id)
                .await
                .is_err()
        );
        assert!(
            runtime_a
                .verify_same_runtime_target(sub.session.thread_id, root_a.session.thread_id)
                .await
                .is_err()
        );

        // Foreign / cross-runtime targets and cross-runtime caller spoofing fail.
        assert!(
            runtime_a
                .verify_same_runtime_target(root_a.session.thread_id, root_b.session.thread_id)
                .await
                .is_err()
        );
        assert!(
            runtime_a
                .verify_same_runtime_target(
                    root_a.session.thread_id,
                    foreign_child.session.thread_id,
                )
                .await
                .is_err()
        );
        assert!(
            runtime_b
                .verify_same_runtime_target(root_a.session.thread_id, worker.session.thread_id)
                .await
                .is_err()
        );
        assert!(
            runtime_a
                .verify_same_runtime_target(root_a.session.thread_id, ThreadId::new())
                .await
                .is_err()
        );

        // Closed descendant fails explicitly as closed.
        root_a
            .session
            .services
            .agent_control
            .close_v2_agent(worker_2.session.thread_id)
            .await
            .expect("close worker_2");
        let closed_err = runtime_a
            .verify_same_runtime_target(root_a.session.thread_id, worker_2.session.thread_id)
            .await
            .err()
            .expect("closed worker_2 must fail");
        assert!(
            closed_err.to_string().contains("closed"),
            "expected closed error, got: {closed_err}"
        );
        // Closed grandchild in closed subtree also fails as closed.
        let closed_grandchild_err = runtime_a
            .verify_same_runtime_target(root_a.session.thread_id, cousin.session.thread_id)
            .await
            .err()
            .expect("closed cousin must fail");
        assert!(
            closed_grandchild_err.to_string().contains("closed"),
            "expected closed error, got: {closed_grandchild_err}"
        );

        // Unloaded open descendant is classified as UnloadedDescendant and rejected without reload.
        // Wait until `sub` settles (its initial turn fails immediately against unreachable mock URL)
        // or interrupt it so eviction succeeds cleanly.
        let _ = sub.shutdown_and_wait().await;
        // Simulate eviction by removing `sub` from `manager.threads` while keeping it open in registry.
        let state = runtime_a.upgrade().expect("state");
        let _ = state.remove_thread(&sub.session.thread_id).await;
        assert!(state.get_thread(sub.session.thread_id).await.is_err());

        assert!(matches!(
            runtime_a
                .verify_same_runtime_target(root_a.session.thread_id, sub.session.thread_id)
                .await
                .expect("unloaded descendant classification"),
            OwnedAgentTarget::UnloadedDescendant { thread_id, agent_path: Some(p) }
                if thread_id == sub.session.thread_id && p.as_str() == "/root/worker/sub"
        ));
        let unloaded_err = runtime_a
            .resolve_loaded_context_settings_target(root_a.session.thread_id, sub.session.thread_id)
            .await
            .err()
            .expect("unloaded target must fail loaded resolution");
        assert!(
            unloaded_err.to_string().contains("unloaded"),
            "expected unloaded error, got: {unloaded_err}"
        );
        // Confirm it was NOT implicitly reloaded.
        assert!(state.get_thread(sub.session.thread_id).await.is_err());

        // Non-root caller whose source path disagrees with registry metadata fails closed.
        let mismatched_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: root_a.session.thread_id,
            depth: 1,
            agent_path: Some(AgentPath::try_from("/root/worker").expect("valid path")),
            agent_nickname: None,
            agent_role: None,
        });
        assert!(
            trusted_agent_path(
                &mismatched_source,
                Some(AgentPath::try_from("/root/other").expect("valid path")),
            )
            .is_err()
        );

        // Recording a closed tombstone on an intermediate ancestor rejects a still-loaded
        // descendant even when the persisted spawn graph still reports an open edge.
        let mid = spawn_v2_child(&root_a, &config, "mid", 1).await;
        let leaf = spawn_v2_child(&mid, &config, "leaf", 2).await;
        runtime_a.registry.record_closed_agents([(
            mid.session.thread_id,
            AgentPath::try_from("/root/mid").expect("valid path"),
        )]);
        let tombstone_err = runtime_a
            .verify_same_runtime_target(root_a.session.thread_id, leaf.session.thread_id)
            .await
            .err()
            .expect("tombstoned intermediate must reject descendant");
        assert!(
            tombstone_err.to_string().contains("closed"),
            "expected closed error for tombstoned intermediate, got: {tombstone_err}"
        );
    }

    #[tokio::test]
    async fn send_root_agent_message_if_active_is_atomic_and_never_wakes_or_reloads_idle_targets() {
        use crate::RootAgentMessageSendOutcome;
        use crate::state::ActiveTurn;
        use crate::state::MailboxDeliveryPhase;
        use std::time::Duration;

        let (_home, config) = test_config().await;
        let manager = make_manager(&config).await;

        let root = manager
            .start_thread(StartThreadOptions::new(config.clone()))
            .await
            .expect("start root")
            .thread;
        let worker = spawn_v2_child(&root, &config, "worker", 1).await;
        let sub = spawn_v2_child(&worker, &config, "sub", 2).await;

        // Interrupt worker's initial turn (unreachable mock URL otherwise retries with backoff)
        // so it transitions deterministically to idle.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if worker.has_active_turn().await {
                    let _ = worker.submit(codex_protocol::protocol::Op::Interrupt).await;
                } else if !matches!(worker.agent_status().await, AgentStatus::PendingInit) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker becomes idle");
        let _ = worker.session.input_queue.drain_mailbox().await;

        // 1. Idle child returns AlreadyIdle, leaves mailbox empty, and starts no turn.
        let idle_outcome = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                worker.session.thread_id,
                "wrap up".to_string(),
            )
            .await
            .expect("idle send outcome");
        assert_eq!(idle_outcome, RootAgentMessageSendOutcome::AlreadyIdle);
        assert!(
            !worker.session.input_queue.has_pending_mailbox_items().await,
            "idle child must not retain stale wrap-up mail"
        );
        assert!(!worker.has_active_turn().await);

        // 2. Active turn that already entered MailboxDeliveryPhase::NextTurn returns AlreadyIdle
        // without enqueuing stale mail for a later turn.
        let turn = ActiveTurn::default();
        let turn_state = Arc::clone(&turn.turn_state);
        turn_state
            .lock()
            .await
            .set_mailbox_delivery_phase(MailboxDeliveryPhase::NextTurn);
        *worker.session.active_turn.lock().await = Some(turn);
        let next_turn_outcome = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                worker.session.thread_id,
                "wrap up".to_string(),
            )
            .await
            .expect("next-turn phase send outcome");
        assert_eq!(next_turn_outcome, RootAgentMessageSendOutcome::AlreadyIdle);
        assert!(
            !worker.session.input_queue.has_pending_mailbox_items().await,
            "finishing turn in NextTurn phase must not accept wrap-up mail"
        );

        // 2b. Active turn in teardown (`finishing.is_some()`) also returns AlreadyIdle without
        // enqueuing stale mail even if MailboxDeliveryPhase is still CurrentTurn.
        turn_state
            .lock()
            .await
            .accept_mailbox_delivery_for_current_turn();
        {
            let mut active = worker.session.active_turn.lock().await;
            active.as_mut().expect("active turn").finishing =
                Some(tokio_util::sync::CancellationToken::new());
        }
        let finishing_outcome = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                worker.session.thread_id,
                "wrap up".to_string(),
            )
            .await
            .expect("finishing turn send outcome");
        assert_eq!(finishing_outcome, RootAgentMessageSendOutcome::AlreadyIdle);
        assert!(
            !worker.session.input_queue.has_pending_mailbox_items().await,
            "turn in teardown (finishing) must not accept wrap-up mail"
        );
        {
            let mut active = worker.session.active_turn.lock().await;
            active.as_mut().expect("active turn").finishing = None;
        }

        // 3. Active turn in MailboxDeliveryPhase::CurrentTurn atomically accepts exactly one
        // root-authored QueueOnly message.
        turn_state
            .lock()
            .await
            .accept_mailbox_delivery_for_current_turn();
        let queued_outcome = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                worker.session.thread_id,
                "please wrap up now".to_string(),
            )
            .await
            .expect("active turn send outcome");
        match queued_outcome {
            RootAgentMessageSendOutcome::Queued { submission_id } => {
                assert!(!submission_id.is_empty());
            }
            other => panic!("expected Queued, got {other:?}"),
        }
        let mails = worker.session.input_queue.drain_mailbox().await;
        assert_eq!(mails.len(), 1);
        assert_eq!(mails[0].communication.author, AgentPath::root());
        assert_eq!(mails[0].communication.recipient.as_str(), "/root/worker");
        assert!(!mails[0].communication.trigger_turn);
        assert!(
            mails[0]
                .communication
                .content
                .contains("please wrap up now")
        );
        let _ = worker.session.active_turn.lock().await.take();

        // 4. Unloaded open descendant returns AlreadyIdle without reloading or queuing offline mail.
        let _ = sub.shutdown_and_wait().await;
        let state = root
            .session
            .services
            .local_agent_runtime
            .upgrade()
            .expect("state");
        let _ = state.remove_thread(&sub.session.thread_id).await;
        assert!(state.get_thread(sub.session.thread_id).await.is_err());

        let unloaded_outcome = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                sub.session.thread_id,
                "wrap up".to_string(),
            )
            .await
            .expect("unloaded send outcome");
        assert_eq!(unloaded_outcome, RootAgentMessageSendOutcome::AlreadyIdle);
        assert!(
            state.get_thread(sub.session.thread_id).await.is_err(),
            "unloaded descendant must not be implicitly reloaded"
        );
        assert!(
            root.session
                .services
                .agent_control
                .take_mailbox(sub.session.thread_id)
                .is_empty(),
            "unloaded descendant must not receive offline mailbox entries"
        );

        // 5. Closing an intermediate ancestor marks the descendant Closed both while root is loaded
        // and when root itself is unloaded (stored_spawn_target_is_closed ancestor walk).
        let mid = spawn_v2_child(&root, &config, "mid", 1).await;
        let leaf = spawn_v2_child(&mid, &config, "leaf", 2).await;
        root.session
            .services
            .agent_control
            .close_v2_agent(mid.session.thread_id)
            .await
            .expect("close mid subtree");
        let closed_loaded_root = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                leaf.session.thread_id,
                "wrap up".to_string(),
            )
            .await
            .expect("closed descendant with loaded root");
        assert_eq!(closed_loaded_root, RootAgentMessageSendOutcome::Closed);

        let _ = state.remove_thread(&root.session.thread_id).await;
        let _ = state.remove_thread(&leaf.session.thread_id).await;
        let closed_unloaded_root = manager
            .send_root_agent_message_if_active(
                root.session.thread_id,
                leaf.session.thread_id,
                "wrap up".to_string(),
            )
            .await
            .expect("closed descendant with unloaded root");
        assert_eq!(closed_unloaded_root, RootAgentMessageSendOutcome::Closed);
    }
}
