//! Coordination of one agent tree, independent of where its threads run.
//!
//! The trait and its requests use shared agent types and captured settings. Live threads
//! and turn contexts stay in the runtime. Implementations own membership, loading,
//! delivery and shared resources. These Rust contracts do not define a wire protocol.

use crate::WorkObservation;
use crate::agent::types::AgentExecutionGuard;
use crate::agent::types::AgentMessage;
use crate::agent::types::AgentMetadata;
use crate::agent::types::ListedAgent;
use crate::agent::types::LiveAgent;
use crate::agent::types::MessageDeliveryMode;
use crate::agent::types::SpawnAgentOptions;
use crate::codex_thread::GuardianRootSnapshot;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::rollout_budget::RolloutBudgetReminder;
use crate::session::explicit_maintenance::ExplicitMaintenanceAcceptance;
use crate::session::explicit_maintenance::ExplicitMaintenanceOp;
use crate::session::explicit_maintenance::ExplicitMaintenanceParentTarget;
use crate::session::explicit_maintenance::ExplicitMaintenanceResult;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::context_settings::ContextSettingsSnapshot;
use codex_protocol::context_settings::ContextSettingsUpdate;
use codex_protocol::context_usage::AgentContextUsage;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ShakeMode;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::shake::ShakePreview;
use codex_protocol::turn_input::TurnStartOptions;
use codex_rollout_trace::ThreadTraceContext;
use codex_tool_call_id::ToolCallId;
use codex_user_input::ResolvedUserInput;
use futures::future::BoxFuture;

// Keep dynamic dispatch a compile-time property of the contract.
const _: Option<&dyn AgentControl> = None;

/// Coordinates agent operations and shared state through a local or host backend.
///
/// Implementations preserve the existing wake modes and keep loading and delivery behind
/// complete operations. Successful delivery means accepted, not read by the model. The
/// local backend retains its current best-effort reporting and runtime observation policy;
/// remote ownership, retries and recovery are separate backend work.
/// Boxed Send futures allow callers to use `Arc<dyn AgentControl>`.
pub trait AgentControl: Send + Sync {
    /// Expose the account only when this controller actually owns native billing.
    /// External controllers keep their own ledger and need not provide a numeric read.
    fn native_rollout_budget(&self) -> Option<std::sync::Arc<crate::RolloutBudget>> {
        None
    }

    fn identity(&self) -> SessionId;

    /// Return a read-only lifecycle observer only when this backend accounts for every source
    /// of session work and guarantees terminal output forwarding before shutdown.
    fn work_observation(&self) -> Option<WorkObservation> {
        None
    }

