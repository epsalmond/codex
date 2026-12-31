//! Implements shared controller operations using the existing local runtime helpers.
//! Runtime loading, message delivery and shared state remain in their existing modules.

use super::LocalAgentControl;
use super::ancestry::unloaded_agent_context_settings_error;
use super::ancestry::unloaded_agent_maintenance_error;
use super::spawn::SpawnInitialInput;
use super::work_lifecycle::WorkObservation;
use crate::agent::api::AgentConfigUpdate;
use crate::agent::api::AgentContextSettingsReadback;
use crate::agent::api::AgentControl;
use crate::agent::api::AgentInfo;
use crate::agent::api::AgentInput;
use crate::agent::api::AgentMaintenanceReceipt;
use crate::agent::api::AgentShakePreviewReadback;
use crate::agent::api::AgentTarget;
use crate::agent::api::AgentTurnOutcome;
use crate::agent::api::DeliveryReceipt;
use crate::agent::api::SendRequest;
use crate::agent::api::SpawnRequest;
use crate::agent::types::AgentExecutionGuard;
use crate::agent::types::AgentMessage;
use crate::agent::types::ListedAgent;
use crate::agent::types::LiveAgent;
use crate::agent::types::MessageDeliveryMode;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::agent_communication::SamplingPredecessor;
use crate::codex_thread::GuardianRootSnapshot;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::rollout_budget::RolloutBudgetReminder;
use crate::session::explicit_maintenance::ExplicitMaintenanceOp;
use crate::session::explicit_maintenance::ExplicitMaintenanceParentTarget;
use crate::session::explicit_maintenance::ExplicitMaintenanceResult;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::context_settings::ContextSettingsUpdate;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ShakeMode;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::turn_input::TurnStartOptions;
use codex_rollout_trace::ThreadTraceContext;
use futures::future::BoxFuture;
use std::collections::HashSet;
use uuid::Uuid;

impl AgentControl for LocalAgentControl {
    fn native_rollout_budget(&self) -> Option<std::sync::Arc<crate::RolloutBudget>> {
        Some(std::sync::Arc::clone(&self.runtime.rollout_budget))
    }

    fn identity(&self) -> SessionId {
        self.session_id()
    }

    fn work_observation(&self) -> Option<WorkObservation> {
        self.runtime
            .work_observation_enabled()
            .then(|| self.runtime.work_observation())
    }

