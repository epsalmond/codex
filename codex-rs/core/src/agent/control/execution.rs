//! Tracks local running capacity and releases reservations through the shared guard.
//! The local permit owns the running count; root and MAv1 turns remain unrestricted.

use super::LocalAgentControl;
use super::coordinator::AgentWakeCoordinator;
use crate::agent::types::AgentExecutionGuard;
use codex_protocol::error::AgentErrorContext;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

#[derive(Default)]
pub(super) struct AgentExecutionLimiter {
    max_threads: OnceLock<usize>,
    permits: OnceLock<Arc<Semaphore>>,
    /// Current size of `permits`, which a session limit override can change.
    capacity: std::sync::Mutex<usize>,
}

struct LocalExecutionPermit {
    permit: Option<OwnedSemaphorePermit>,
    wake_coordinator: Weak<AgentWakeCoordinator>,
}

impl Drop for LocalExecutionPermit {
    fn drop(&mut self) {
        drop(self.permit.take());
        if let Some(coordinator) = self.wake_coordinator.upgrade() {
            coordinator.notify_capacity_available();
        }
    }
}

impl LocalAgentControl {
    pub(crate) fn ensure_execution_capacity(
        &self,
        multi_agent_version: MultiAgentVersion,
        session_source: &SessionSource,
    ) -> CodexResult<()> {
        if !is_execution_limited(multi_agent_version, session_source) {
            return Ok(());
        }
        let limiter = &self.runtime.agent_execution_limiter;
        let max_threads = self
            .runtime
            .subagent_limit_override()
            .or_else(|| limiter.configured_limit())
            .unwrap_or(usize::MAX);
        if limiter.has_capacity() {
            Ok(())
        } else {
            Err(
                CodexErr::new(CodexErrorDetails::AgentLimitReached { max_threads })
                    .with_agent_context(AgentErrorContext::ExecutionCapacity),
            )
        }
    }

    pub(crate) async fn execution_guard<'a>(
        &'a self,
        multi_agent_version: MultiAgentVersion,
        session_source: &'a SessionSource,
    ) -> Option<AgentExecutionGuard> {
        if !is_execution_limited(multi_agent_version, session_source) {
            return None;
        }
        Arc::clone(&self.runtime.agent_execution_limiter)
            .guard(Arc::downgrade(&self.runtime.wake_coordinator))
            .await
    }
}

#[cfg(test)]
impl super::LocalAgentRuntime {
    pub(crate) fn initialize_execution_limit(&self, max_threads: usize) {
        self.agent_execution_limiter.initialize(max_threads);
    }
}

impl AgentExecutionLimiter {
    pub(super) fn initialize(&self, max_threads: usize) {
        let max_threads = *self.max_threads.get_or_init(|| max_threads);
        self.permits.get_or_init(|| {
            let permits = max_threads.min(Semaphore::MAX_PERMITS);
            *self
                .capacity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = permits;
            Arc::new(Semaphore::new(permits))
        });
    }

    pub(super) fn configured_limit(&self) -> Option<usize> {
        self.max_threads.get().copied()
    }

    fn has_capacity(&self) -> bool {
        self.permits
            .get()
            .is_none_or(|permits| permits.available_permits() > 0)
    }

    /// Applies a session limit override by growing or shrinking the running-permit pool.
    /// Callers reject limits below current occupancy, so shrinking normally removes idle
    /// permits; permits still in use stay counted until they are released.
    pub(super) fn resize(&self, limit: usize) {
        let Some(permits) = self.permits.get() else {
            return;
        };
        let limit = limit.min(Semaphore::MAX_PERMITS);
        let mut capacity = self
            .capacity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if limit > *capacity {
            permits.add_permits(limit - *capacity);
            *capacity = limit;
        } else if limit < *capacity {
            *capacity -= permits.forget_permits(*capacity - limit);
        }
    }

    async fn guard(
        self: Arc<Self>,
        wake_coordinator: Weak<AgentWakeCoordinator>,
    ) -> Option<AgentExecutionGuard> {
        let permits = Arc::clone(self.permits.get()?);
        let permit = permits.acquire_owned().await.ok()?;
        Some(AgentExecutionGuard::new(LocalExecutionPermit {
            permit: Some(permit),
            wake_coordinator,
        }))
    }
}

fn is_execution_limited(
    multi_agent_version: MultiAgentVersion,
    session_source: &SessionSource,
) -> bool {
    multi_agent_version.uses_v2_runtime() && matches!(session_source, SessionSource::SubAgent(_))
}

#[cfg(test)]
#[path = "execution_tests.rs"]
mod tests;