    /// Resolve an ID or a name relative to the caller's captured source, without loading.
    /// The local backend lazily registers callers with no parent before resolving, including
    /// for direct IDs. Keeping resolution separate preserves tool error and analytics ordering.
    fn resolve<'a>(
        &'a self,
        caller: ThreadId,
        parent: Option<ThreadId>,
        source: &'a SessionSource,
        target: &'a str,
    ) -> BoxFuture<'a, Result<ThreadId>>;

    /// Start a child and accept its initial input, returning its effective settings.
    /// Retain provisional-child ownership until this future returns its acceptance receipt.
    /// Once returned, caller cancellation does not retract the accepted child. Subsequent
    /// tool-result or transport publication belongs to the caller, outside this boundary.
    /// V2 snapshots resolve effort against captured startup metadata without changing the
    /// child's configured effort (for example, Ultra still enables proactive behavior).
    fn spawn(
        &self,
        request: SpawnRequest,
    ) -> BoxFuture<'_, Result<(LiveAgent, ThreadConfigSnapshot)>>;

    /// Resolve, reload if needed and accept input. Agent messages retain their attribution
    /// and wake mode: queue-only messages do not start work and follow-ups cannot target
    /// the root. Legacy user input can address loaded threads outside the agent registry.
    fn send(&self, request: SendRequest) -> BoxFuture<'_, Result<DeliveryReceipt>>;

    /// Take queued, non-turn-starting mail in order, without loading the recipient.
    /// This in-memory operation performs no I/O; returning transfers ownership to the caller.
    fn take_mailbox(&self, agent: ThreadId) -> Vec<crate::PendingAgentMessage>;

    /// Observe whether unread mail is available. Subscribe before the first read so
    /// arrivals cannot be missed; notifications do not consume mail or start a turn.
    fn watch_mailbox(&self, agent: ThreadId) -> tokio::sync::watch::Receiver<bool>;

    /// Whether subagents or an external host mailbox can still report to `parent`.
    /// External/host controllers default to `true` so `wait_agent` waits for host mail
    /// instead of fast-returning when `local_agent_runtime` has no local children.
    fn has_reporting_children(&self, parent: ThreadId) -> BoxFuture<'_, bool> {
        let _ = parent;
        Box::pin(async { true })
    }

    /// Load a recorded V2 child through its live immediate parent, without sending input.
    /// Implementations validate ownership and restore the child under the parent's current
    /// authority. Success makes the child available for attachment through its thread manager.
    fn ensure_child_loaded(&self, parent: ThreadId, child: ThreadId) -> BoxFuture<'_, Result<()>>;

    /// Close a V2 agent and its whole descendant subtree: cancel pending wakes, stop loaded
    /// runtimes, mark spawn edges closed and release membership, mail and residency. Later
    /// messages, follow-ups and reloads aimed at a closed agent are rejected. The root and
    /// unknown agents are errors.
    fn close_v2_agent(&self, agent: ThreadId) -> BoxFuture<'_, Result<()>> {
        let _ = agent;
        Box::pin(async {
            Err(CodexErr::UnsupportedOperation(
                "this agent backend cannot close agents".to_string(),
            ))
        })
    }

    /// Close a task agent whose final report was accepted, unless input reached it first.
    /// Returns whether the agent closed; one that kept input stays open for the turn it starts.
    fn close_task_agent_after_final(&self, agent: ThreadId) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async move { self.close_v2_agent(agent).await.map(|()| true) })
    }

    /// Deliver a subagent's `report_to_parent(answer)` to `ancestor`, the ancestor whose question it
    /// answers. A running ancestor reads it at its next boundary; an idle non-root ancestor starts
    /// a turn, and the root follows its child-report wake mode.
    fn send_report_answer(
        &self,
        caller: ThreadId,
        ancestor: ThreadId,
        resume_config: Config,
        message: AgentMessage,
        start_options: TurnStartOptions,
    ) -> BoxFuture<'_, Result<DeliveryReceipt>> {
        let _ = (caller, ancestor, resume_config, message, start_options);
        Box::pin(async {
            Err(CodexErr::UnsupportedOperation(
                "this agent backend cannot deliver report answers".to_string(),
            ))
        })
    }

    /// Stop current work and return the pre-interrupt snapshot.
    /// V2 and V3 reject root and self targets and treat known unloaded workers as
    /// already stopped. Other modes interrupt by ID.
    /// For a loaded worker, V3 waits for the interrupted turn to release its execution
    /// slot. Queued work can reclaim the slot immediately.
    fn interrupt(
        &self,
        caller: ThreadId,
        target: AgentTarget,
        version: MultiAgentVersion,
    ) -> BoxFuture<'_, Result<AgentInfo>>;

    /// List the tree root and its open agents, loaded or not, using the caller's captured
    /// source to resolve a path prefix. Membership comes from the persisted spawn edges; an
    /// unloaded agent has no live status. The local backend lazily registers callers with no
    /// parent. Callers own formatting.
    fn list<'a>(
        &'a self,
        caller: ThreadId,
        parent: Option<ThreadId>,
        source: &'a SessionSource,
        path_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ListedAgent>>>;

    /// Known direct children for V2 model context, including unloaded agents. Loaded
    /// children come first, alphabetically within each group; an unknown parent yields none.
    /// This reads existing membership without registering the parent or loading children.
    fn child_agent_paths(&self, parent: ThreadId) -> BoxFuture<'_, Vec<AgentPath>>;

    /// Check capacity before accepting work. This advisory check does not reserve a slot.
    fn check_turn_admission(
        &self,
        version: MultiAgentVersion,
        source: &SessionSource,
    ) -> Result<()>;

    /// Atomically acquire execution capacity and track the turn until its guard drops.
    /// Root and non-V2 turns return no guard.
    fn admit_turn<'a>(
        &'a self,
        version: MultiAgentVersion,
        source: &'a SessionSource,
    ) -> BoxFuture<'a, Option<AgentExecutionGuard>>;

    /// Account for one inference response, including compaction. Each call records usage;
    /// callers report it once. `SessionBudgetExceeded` means the usage was recorded and
    /// the shared budget is now exhausted.
    fn record_usage(&self, usage: Option<TokenUsage>, hook_units: f64)
    -> BoxFuture<'_, Result<()>>;

    /// Report completion activity and deliver results according to the worker's version.
    /// V3 workers send successful results explicitly. Local delivery is best effort.
    /// Returns whether the report was published or delivered to the parent.
    fn turn_finished<'a>(
        &'a self,
        outcome: AgentTurnOutcome,
        version: MultiAgentVersion,
        completed_response_id: Option<String>,
        trace: &'a ThreadTraceContext,
    ) -> BoxFuture<'a, bool>;

    /// Read the latest shared service tier for use at normal runtime config update points.
    fn service_tier(&self) -> Option<String>;

    /// Publish a shared setting synchronously with the runtime's root-owned config update.
    fn propagate_config_update(&self, update: AgentConfigUpdate);

    /// Read the existing bounded root evidence for a worker. The local backend returns
    /// `None` for the root, a non-V2 tree, or an unavailable root runtime.
    fn get_guardian_package(&self, agent: ThreadId) -> BoxFuture<'_, Option<GuardianRootSnapshot>>;

    fn pending_budget_reminder<'a>(
        &'a self,
        agent: ThreadId,
        window: &'a str,
    ) -> BoxFuture<'a, Option<RolloutBudgetReminder>>;

    /// Acknowledge only after inserting the reminder into the agent's history.
    fn mark_budget_reminder_delivered<'a>(
        &'a self,
        agent: ThreadId,
        window: &'a str,
        reminder: RolloutBudgetReminder,
    ) -> BoxFuture<'a, ()>;

    /// Read automatic context settings and existing captured usage for `caller` itself or a
    /// direct/transitive open descendant in the same runtime without loading unloaded agents,
    /// preparing a request, or launching a turn.
    fn get_context_settings<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
    ) -> BoxFuture<'a, Result<AgentContextSettingsReadback>> {
        let _ = (caller, target);
        Box::pin(async {
            Err(CodexErr::UnsupportedOperation(
                "this agent backend does not support targeted context settings reads".to_string(),
            ))
        })
    }

    /// Update or reset automatic context settings for `caller` itself or a direct/transitive
    /// open descendant in the same runtime without loading unloaded agents, starting a turn,
    /// or executing Shake or compaction.
    fn update_context_settings<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
        update: ContextSettingsUpdate,
    ) -> BoxFuture<'a, Result<AgentContextSettingsReadback>> {
        let _ = (caller, target, update);
        Box::pin(async {
            Err(CodexErr::UnsupportedOperation(
                "this agent backend does not support targeted context settings updates".to_string(),
            ))
        })
    }

    /// Read-only copied Shake preview for an owned loaded open descendant.
    fn preview_child_shake<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
        mode: ShakeMode,
    ) -> BoxFuture<'a, Result<AgentShakePreviewReadback>> {
        let _ = (caller, target, mode);
        Box::pin(async {
            Err(CodexErr::UnsupportedOperation(
                "this agent backend does not support targeted child shake previews".to_string(),
            ))
        })
    }

    /// Requests explicit Shake/Compact maintenance for an owned loaded open descendant
    /// without interrupting its active assignment or waiting for completion.
    fn request_child_maintenance<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
        op: ExplicitMaintenanceOp,
        source_tool_call_id: Option<codex_tool_call_id::ToolCallId>,
    ) -> BoxFuture<'a, Result<AgentMaintenanceReceipt>> {
        let _ = (caller, target, op, source_tool_call_id);
        Box::pin(async {
            Err(CodexErr::UnsupportedOperation(
                "this agent backend does not support targeted child context maintenance"
                    .to_string(),
            ))
        })
    }

    /// Delivers a bounded correlated maintenance result back to the requesting parent
    /// through the existing attributed queue-only inter-agent delivery path.
    fn deliver_maintenance_result<'a>(
        &'a self,
        parent: ExplicitMaintenanceParentTarget,
        result: ExplicitMaintenanceResult,
    ) -> BoxFuture<'a, ()> {
        let _ = (parent, result);
        Box::pin(async {})
    }
}

