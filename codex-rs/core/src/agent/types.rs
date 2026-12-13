//! Agent data and execution reservations shared by controllers and their callers.
//! Backend operations and local admission policy live in the implementations.

use crate::context::MultiAgentRoleInstructions;
use crate::environment_selection::TurnEnvironmentSnapshot;
pub use codex_agent_graph_store::ThreadSpawnEdgeStatus;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::turn_input::CyberAccessProgram;
use std::collections::HashMap;

/// Registry identity shared by loaded and unloaded agents.
/// Registered agents have an `agent_id`; a reserved spawn can still be awaiting its ID.
#[derive(Clone, Debug, Default)]
pub struct AgentMetadata {
    pub agent_id: Option<ThreadId>,
    pub agent_path: Option<AgentPath>,
    pub agent_nickname: Option<String>,
    pub agent_role: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnAgentForkMode {
    FullHistory,
}

/// Whether a spawn program was chosen for the child or copied from its parent turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpawnProgramSource {
    #[default]
    Explicit,
    ParentTurn,
}

#[derive(Clone, Debug, Default)]
pub struct SpawnAgentOptions {
    pub service_tier: Option<String>,
    pub request_country: codex_protocol::RequestCountry,
    pub fork_parent_spawn_call_id: Option<String>,
    pub fork_mode: Option<SpawnAgentForkMode>,
    pub parent_thread_id: Option<ThreadId>,
    pub parent_turn_id: Option<String>,
    /// Attribute delegated usage to the turn that initiated it.
    pub turn_trigger: Option<String>,
    pub root_turn_id: Option<String>,
    /// Client attribution captured from the turn that requested the child.
    pub inherited_client_metadata: HashMap<String, String>,
    /// Inheritable bindings captured by the step that requested the child.
    pub environments: Option<TurnEnvironmentSnapshot>,
    /// Plugin choices from the turn requesting the child. Omission inherits the parent's
    /// current choices; an explicit list, including an empty one, overrides them and history.
    pub disabled_plugin_ids: Option<Vec<String>>,
    pub cyber_access_program: Option<CyberAccessProgram>,
    /// MultiAgentV2 lifetime resolved by the spawn tool, recorded before the child starts.
    pub lifetime: Option<codex_config::config_toml::AgentLifetime>,
    /// Subdirectory the child runs in; inherited environments at the parent's cwd move there.
    pub child_directory: Option<crate::agent::child_directory::ChildDirectory>,
    /// Parent selections apply to the first turn and may need adapting to the child's model.
    pub cyber_access_program_source: SpawnProgramSource,
}

/// Identity and status observed from a loaded agent, without a handle to its runtime.
#[derive(Clone, Debug)]
pub struct LiveAgent {
    pub thread_id: ThreadId,
    pub metadata: AgentMetadata,
    pub status: AgentStatus,
}

/// A spawned descendant as the persisted spawn graph records it, overlaid with live state.
///
/// Membership and lifecycle come from the spawn edges; `live_status` comes from the loaded
/// runtime. An open agent whose runtime is unloaded is idle and reloads on demand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnedDescendant {
    pub thread_id: ThreadId,
    /// `Closed` when this agent's incoming edge, or any edge above it, is closed.
    pub edge_status: ThreadSpawnEdgeStatus,
    /// Status of the loaded runtime, or `None` when the agent is not loaded.
    pub live_status: Option<AgentStatus>,
}

/// An open agent of a V2 tree: its identity, plus its live status when loaded.
#[derive(Clone, Debug)]
pub struct ListedAgent {
    pub thread_id: ThreadId,
    pub metadata: AgentMetadata,
    /// Status of the loaded runtime, or `None` when the agent is unloaded and idle.
    pub live_status: Option<AgentStatus>,
}

/// Display-only finite producers whose owner has not accepted their results yet.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct PendingAgentWork {
    pub(crate) count: usize,
    pub(crate) jobs: Vec<PendingAgentWorkItem>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct PendingAgentWorkItem {
    pub(crate) id: String,
    pub(crate) call_id: String,
    pub(crate) title: Option<String>,
    pub(crate) command: Option<String>,
    pub(crate) process_id: Option<String>,
    pub(crate) cell_id: Option<String>,
    /// False while running; true once the result is ready for its owner to accept.
    pub(crate) ready: bool,
}

impl ListedAgent {
    /// Whether the listed turn is idle. Closing additionally requires a runtime inspection:
    /// retained finite producer results can outlive the turn status reported here.
    pub fn is_idle(&self) -> bool {
        self.live_status.as_ref().is_none_or(|status| {
            !matches!(
                status,
                AgentStatus::PendingInit | AgentStatus::Running | AgentStatus::Waiting
            )
        })
    }
}

// Preserve the established core paths and legacy serialization names.
pub use codex_protocol::context_usage::AgentContextUsage;
pub use codex_protocol::context_usage::ContextReductionOutcome;
pub use codex_protocol::context_usage::ContextReductionRecord;
pub use codex_protocol::context_usage::ContextTokenBasis;

#[derive(Clone, Debug, Default)]
pub struct ResolvedMultiAgentV2UsageHints {
    pub root: Option<MultiAgentRoleInstructions>,
    pub subagent: Option<MultiAgentRoleInstructions>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MessageDeliveryMode {
    /// Deliver to the mailbox without starting an idle agent.
    QueueOnly,
    /// Send an ordinary message, starting a turn for an idle worker.
    WakeWorker,
    /// Deliver to the active turn or start work if the agent is idle.
    TriggerTurn,
}

/// Keeps model-provided encrypted content distinct from text that needs a context wrapper.
pub enum AgentMessage {
    Plaintext(String),
    Encrypted(String),
}

/// Holds a backend-owned reservation until the turn ends or is cancelled.
///
/// The permit's destructor releases capacity or arranges backend cleanup. Remote backends
/// must also recover reservations after worker loss, when no Rust destructor can run.
#[must_use = "hold the execution guard for the lifetime of the admitted turn"]
pub struct AgentExecutionGuard {
    _permit: Box<dyn Send + Sync>,
}

impl AgentExecutionGuard {
    pub fn new(permit: impl Send + Sync + 'static) -> Self {
        Self {
            _permit: Box::new(permit),
        }
    }
}

#[cfg(test)]
#[path = "types_tests.rs"]
mod tests;
