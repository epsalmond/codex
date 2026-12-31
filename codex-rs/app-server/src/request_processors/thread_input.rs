use super::invalid_request;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_thread_store::ReadThreadParams;
use std::sync::Arc;

pub(super) const DIRECT_INPUT_TO_MULTI_AGENT_V2_SUBAGENT_ERROR: &str =
    "direct app-server input is not allowed for multi-agent v2 sub-agents";

/// Mirrors the ownership policy in request validation and thread capability responses.
pub(super) fn can_accept_direct_input(
    multi_agent_version: Option<MultiAgentVersion>,
    session_source: &SessionSource,
) -> bool {
    !multi_agent_version.is_some_and(MultiAgentVersion::uses_v2_runtime)
        || !matches!(
            session_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        )
}

pub(super) async fn ensure_direct_input_allowed(
    thread: &CodexThread,
) -> Result<(), JSONRPCErrorError> {
    let config_snapshot = thread.configured_snapshot().await;
    if !can_accept_direct_input(
        thread.multi_agent_version(),
        &config_snapshot.session_source,
    ) {
        return Err(invalid_request(
            DIRECT_INPUT_TO_MULTI_AGENT_V2_SUBAGENT_ERROR,
        ));
    }

    Ok(())
}

/// Verifies that an already-loaded thread can accept narrow maintenance operations
/// (context settings, Shake preview/start, and compaction), admitting loaded open
/// multi-agent v2 sub-agents while rejecting closed threads.
pub(super) async fn ensure_maintenance_allowed(
    thread_id: ThreadId,
    thread: &CodexThread,
) -> Result<(), JSONRPCErrorError> {
    if matches!(thread.agent_status().await, AgentStatus::Shutdown) {
        return Err(invalid_request(format!("thread {thread_id} is closed")));
    }
    Ok(())
}

/// Loads an already-loaded, open thread for narrow context-settings inspection or updates.
///
/// Owner-configured loaded multi-agent v2 sub-agents are admitted on this narrow route while
/// ordinary direct input, revert, shell, and non-context settings mutations remain gated by
/// `ensure_direct_input_allowed`. Unloaded sub-agents are never silently restored from caller
/// configuration; metadata-only lookup reports them explicitly as unavailable.
pub(super) async fn load_thread_for_context_settings(
    thread_manager: &ThreadManager,
    thread_id: &str,
) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
    load_thread_for_narrow_child_route(thread_manager, thread_id, "managing context settings").await
}

/// Loads an already-loaded, open thread for narrow context-maintenance operations
/// (`thread/compact/start`, `thread/shake/start`, and `thread/shake/preview`).
///
/// Loaded open multi-agent v2 sub-agents are admitted on this narrow route while direct user
/// input, revert, shell, and non-context settings mutations remain blocked by
/// `ensure_direct_input_allowed`. Unloaded sub-agents are never silently restored from caller
/// configuration.
pub(super) async fn load_thread_for_maintenance(
    thread_manager: &ThreadManager,
    thread_id: &str,
) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
    load_thread_for_narrow_child_route(thread_manager, thread_id, "running context maintenance")
        .await
}

async fn load_thread_for_narrow_child_route(
    thread_manager: &ThreadManager,
    thread_id: &str,
    action_label: &str,
) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
    let parsed_id = ThreadId::from_string(thread_id)
        .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
    match thread_manager.get_thread(parsed_id).await {
        Ok(thread) => {
            ensure_maintenance_allowed(parsed_id, thread.as_ref()).await?;
            Ok((parsed_id, thread))
        }
        Err(_) => {
            if let Ok(stored) = thread_manager
                .thread_store()
                .read_thread(ReadThreadParams {
                    thread_id: parsed_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
                && let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id,
                    agent_path: Some(_),
                    ..
                }) = stored.source
            {
                let parent_id = stored.parent_thread_id.or(Some(parent_thread_id));
                if stored.archived_at.is_some()
                    || thread_manager
                        .is_multi_agent_v2_subagent_closed(parent_id, parsed_id)
                        .await
                {
                    return Err(invalid_request(format!(
                        "multi-agent v2 sub-agent {parsed_id} is closed"
                    )));
                }
                return Err(invalid_request(format!(
                    "multi-agent v2 sub-agent {parsed_id} is not loaded; resume it through its owning parent before {action_label}"
                )));
            }
            Err(invalid_request(format!("thread not found: {parsed_id}")))
        }
    }
}