/// Read-only Shake preview for a targeted descendant agent.
#[derive(Clone, Debug)]
pub struct AgentShakePreviewReadback {
    pub thread_id: ThreadId,
    pub agent_path: AgentPath,
    pub preview: ShakePreview,
}

/// Synchronous acceptance receipt returned to a parent requesting child maintenance.
#[derive(Clone, Debug)]
pub struct AgentMaintenanceReceipt {
    pub request_id: String,
    pub thread_id: ThreadId,
    pub agent_path: AgentPath,
    pub acceptance: ExplicitMaintenanceAcceptance,
}

/// Policy snapshot and existing captured context usage for a targeted agent.
#[derive(Clone, Debug)]
pub struct AgentContextSettingsReadback {
    pub thread_id: ThreadId,
    pub agent_path: Option<AgentPath>,
    pub snapshot: ContextSettingsSnapshot,
    pub usage: Option<AgentContextUsage>,
}

/// References resolve relative to the registered caller. IDs retain each operation's
/// existing lookup policy, including legacy access to unregistered loaded threads.
#[derive(Clone, Debug)]
pub enum AgentTarget {
    Id(ThreadId),
    Reference(String),
}

/// Observes existing registry metadata and runtime snapshots without loading an agent.
/// A known identity survives unloading; unloaded does not mean completed. Missing agents
/// are operation errors, not loaded snapshots with `AgentStatus::NotFound`.
#[derive(Clone, Debug)]
pub enum AgentInfo {
    Loaded {
        agent: LiveAgent,
        config: Box<ThreadConfigSnapshot>,
    },
    /// Membership is known, but no runtime is loaded. Metadata identifies the known agent.
    Unloaded(AgentMetadata),
}

