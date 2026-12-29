//! Trusted same-runtime caller ownership and descendant ancestry checks.
//!
//! Shared across supervisor inspection (#80) and selected-child operations (#39, #128).
//! Name/ID resolution or a status subscription alone does not grant authority: callers must
//! be owned by this [`LocalAgentRuntime`], and non-self targets must be open direct or
//! transitive descendants within the same runtime.

use super::LocalAgentRuntime;
use crate::CodexThread;
use crate::agent::types::AgentMetadata;
use crate::agent::types::ThreadSpawnEdgeStatus;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use std::sync::Arc;

/// Authorized relationship between a trusted caller thread and a target thread
/// within the same [`LocalAgentRuntime`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthorizedRelationship {
    /// Target is the caller itself.
    SelfThread,
    /// Target is an open direct or transitive descendant of the caller in the same runtime.
    Descendant,
}

/// Target thread authorized against a trusted caller in the same [`LocalAgentRuntime`].
pub(crate) enum AuthorizedTarget {
    Loaded {
        relationship: AuthorizedRelationship,
        thread: Arc<CodexThread>,
        metadata: Option<AgentMetadata>,
    },
    Unloaded {
        relationship: AuthorizedRelationship,
        metadata: AgentMetadata,
    },
}

impl AuthorizedTarget {
    pub(crate) fn relationship(&self) -> AuthorizedRelationship {
        match self {
            Self::Loaded { relationship, .. } | Self::Unloaded { relationship, .. } => {
                *relationship
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn thread(&self) -> Option<&Arc<CodexThread>> {
        match self {
            Self::Loaded { thread, .. } => Some(thread),
            Self::Unloaded { .. } => None,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn metadata(&self) -> Option<&AgentMetadata> {
        match self {
            Self::Loaded { metadata, .. } => metadata.as_ref(),
            Self::Unloaded { metadata, .. } => Some(metadata),
        }
    }
}

impl LocalAgentRuntime {
    /// Whether `thread` belongs to this same local agent runtime (same allocation identity).
    pub(crate) fn is_same_runtime(&self, thread: &CodexThread) -> bool {
        Arc::ptr_eq(
            &self.registry,
            &thread.session.services.local_agent_runtime.registry,
        )
    }

    /// Verify from trusted server state that `caller_thread_id` is actually owned by this
    /// [`LocalAgentRuntime`]. Returns `Ok(Some(thread))` when the caller is loaded, or
    /// `Ok(None)` when the caller is registered in this runtime's registry but unloaded.
    ///
    /// Rejects threads belonging to a different runtime/root or unknown caller IDs.
    pub(crate) async fn ensure_owned_caller(
        &self,
        caller_thread_id: ThreadId,
    ) -> CodexResult<Option<Arc<CodexThread>>> {
        let state = self.upgrade()?;
        match state.get_thread(caller_thread_id).await {
            Ok(thread) => {
                if !self.is_same_runtime(&thread) {
                    return Err(CodexErr::UnsupportedOperation(
                        "caller thread is not owned by this agent runtime".to_string(),
                    ));
                }
                Ok(Some(thread))
            }
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
                if self
                    .registry
                    .agent_metadata_for_thread(caller_thread_id)
                    .is_some()
                {
                    Ok(None)
                } else {
                    Err(CodexErr::UnsupportedOperation(
                        "caller thread is not owned by this agent runtime".to_string(),
                    ))
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Authorize `caller_thread_id` to access itself or an open direct/transitive descendant
    /// within this same [`LocalAgentRuntime`], without loading unloaded targets.
    ///
    /// Rejects:
    /// - callers not owned by this runtime (e.g., subscribed or caller-supplied foreign roots),
    /// - non-descendants (parents, ancestors, siblings, cousins, unrelated roots/threads),
    /// - closed descendants, and
    /// - loaded targets belonging to a different runtime.
    pub(crate) async fn authorize_self_or_descendant(
        &self,
        caller_thread_id: ThreadId,
        target_thread_id: ThreadId,
    ) -> CodexResult<AuthorizedTarget> {
        let caller_thread = self.ensure_owned_caller(caller_thread_id).await?;
        let caller_metadata = self.registry.agent_metadata_for_thread(caller_thread_id);

        if target_thread_id == caller_thread_id {
            return match caller_thread {
                Some(thread) => Ok(AuthorizedTarget::Loaded {
                    relationship: AuthorizedRelationship::SelfThread,
                    thread,
                    metadata: caller_metadata,
                }),
                None => Ok(AuthorizedTarget::Unloaded {
                    relationship: AuthorizedRelationship::SelfThread,
                    metadata: caller_metadata
                        .ok_or_else(|| CodexErr::ThreadNotFound(caller_thread_id))?,
                }),
            };
        }

        self.ensure_agent_not_closed(target_thread_id)?;

        let state = self.upgrade()?;
        let descendants = state.list_spawned_descendants(caller_thread_id).await?;
        let mut open_descendant = false;
        for descendant in descendants {
            if descendant.thread_id == target_thread_id {
                match descendant.edge_status {
                    ThreadSpawnEdgeStatus::Open => {
                        open_descendant = true;
                        break;
                    }
                    ThreadSpawnEdgeStatus::Closed => {
                        return Err(CodexErr::UnsupportedOperation(
                            "target agent is closed".to_string(),
                        ));
                    }
                }
            }
        }

        if !open_descendant {
            // Evicted children in ephemeral trees (no persisted agent graph store) remain
            // registered by canonical path in this runtime's registry.
            open_descendant = self
                .registry
                .descendant_thread_ids(caller_thread_id)
                .contains(&target_thread_id);
        }

        if !open_descendant {
            return Err(CodexErr::UnsupportedOperation(
                "target is not this agent or one of its open descendants".to_string(),
            ));
        }

        let target_metadata = self.registry.agent_metadata_for_thread(target_thread_id);
        if let (Some(caller_path), Some(target_path)) = (
            caller_metadata.as_ref().and_then(|m| m.agent_path.as_ref()),
            target_metadata.as_ref().and_then(|m| m.agent_path.as_ref()),
        ) && !caller_path.is_ancestor_of(target_path)
        {
            return Err(CodexErr::UnsupportedOperation(
                "target is not this agent or one of its open descendants".to_string(),
            ));
        }

        match state.get_thread(target_thread_id).await {
            Ok(thread) => {
                if !self.is_same_runtime(&thread) {
                    return Err(CodexErr::UnsupportedOperation(
                        "target thread belongs to a different agent runtime".to_string(),
                    ));
                }
                Ok(AuthorizedTarget::Loaded {
                    relationship: AuthorizedRelationship::Descendant,
                    thread,
                    metadata: target_metadata,
                })
            }
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
                Ok(AuthorizedTarget::Unloaded {
                    relationship: AuthorizedRelationship::Descendant,
                    metadata: target_metadata.unwrap_or_else(|| AgentMetadata {
                        agent_id: Some(target_thread_id),
                        ..Default::default()
                    }),
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Authorize `caller_thread_id` to operate on a strict open descendant (refusing self).
    #[allow(dead_code)]
    pub(crate) async fn authorize_descendant_only(
        &self,
        caller_thread_id: ThreadId,
        target_thread_id: ThreadId,
    ) -> CodexResult<AuthorizedTarget> {
        let authorized = self
            .authorize_self_or_descendant(caller_thread_id, target_thread_id)
            .await?;
        if authorized.relationship() == AuthorizedRelationship::SelfThread {
            return Err(CodexErr::UnsupportedOperation(
                "operation requires an open descendant target, not self".to_string(),
            ));
        }
        Ok(authorized)
    }
}