    fn has_reporting_children(&self, parent: ThreadId) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.runtime.has_reporting_children(parent).await })
    }

    fn resolve<'a>(
        &'a self,
        caller: ThreadId,
        parent: Option<ThreadId>,
        source: &'a SessionSource,
        target: &'a str,
    ) -> BoxFuture<'a, Result<ThreadId>> {
        Box::pin(async move {
            self.runtime.register_session_root(caller, parent);
            if let Ok(thread_id) = ThreadId::from_string(target) {
                return Ok(thread_id);
            }
            self.runtime
                .resolve_agent_reference(caller, source, target)
                .await
        })
    }

    fn spawn(
        &self,
        request: SpawnRequest,
    ) -> BoxFuture<'_, Result<(LiveAgent, ThreadConfigSnapshot)>> {
        Box::pin(async move {
            let SpawnRequest {
                caller,
                config,
                input,
                source,
                options,
            } = request;
            let input = match input {
                AgentInput::UserInput(input) => SpawnInitialInput::UserInput(input),
                AgentInput::Message {
                    message,
                    mode,
                    source_tool_call_id,
                    source_response_id,
                } => {
                    if mode != MessageDeliveryMode::TriggerTurn {
                        return Err(CodexErr::InvalidRequest(
                            "spawn input must start the child turn".to_string(),
                        ));
                    }
                    let recipient = source.get_agent_path().ok_or_else(|| {
                        CodexErr::InvalidRequest(
                            "spawned agent is missing a canonical task name".to_string(),
                        )
                    })?;
                    let author = recipient
                        .as_str()
                        .rsplit_once('/')
                        .and_then(|(parent, _)| AgentPath::try_from(parent).ok())
                        .ok_or_else(|| {
                            CodexErr::InvalidRequest("spawn input needs a child path".to_string())
                        })?;
                    SpawnInitialInput::InterAgentCommunication(
                        message.into_communication(author, recipient, mode),
                        AgentCommunicationContext {
                            kind: AgentCommunicationKind::Spawn,
                            sender_thread_id: caller,
                            source_tool_call_id,
                            predecessor: Some(SamplingPredecessor(source_response_id)),
                        },
                    )
                }
            };
            Box::pin(self.spawn_agent_internal(config, input, Some(source), options)).await
        })
    }

    fn send(&self, request: SendRequest) -> BoxFuture<'_, Result<DeliveryReceipt>> {
        Box::pin(async move {
            let SendRequest {
                caller,
                target,
                resume_config,
                input,
                mut start_options,
            } = request;
            let target = self.resolve_target(caller, &target)?;
            self.runtime.ensure_agent_not_closed(target)?;
            let (metadata, submission_id) = match input {
                AgentInput::UserInput(input) => {
                    let receiver = self.get_agent_metadata(target);
                    let _residency_pin = if receiver.is_some() {
                        self.ensure_v2_agent_loaded(resume_config, target, /*parent*/ None)
                            .await?
                    } else {
                        None
                    };
                    let submission_id = self.send_input(target, input, start_options).await?;
                    (receiver.unwrap_or_default(), submission_id)
                }
                AgentInput::Message {
                    message,
                    mode,
                    source_tool_call_id,
                    source_response_id,
                } => {
                    let receiver = self.runtime.ensure_agent_known(target)?;
                    let author = self
                        .runtime
                        .ensure_agent_known(caller)?
                        .agent_path
                        .unwrap_or_else(AgentPath::root);
                    // Host-provided tools replace `report_to_parent` when native tools are hidden.
                    // V3 workers have no `report_to_parent`: `send_message` is how they report.
                    if mode != MessageDeliveryMode::WakeWorker
                        && resume_config.multi_agent_v2.typed_reports
                        && !resume_config.multi_agent_v2.disable_native_tools
                        && receiver
                            .agent_path
                            .as_ref()
                            .is_some_and(|receiver| receiver.is_ancestor_of(&author))
                    {
                        return Err(CodexErr::UnsupportedOperation(
                            ANCESTOR_MESSAGE_REJECTION.to_string(),
                        ));
                    }
                    if mode == MessageDeliveryMode::TriggerTurn
                        && receiver.agent_path.as_ref().is_some_and(AgentPath::is_root)
                    {
                        return Err(CodexErr::UnsupportedOperation(
                            "Follow-up tasks can't target the root agent".to_string(),
                        ));
                    }
                    let receiver_path = receiver.agent_path.clone().ok_or_else(|| {
                        CodexErr::UnsupportedOperation(
                            "target agent is missing an agent_path".to_string(),
                        )
                    })?;
                    let parent_dispatch = mode != MessageDeliveryMode::QueueOnly
                        && receiver_path.rsplit_once('/').is_some_and(|(parent, _)| {
                            self.runtime
                                .ensure_agent_known(caller)
                                .ok()
                                .and_then(|a| a.agent_path)
                                .as_deref()
                                == Some(parent)
                        });
                    if mode == MessageDeliveryMode::TriggerTurn
                        && !resume_config.multi_agent_v2.sibling_wake
                        && !author.is_ancestor_of(&receiver_path)
                    {
                        return Err(CodexErr::UnsupportedOperation(
                            non_ancestor_followup_message(&receiver_path),
                        ));
                    }
                    let communication = message.into_communication(author, receiver_path, mode);
                    // Cold-restored children still reload lazily on any message. Only
                    // locally evicted recipients can retain mail without reloading.
                    // Loaded recipients go straight to delivery, which rejects sends
                    // racing an in-progress eviction when it acquires the residency pin.
                    let _residency_pin = if communication.trigger_turn
                        || (self.runtime.upgrade()?.get_thread(target).await.is_err()
                            && self.runtime.registry.evicted_environments(target).is_none())
                    {
                        self.ensure_v2_agent_loaded(resume_config, target, /*parent*/ None)
                            .await?
                    } else {
                        None
                    };
                    if !communication.trigger_turn {
                        start_options.parent_turn_id = None;
                    }
                    // Queued V2 reports carry a source without changing their delivery kind.
                    let parent_report = mode != MessageDeliveryMode::TriggerTurn
                        && communication
                            .author
                            .rsplit_once('/')
                            .is_some_and(|(parent, _)| parent == communication.recipient.as_str());
                    let kind = match mode {
                        MessageDeliveryMode::WakeWorker if parent_report => {
                            AgentCommunicationKind::ParentMessage
                        }
                        MessageDeliveryMode::QueueOnly | MessageDeliveryMode::WakeWorker => {
                            AgentCommunicationKind::Message
                        }
                        MessageDeliveryMode::TriggerTurn => AgentCommunicationKind::Followup,
                    };
                    let submission_id = self
                        .send_inter_agent_communication(
                            target,
                            communication,
                            AgentCommunicationContext {
                                kind,
                                sender_thread_id: caller,
                                source_tool_call_id,
                                predecessor: (parent_dispatch || parent_report)
                                    .then_some(SamplingPredecessor(source_response_id)),
                            },
                            start_options,
                        )
                        .await?;
                    (receiver, submission_id)
                }
            };
            Ok(DeliveryReceipt {
                thread_id: target,
                metadata,
                submission_id,
            })
        })
    }

    fn take_mailbox(&self, agent: ThreadId) -> Vec<crate::PendingAgentMessage> {
        self.runtime.mailboxes.take(agent, |_| true)
    }

    fn watch_mailbox(&self, agent: ThreadId) -> tokio::sync::watch::Receiver<bool> {
        self.runtime.mailboxes.watch(agent)
    }

    fn ensure_child_loaded(&self, parent: ThreadId, child: ThreadId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let parent = self.runtime.upgrade()?.get_thread(parent).await?;
            let config = parent.session.get_config().await.as_ref().clone();
            self.ensure_v2_agent_loaded(config, child, Some(parent))
                .await
                .map(drop)
        })
    }

    fn close_v2_agent(&self, agent: ThreadId) -> BoxFuture<'_, Result<()>> {
        Box::pin(LocalAgentControl::close_v2_agent(self, agent))
    }

    fn close_task_agent_after_final(&self, agent: ThreadId) -> BoxFuture<'_, Result<bool>> {
        Box::pin(LocalAgentControl::close_task_agent_after_final(self, agent))
    }

    fn send_report_answer(
        &self,
        caller: ThreadId,
        ancestor: ThreadId,
        resume_config: Config,
        message: AgentMessage,
        start_options: TurnStartOptions,
    ) -> BoxFuture<'_, Result<DeliveryReceipt>> {
        Box::pin(LocalAgentControl::send_report_answer(
            self,
            caller,
            ancestor,
            resume_config,
            message,
            start_options,
        ))
    }

    fn interrupt(
        &self,
        caller: ThreadId,
        target: AgentTarget,
        version: MultiAgentVersion,
    ) -> BoxFuture<'_, Result<AgentInfo>> {
        Box::pin(async move {
            let target = self.resolve_target(caller, &target)?;
            match version {
                MultiAgentVersion::Disabled | MultiAgentVersion::V1 => {
                    let snapshot = self.inspect_agent(target).await?;
                    self.interrupt_agent(target, Op::Interrupt).await?;
                    Ok(snapshot)
                }
                MultiAgentVersion::V2 | MultiAgentVersion::V3 => {
                    self.interrupt_spawned_agent(caller, target, version).await
                }
            }
        })
    }

    fn list<'a>(
        &'a self,
        caller: ThreadId,
        parent: Option<ThreadId>,
        source: &'a SessionSource,
        path_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ListedAgent>>> {
        Box::pin(async move {
            self.runtime.register_session_root(caller, parent);
            self.list_agents(source, path_prefix).await
        })
    }

    fn child_agent_paths(&self, parent: ThreadId) -> BoxFuture<'_, Vec<AgentPath>> {
        Box::pin(async move {
            let Some(parent_path) = self
                .runtime
                .registry
                .agent_metadata_for_thread(parent)
                .and_then(|metadata| metadata.agent_path)
            else {
                return Vec::new();
            };
            let parent_prefix = format!("{parent_path}/");
            let mut agent_paths = self
                .runtime
                .registry
                .live_agents()
                .into_iter()
                .filter_map(|metadata| metadata.agent_path)
                .filter(|path| {
                    path.as_str()
                        .strip_prefix(&parent_prefix)
                        .is_some_and(|name| !name.contains('/'))
                })
                .collect::<Vec<_>>();
            let loaded_paths = self
                .runtime
                .open_thread_spawn_children(parent)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(_, metadata)| metadata.agent_path)
                .collect::<HashSet<_>>();
            agent_paths.sort();
            // Stable sorting preserves alphabetical order within each group.
            agent_paths.sort_by_key(|path| !loaded_paths.contains(path));
            agent_paths
        })
    }

    fn check_turn_admission(
        &self,
        version: MultiAgentVersion,
        source: &SessionSource,
    ) -> Result<()> {
        self.ensure_execution_capacity(version, source)
    }

    fn admit_turn<'a>(
        &'a self,
        version: MultiAgentVersion,
        source: &'a SessionSource,
    ) -> BoxFuture<'a, Option<AgentExecutionGuard>> {
        Box::pin(self.execution_guard(version, source))
    }

    fn record_usage(
        &self,
        usage: Option<TokenUsage>,
        hook_units: f64,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.record_rollout_budget_usage(usage.as_ref(), hook_units) })
    }

    fn turn_finished<'a>(
        &'a self,
        outcome: AgentTurnOutcome,
        version: MultiAgentVersion,
        response_id: Option<String>,
        trace: &'a ThreadTraceContext,
    ) -> BoxFuture<'a, bool> {
        Box::pin(self.notify_parent_of_terminal_turn(outcome, version, response_id, trace))
    }

    fn service_tier(&self) -> Option<String> {
        self.root_service_tier()
    }

    fn propagate_config_update(&self, update: AgentConfigUpdate) {
        match update {
            AgentConfigUpdate::ServiceTier(tier) => self.set_root_service_tier(tier),
        }
    }

    fn get_guardian_package(&self, agent: ThreadId) -> BoxFuture<'_, Option<GuardianRootSnapshot>> {
        Box::pin(self.root_user_authorization(agent))
    }

    fn pending_budget_reminder<'a>(
        &'a self,
        agent: ThreadId,
        window: &'a str,
    ) -> BoxFuture<'a, Option<RolloutBudgetReminder>> {
        Box::pin(async move { LocalAgentControl::pending_budget_reminder(self, agent, window) })
    }

    fn mark_budget_reminder_delivered<'a>(
        &'a self,
        agent: ThreadId,
        window: &'a str,
        reminder: RolloutBudgetReminder,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            LocalAgentControl::mark_budget_reminder_delivered(self, agent, window, reminder);
        })
    }

    fn get_context_settings<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
    ) -> BoxFuture<'a, Result<AgentContextSettingsReadback>> {
        Box::pin(async move {
            let target_id = self.resolve_target(caller, &target)?;
            let (thread, agent_path) = self
                .runtime
                .resolve_loaded_context_settings_target(caller, target_id)
                .await?;
            let _residency_pin = self
                .runtime
                .pin_v2_residency(&thread)
                .await
                .map_err(|err| {
                    if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) {
                        unloaded_agent_context_settings_error(target_id, agent_path.as_ref())
                    } else {
                        err
                    }
                })?;
            let snapshot = thread.session.context_settings_snapshot().await;
            let usage = thread.session.context_usage_snapshot().await;
            Ok(AgentContextSettingsReadback {
                thread_id: target_id,
                agent_path,
                snapshot,
                usage,
            })
        })
    }

    fn update_context_settings<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
        update: ContextSettingsUpdate,
    ) -> BoxFuture<'a, Result<AgentContextSettingsReadback>> {
        Box::pin(async move {
            let target_id = self.resolve_target(caller, &target)?;
            let (thread, agent_path) = self
                .runtime
                .resolve_loaded_context_settings_target(caller, target_id)
                .await?;
            let _residency_pin = self
                .runtime
                .pin_v2_residency(&thread)
                .await
                .map_err(|err| {
                    if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) {
                        unloaded_agent_context_settings_error(target_id, agent_path.as_ref())
                    } else {
                        err
                    }
                })?;
            let snapshot = thread
                .session
                .apply_self_context_settings_update(update, /*captured_revision*/ None)
                .await
                .map_err(|err| {
                    CodexErr::InvalidRequest(format!("invalid context settings update: {err}"))
                })?;
            let usage = thread.session.context_usage_snapshot().await;
            Ok(AgentContextSettingsReadback {
                thread_id: target_id,
                agent_path,
                snapshot,
                usage,
            })
        })
    }

    fn preview_child_shake<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
        mode: ShakeMode,
    ) -> BoxFuture<'a, Result<AgentShakePreviewReadback>> {
        Box::pin(async move {
            let target_id = self.resolve_target(caller, &target)?;
            let (thread, _caller_path, child_path) = self
                .runtime
                .resolve_loaded_descendant_maintenance_target(caller, target_id)
                .await?;
            let _residency_pin = self
                .runtime
                .pin_v2_residency(&thread)
                .await
                .map_err(|err| {
                    if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) {
                        unloaded_agent_maintenance_error(target_id, Some(&child_path))
                    } else {
                        err
                    }
                })?;
            let preview = thread
                .preview_shake(mode)
                .await
                .map_err(|err| CodexErr::InvalidRequest(format!("cannot preview shake: {err}")))?;
            Ok(AgentShakePreviewReadback {
                thread_id: target_id,
                agent_path: child_path,
                preview,
            })
        })
    }

    fn request_child_maintenance<'a>(
        &'a self,
        caller: ThreadId,
        target: AgentTarget,
        op: ExplicitMaintenanceOp,
        source_tool_call_id: Option<codex_tool_call_id::ToolCallId>,
    ) -> BoxFuture<'a, Result<AgentMaintenanceReceipt>> {
        Box::pin(async move {
            let target_id = self.resolve_target(caller, &target)?;
            let (thread, caller_path, child_path) = self
                .runtime
                .resolve_loaded_descendant_maintenance_target(caller, target_id)
                .await?;
            let _residency_pin = self
                .runtime
                .pin_v2_residency(&thread)
                .await
                .map_err(|err| {
                    if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) {
                        unloaded_agent_maintenance_error(target_id, Some(&child_path))
                    } else {
                        err
                    }
                })?;
            let request_id = format!("maint-{}", Uuid::now_v7());
            let parent = ExplicitMaintenanceParentTarget {
                parent_thread_id: caller,
                parent_path: caller_path,
                child_path: child_path.clone(),
                child_thread_id: target_id,
                source_tool_call_id,
            };
            let receipt = thread
                .session
                .request_explicit_maintenance(request_id, op, Some(parent), /*result_tx*/ None)
                .await?;
            Ok(AgentMaintenanceReceipt {
                request_id: receipt.request_id,
                thread_id: target_id,
                agent_path: child_path,
                acceptance: receipt.acceptance,
            })
        })
    }

    fn deliver_maintenance_result<'a>(
        &'a self,
        parent: ExplicitMaintenanceParentTarget,
        result: ExplicitMaintenanceResult,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self
                .runtime
                .ensure_agent_not_closed(parent.parent_thread_id)
                .is_err()
                || self
                    .runtime
                    .registry
                    .completion_delivery_closed(parent.parent_thread_id)
            {
                return;
            }
            let body = serde_json::to_string(&result).unwrap_or_default();
            let communication = AgentMessage::Plaintext(body).into_communication(
                parent.child_path,
                parent.parent_path,
                MessageDeliveryMode::QueueOnly,
            );
            let context = AgentCommunicationContext {
                kind: AgentCommunicationKind::Message,
                sender_thread_id: parent.child_thread_id,
                source_tool_call_id: parent.source_tool_call_id,
                predecessor: None,
            };
            if let Err(err) = self
                .send_inter_agent_communication(
                    parent.parent_thread_id,
                    communication,
                    context,
                    TurnStartOptions::default(),
                )
                .await
            {
                tracing::debug!(
                    parent_thread_id = %parent.parent_thread_id,
                    child_thread_id = %parent.child_thread_id,
                    request_id = %result.request_id,
                    %err,
                    "dropped maintenance completion because parent delivery is unavailable"
                );
            }
        })
    }
}

/// Model-visible rejection for a subagent's `send_message` or `followup_task` to an ancestor.
pub(crate) const ANCESTOR_MESSAGE_REJECTION: &str = "Subagents cannot send free-form messages to their parent or other ancestors. Use report_to_parent(kind=\"blocked\") when you need instructions to continue, report_to_parent(kind=\"answer\") to reply to a question an ancestor sent you, or report_to_parent(kind=\"final\") when your task is done.";

/// Model-visible rejection for a `followup_task` from an agent that is not the target's ancestor.
pub(crate) fn non_ancestor_followup_message(target: &AgentPath) -> String {
    format!(
        "Only an ancestor (parent, grandparent, or root) can start a turn in `{target}`. Use \
         send_message to queue a note it will see at its next turn."
    )
}
