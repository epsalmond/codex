use super::*;
use crate::agent::api::AgentInfo;
use codex_protocol::error::CodexErrorDetails;
use codex_thread_store::PersistContext;
use codex_thread_store::ThreadStoreError;

impl LocalAgentControl {
    /// Submit a shutdown request for a live agent without marking it explicitly closed in
    /// persisted spawn-edge state.
    #[cfg(test)]
    pub(crate) async fn shutdown_live_agent(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(agent_id).await?;
        self.shutdown_live_thread(&state, &thread).await
    }

    async fn shutdown_live_thread(
        &self,
        state: &ThreadManagerState,
        thread: &Arc<CodexThread>,
    ) -> CodexResult<String> {
        let agent_id = thread.session.thread_id;
        thread
            .session
            .ensure_rollout_materialized(PersistContext::Standard)
            .await;
        if let Some(live_thread) = thread.session.live_thread() {
            match live_thread.flush().await {
                Ok(()) => {}
                // Flush can also report missing metadata while a writer is still live.
                Err(ThreadStoreError::ThreadNotFound { thread_id })
                    if thread_id == agent_id
                        && (matches!(
                            live_thread.local_rollout_path().await,
                            Err(ThreadStoreError::ThreadNotFound { .. })
                        ) || !thread.is_running()) => {}
                Err(err) => return Err(std::io::Error::other(err).into()),
            }
        }
        let result = if matches!(thread.agent_status().await, AgentStatus::Shutdown) {
            Ok(String::new())
        } else {
            state
                .send_pinned_op(
                    thread,
                    Op::Shutdown {},
                    /*parent_turn_id*/ None,
                    /*root_turn_id*/ None,
                    /*residency_guard*/ None,
                    /*message_delivery*/ None,
                )
                .await
        };
        thread.wait_until_terminated().await;
        let _ = state.remove_thread_if_matches(&agent_id, thread).await;
        let threads = state.threads.read().await;
        if threads.get(&agent_id).is_none_or(|thread| {
            !Arc::ptr_eq(
                &self.runtime.registry,
                &thread.session.services.local_agent_runtime.registry,
            )
        }) {
            self.release_agent_registration(agent_id);
        }
        result
    }

    fn release_agent_registration(&self, agent_id: ThreadId) {
        self.runtime.registry.release_spawned_thread(agent_id);
        self.runtime.mailboxes.remove(agent_id);
    }