impl AgentInfo {
    pub fn metadata(&self) -> &AgentMetadata {
        match self {
            Self::Loaded { agent, .. } => &agent.metadata,
            Self::Unloaded(metadata) => metadata,
        }
    }

    pub fn status(&self) -> Option<&AgentStatus> {
        match self {
            Self::Loaded { agent, .. } => Some(&agent.status),
            Self::Unloaded(_) => None,
        }
    }
}

/// User input starts or steers a turn; agent messages retain their sender and wake mode.
pub enum AgentInput {
    UserInput(Vec<ResolvedUserInput>),
    Message {
        message: AgentMessage,
        mode: MessageDeliveryMode,
        /// Native tool invocation to link when the recipient commits this message to history.
        source_tool_call_id: Option<ToolCallId>,
        /// Response that dispatched work or sent a report to the direct parent.
        source_response_id: Option<String>,
    },
}

pub struct SpawnRequest {
    pub caller: ThreadId,
    pub config: Config,
    /// Spawning starts work; message input must use `TriggerTurn`.
    pub input: AgentInput,
    pub source: SessionSource,
    pub options: SpawnAgentOptions,
}

pub struct SendRequest {
    pub caller: ThreadId,
    pub target: AgentTarget,
    /// Captured caller settings used if the recipient must be restored.
    pub resume_config: Config,
    pub input: AgentInput,
    pub start_options: TurnStartOptions,
}

pub struct DeliveryReceipt {
    pub thread_id: ThreadId,
    /// Recipient identity captured during delivery, for activity and tool output.
    pub metadata: AgentMetadata,
    /// Acceptance identifier, not evidence that the recipient processed the input.
    pub submission_id: String,
}

#[derive(Clone)]
pub struct AgentTurnOutcome {
    pub thread_id: ThreadId,
    pub turn_id: String,
    pub source: SessionSource,
    pub parent_turn_id: Option<String>,
    pub initiating_agent_path: Option<AgentPath>,
    pub status: AgentStatus,
    /// Typed reason used to choose guidance in the parent notification.
    pub error_info: Option<CodexErrorInfo>,
    /// The completed turn ended with `report_to_parent(blocked)`: it needs instructions, not a result.
    pub blocked: bool,
}

/// Settings shared by the tree. A service tier of `None` restores the default tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentConfigUpdate {
    ServiceTier(Option<String>),
}