    /// Mark `agent_id` as explicitly closed in persisted spawn-edge state, then shut down its
    /// registered and persisted descendants, including agents that are currently evicted.
    pub(crate) async fn close_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let state = self.runtime.upgrade()?;
        let metadata = self.get_agent_metadata(agent_id);
        let known_agent = metadata.is_some();
        match state.get_thread(agent_id).await {
            Ok(thread) => {
                if thread.session.session_id() != self.session_id() {
                    return Err(CodexErr::ThreadNotFound(agent_id));
                }
            }
            Err(err)
                if known_agent && matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
            }
            Err(err) => return Err(err),
        }
        let mut subtree_thread_ids = self
            .runtime
            .list_live_agent_subtree_thread_ids(agent_id)
            .await?;
        if let Some(agent_graph_store) = state.agent_graph_store() {
            for descendant_id in agent_graph_store
                .list_thread_spawn_descendants(
                    agent_id,
                    Some(codex_agent_graph_store::ThreadSpawnEdgeStatus::Open),
                )
                .await
                .map_err(|err| {
                    CodexErr::Fatal(format!("failed to load thread-spawn descendants: {err}"))
                })?
            {
                if !subtree_thread_ids.contains(&descendant_id) {
                    subtree_thread_ids.push(descendant_id);
                }
            }
        }
        let completion_inhibition = state
            .inhibit_automatic_agent_completions(&subtree_thread_ids)
            .await;
        for child in self
            .runtime
            .wake_coordinator
            .cancel_subtree(&subtree_thread_ids)
        {
            self.runtime.publish_waiting_parent_report(
                child,
                /*child_agent_path*/ None,
                crate::session_prefix::CLOSED_CHILD_NOTE,
            );
        }
        if let Some(agent_graph_store) = state.agent_graph_store() {
            for descendant_id in subtree_thread_ids
                .iter()
                .copied()
                .filter(|id| *id != agent_id)
            {
                if let Err(err) = agent_graph_store
                    .set_thread_spawn_edge_status(
                        descendant_id,
                        codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                    )
                    .await
                {
                    warn!(
                        "failed to persist descendant thread-spawn edge closure for {descendant_id}: {err}"
                    );
                }
            }
        }
        let (snapshot, thread) = match state.get_thread(agent_id).await {
            Ok(thread) => {
                if thread.session.session_id() != self.session_id() {
                    return Err(CodexErr::ThreadNotFound(agent_id));
                }
                let agent = LiveAgent {
                    thread_id: agent_id,
                    metadata: metadata.unwrap_or_default(),
                    status: thread.agent_status().await,
                };
                let config = Box::new(thread.config_snapshot().await);
                if !config.ephemeral
                    && let Some(agent_graph_store) = state.agent_graph_store()
                    && let Err(err) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            agent_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                {
                    warn!("failed to persist thread-spawn edge status for {agent_id}: {err}");
                }
                (AgentInfo::Loaded { agent, config }, Some(thread))
            }
            Err(err)
                if known_agent && matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) =>
            {
                if let Some(agent_graph_store) = state.agent_graph_store()
                    && let Err(err) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            agent_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                {
                    return Err(CodexErr::Fatal(format!(
                        "failed to persist stale thread-spawn edge status for {agent_id}: {err}"
                    )));
                }
                (AgentInfo::Unloaded(metadata.unwrap_or_default()), None)
            }
            Err(err) => return Err(err),
        };
        for thread_id in &subtree_thread_ids {
            self.runtime.registry.close_completion_delivery(*thread_id);
        }
        // Shutdown callbacks can report to these members; do not hold their gates while waiting.
        drop(completion_inhibition);
        let result = if let Some(thread) = thread {
            Box::pin(self.shutdown_live_thread(&state, &thread))
                .await
                .map(drop)
        } else {
            let threads = state.threads.read().await;
            if !threads.contains_key(&agent_id) {
                self.release_agent_registration(agent_id);
            }
            Ok(())
        };
        let descendant_ids = subtree_thread_ids
            .into_iter()
            .filter(|id| *id != agent_id)
            .collect();
        Box::pin(self.shutdown_descendants(descendant_ids)).await?;
        match result {
            Err(err)
                if known_agent
                    && matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) =>
            {
                Ok(snapshot)
            }
            result => result.map(|_| snapshot),
        }
    }

    /// Release an unloaded agent's slot and close any live descendants it owns.
    pub(crate) async fn close_unloaded_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let state = self.runtime.upgrade()?;
        let metadata = self.runtime.ensure_agent_known(agent_id)?;
        {
            let threads = state.threads.read().await;
            if threads.contains_key(&agent_id) {
                return Err(CodexErr::ThreadNotFound(agent_id));
            }
            self.release_agent_registration(agent_id);
        }
        self.shutdown_descendants(descendant_ids).await?;
        Ok(AgentInfo::Unloaded(metadata))
    }

    /// Shut down `agent_id` and every registered descendant, including evicted agents.
    #[cfg(test)]
    pub(crate) async fn shutdown_agent_tree(&self, agent_id: ThreadId) -> CodexResult<String> {
        let subtree_thread_ids = self
            .runtime
            .list_live_agent_subtree_thread_ids(agent_id)
            .await?;
        self.shutdown_agent_tree_with_ids(&subtree_thread_ids).await
    }

    #[cfg(test)]
    async fn shutdown_agent_tree_with_ids(
        &self,
        subtree_thread_ids: &[ThreadId],
    ) -> CodexResult<String> {
        let Some((&agent_id, descendant_ids)) = subtree_thread_ids.split_first() else {
            return Err(CodexErr::InvalidRequest(
                "cannot shut down an empty agent subtree".to_string(),
            ));
        };
        let result = self.shutdown_live_agent(agent_id).await;
        if let Err(err) = &result
            && matches!(
                err.details(),
                CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
            )
            && let Ok(state) = self.runtime.upgrade()
            && !state.threads.read().await.contains_key(&agent_id)
        {
            self.release_agent_registration(agent_id);
        }
        self.shutdown_descendants(descendant_ids.to_vec()).await?;
        result
    }

    pub(super) async fn shutdown_descendants(&self, ids: Vec<ThreadId>) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        for descendant_id in ids {
            let thread = match state.threads.read().await.get(&descendant_id) {
                Some(thread)
                    if !thread.session_source().is_internal()
                        && thread.session.session_id() == self.session_id() =>
                {
                    Arc::clone(thread)
                }
                Some(_) => continue,
                None => {
                    // The app-server may have unloaded this runtime. Drop its slot in this tree.
                    self.release_agent_registration(descendant_id);
                    continue;
                }
            };
            match self.shutdown_live_thread(&state, &thread).await {
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}
