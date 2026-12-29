//! Delivers completion activity and errors. V2 also forwards successful results.
//!
//! Sessions capture terminal state; the controller owns routing and queue-only delivery.
//! Unconsumed results remain available to the source writer through graceful suspension.

use super::LocalAgentControl;
use super::LocalAgentRuntime;
use super::coordinator::AgentAssignmentId;
use super::coordinator::InterruptedChild;
use super::coordinator::TerminalReportPublication;
use crate::agent::api::AgentTurnOutcome;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::agent_communication::SamplingPredecessor;
use crate::session_prefix::format_guardian_interruption_message;
use crate::session_prefix::format_inter_agent_blocked_message;
use crate::session_prefix::format_inter_agent_completion_message;
use crate::session_prefix::format_inter_agent_interruption_message;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::WarningEvent;
use codex_rollout_trace::AgentResultTracePayload;
use codex_rollout_trace::ThreadTraceContext;
use tracing::debug;
use tracing::warn;

impl LocalAgentRuntime {
    /// Publishes the report of a child generation interrupted by `interrupt_idle_assignment` or,
    /// with a `note`, of one interrupted for its waiting parent. Returns false if the report could
    /// not be published.
    #[must_use]
    pub(crate) fn publish_interrupted_assignment(
        &self,
        assignment: &AgentAssignmentId,
        turn_id: &str,
        child_agent_path: AgentPath,
        note: Option<&str>,
    ) -> bool {
        let Some(_parent_assignment) = self.wake_coordinator.parent_assignment(assignment) else {
            return true;
        };
        let Some(parent_agent_path) = child_agent_path
            .as_str()
            .rsplit_once('/')
            .and_then(|(parent, _)| AgentPath::try_from(parent).ok())
        else {
            return false;
        };
        let message = match note {
            Some(note) => format_inter_agent_interruption_message(
                parent_agent_path.clone(),
                child_agent_path.clone(),
                note,
            ),
            None => {
                let Some(message) = format_inter_agent_completion_message(
                    parent_agent_path.clone(),
                    child_agent_path.clone(),
                    &AgentStatus::Interrupted,
                ) else {
                    return false;
                };
                message
            }
        };
        let trigger_turn = !parent_agent_path.is_root() || !self.root_waits_for_children();
        let communication = InterAgentCommunication::new(
            child_agent_path,
            parent_agent_path,
            Vec::new(),
            message,
            trigger_turn,
        );
        matches!(
            self.wake_coordinator
                .publish_terminal_report(assignment, turn_id, communication),
            Some(
                TerminalReportPublication::Published(_)
                    | TerminalReportPublication::AlreadyPublished(_)
            )
        )
    }

    /// Publishes the report of a child generation interrupted for its waiting parent, so the
    /// parent wakes through ordinary report delivery. The child's path comes from its turn
    /// context when the caller has one, and from the registry otherwise. A report that cannot be
    /// published releases the child, as before this report existed.
    pub(crate) fn publish_waiting_parent_report(
        &self,
        child: InterruptedChild,
        child_agent_path: Option<AgentPath>,
        note: &str,
    ) {
        let child_agent_path = child_agent_path.or_else(|| {
            self.registry
                .agent_metadata_for_thread(child.assignment.thread_id)
                .and_then(|metadata| metadata.agent_path)
        });
        let published = child_agent_path.is_some_and(|child_agent_path| {
            self.publish_interrupted_assignment(
                &child.assignment,
                &child.terminal_turn_id,
                child_agent_path,
                Some(note),
            )
        });
        if !published {
            warn!(
                "failed to report interrupted agent {} to its waiting parent",
                child.assignment.thread_id
            );
            self.wake_coordinator.cancel_assignment(&child.assignment);
        }
    }
}

fn record_result_delivery_metric(
    metrics: Option<&codex_otel::MetricsClient>,
    outcome: &'static str,
) {
    if let Some(metrics) = metrics {
        let _ = metrics.counter(
            "codex.multi_agent.result_delivery",
            /*inc*/ 1,
            &[("outcome", outcome)],
        );
    }
}

impl LocalAgentControl {
    /// Routes a captured terminal outcome without retaining the child's live turn context.
    pub(crate) async fn notify_parent_of_terminal_turn(
        &self,
        outcome: AgentTurnOutcome,
        version: MultiAgentVersion,
        completed_response_id: Option<String>,
        trace: &ThreadTraceContext,
    ) -> bool {
        let metrics = codex_otel::global();
        self.notify_parent_of_terminal_turn_with_metrics(
            outcome,
            version,
            completed_response_id,
            trace,
            metrics.as_ref(),
        )
        .await
    }

    async fn notify_parent_of_terminal_turn_with_metrics(
        &self,
        outcome: AgentTurnOutcome,
        version: MultiAgentVersion,
        completed_response_id: Option<String>,
        trace: &ThreadTraceContext,
        metrics: Option<&codex_otel::MetricsClient>,
    ) -> bool {
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            agent_path: Some(child_agent_path),
            ..
        }) = &outcome.source
        else {
            return false;
        };
        let parent_thread_id = *parent_thread_id;
        let status = outcome.status;
        let Some(parent_agent_path) = child_agent_path
            .as_str()
            .rsplit_once('/')
            .and_then(|(parent, _)| AgentPath::try_from(parent).ok())
        else {
            return false;
        };

        if matches!(status, AgentStatus::Completed(_))
            && let Some(parent_turn_id) = outcome.parent_turn_id
        {
            let initiating_thread_id = match outcome.initiating_agent_path.as_ref() {
                Some(initiating_agent_path) if initiating_agent_path != &parent_agent_path => {
                    self.runtime.resolve_agent_reference(
                        outcome.thread_id,
                        &outcome.source,
                        initiating_agent_path.as_str(),
                    )
                    .await
                    .inspect_err(|err| {
                        debug!(
                            "failed to resolve completed activity initiator {initiating_agent_path}: {err}"
                        );
                    })
                    .ok()
                }
                _ => Some(parent_thread_id),
            };
            if let Some(initiating_thread_id) = initiating_thread_id
                && let Err(err) = self
                    .emit_sub_agent_activity(
                        initiating_thread_id,
                        parent_turn_id,
                        SubAgentActivityItem {
                            model: None,
                            reasoning_effort: None,
                            id: format!("subagent-completed-{}", outcome.turn_id),
                            kind: SubAgentActivityKind::Completed,
                            agent_thread_id: outcome.thread_id,
                            agent_path: child_agent_path.clone(),
                        },
                    )
                    .await
            {
                debug!(
                    "failed to emit completed activity to initiating thread {initiating_thread_id}: {err}"
                );
            }
        }

        let message = match (&status, outcome.error_info) {
            // V3 workers report successful results themselves.
            (AgentStatus::Completed(_), _) if version == MultiAgentVersion::V3 => return false,
            (AgentStatus::Errored(error), Some(CodexErrorInfo::TooManyDenials)) => {
                Some(format_guardian_interruption_message(
                    parent_agent_path.clone(),
                    child_agent_path.clone(),
                    error,
                ))
            }
            (AgentStatus::Completed(message), _) if outcome.blocked => {
                Some(format_inter_agent_blocked_message(
                    parent_agent_path.clone(),
                    child_agent_path.clone(),
                    message.as_deref().unwrap_or_default(),
                ))
            }
            _ => format_inter_agent_completion_message(
                parent_agent_path.clone(),
                child_agent_path.clone(),
                &status,
            ),
        };
        let Some(message) = message else {
            return false;
        };
        // Without wake mode, completions to the root are marked as wakes; the root decides on
        // receipt whether it is in wake mode. The root is exempt from the capacity check a
        // triggered send adds. Non-root parents keep `wait_agent`.
        let mut trigger_turn = parent_agent_path.is_root();
        // During graceful tree suspension, deliver synchronously while the child still holds
        // tree membership so results reach a loaded parent before `wait_for_children` closes
        // its queue or land in `runtime.mailboxes` for `save_results_after_eviction`.
        if self.runtime.wake_mode_enabled() && self.runtime.suspension_root().is_none() {
            match self
                .runtime
                .terminal_wake_assignment_for_turn(outcome.thread_id, &outcome.turn_id)
            {
                Some(assignment) => {
                    let trace_message = trace.is_enabled().then(|| message.clone());
                    let communication = InterAgentCommunication::new(
                        child_agent_path.clone(),
                        parent_agent_path.clone(),
                        Vec::new(),
                        message,
                        !parent_agent_path.is_root() || !self.runtime.root_waits_for_children(),
                    );
                    match self.runtime.wake_coordinator.publish_terminal_report(
                        &assignment,
                        &outcome.turn_id,
                        communication,
                    ) {
                        Some(TerminalReportPublication::Published(report_id)) => {
                            debug!("published terminal report {report_id}");
                            record_result_delivery_metric(metrics, "queued");
                        }
                        Some(TerminalReportPublication::AlreadyPublished(report_id)) => {
                            debug!("terminal report {report_id} was already published");
                        }
                        None => {
                            warn!(
                                "failed to publish terminal result for agent {} turn {}",
                                outcome.thread_id, outcome.turn_id
                            );
                            record_result_delivery_metric(metrics, "failed");
                            return false;
                        }
                    }
                    if let Some(message) = trace_message {
                        trace.record_agent_result_interaction(
                            outcome.turn_id.as_str(),
                            parent_thread_id,
                            &AgentResultTracePayload {
                                child_agent_path: child_agent_path.as_str(),
                                message: &message,
                                status: &status,
                            },
                        );
                    }
                    return true;
                }
                // Interrupting the parent's turn detaches its running children, and a detached
                // child's assignment ends with its turn, leaving no report to publish. Queue
                // its completed report for the parent's next turn without waking the parent, so
                // a final or blocked report is not lost. Turns that never held an assignment do
                // not reach this point; the session skips them before reporting.
                None if matches!(status, AgentStatus::Completed(_))
                    && self
                        .runtime
                        .wake_coordinator
                        .current_assignment(outcome.thread_id)
                        .is_none() =>
                {
                    trigger_turn = false;
                }
                None => {
                    debug!(
                        "terminal turn {} has no current wake assignment",
                        outcome.turn_id
                    );
                    return false;
                }
            }
        } else if self.runtime.wake_mode_enabled() && matches!(status, AgentStatus::Interrupted) {
            // Suspension can begin after `session/mod.rs` checks `suspension_root()` for
            // `interrupted_wake_attempt`; do not emit a polling interruption report here.
            return false;
        }
        // `communication` owns the message. Keep a second copy only when the
        // recorder will actually need it after parent delivery succeeds.
        let trace_message = trace.is_enabled().then(|| message.clone());
        let mut communication = InterAgentCommunication::new(
            child_agent_path.clone(),
            parent_agent_path,
            Vec::new(),
            message,
            trigger_turn,
        );
        communication.id = Some(ResponseItemId::with_suffix("msg", uuid::Uuid::now_v7()));
        let mut context =
            AgentCommunicationContext::new(AgentCommunicationKind::Result, outcome.thread_id);
        context.predecessor = Some(SamplingPredecessor(completed_response_id));
        let delivery = self
            .deliver_polling_completion_with_context(
                parent_thread_id,
                outcome.thread_id,
                communication,
                context,
            )
            .await;
        record_result_delivery_metric(metrics, if delivery.is_ok() { "queued" } else { "failed" });
        if let Err(err) = delivery {
            warn!("failed to notify parent thread {parent_thread_id}: {err}");
            if let Ok(state) = self.runtime.upgrade()
                && let Ok(sender) = state.get_thread(outcome.thread_id).await
            {
                let diagnostic: String = err.to_string().chars().take(512).collect();
                sender.session.send_event_raw(Event {
                    id: outcome.turn_id.clone(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: format!("Could not deliver completion to parent {parent_thread_id}: {diagnostic}"),
                    }),
                }).await;
            }
            return false;
        }
        if let Some(message) = trace_message {
            trace.record_agent_result_interaction(
                outcome.turn_id.as_str(),
                parent_thread_id,
                &AgentResultTracePayload {
                    child_agent_path: child_agent_path.as_str(),
                    message: &message,
                    status: &status,
                },
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::control::AssignmentPhase;
    use crate::agent::control::TurnEndDisposition;
    use codex_otel::MetricsClient;
    use codex_otel::MetricsConfig;
    use codex_protocol::ThreadId;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::AggregatedMetrics;
    use opentelemetry_sdk::metrics::data::MetricData;
    use pretty_assertions::assert_eq;
    use std::collections::BTreeMap;

    fn test_metrics() -> MetricsClient {
        MetricsClient::new(
            MetricsConfig::in_memory(
                "test",
                "codex-core",
                env!("CARGO_PKG_VERSION"),
                InMemoryMetricExporter::default(),
            )
            .with_runtime_reader(),
        )
        .expect("create in-memory metrics client")
    }

    fn result_delivery_counts(metrics: &MetricsClient) -> BTreeMap<String, u64> {
        let snapshot = metrics.snapshot().expect("snapshot metrics");
        let Some(metric) = snapshot
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == "codex.multi_agent.result_delivery")
        else {
            return BTreeMap::new();
        };
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("expected u64 counter sum for codex.multi_agent.result_delivery");
        };
        sum.data_points()
            .map(|point| {
                let outcome = point
                    .attributes()
                    .find(|attribute| attribute.key.as_str() == "outcome")
                    .expect("outcome attribute")
                    .value
                    .as_str()
                    .to_string();
                (outcome, point.value())
            })
            .collect()
    }

    #[tokio::test]
    async fn wake_mode_reports_record_result_delivery_metric() {
        let control = LocalAgentControl::default();
        control.runtime.enable_wake_mode();
        let coordinator = &control.runtime.wake_coordinator;
        let metrics = test_metrics();
        let trace = ThreadTraceContext::disabled();

        // Successful wake-mode publish counts once as "queued" (and duplicate publish does not
        // double-count).
        let root_id = ThreadId::new();
        let child_id = ThreadId::new();
        let child_path = AgentPath::try_from("/root/worker").expect("agent path");
        let root_assignment = coordinator
            .begin_or_continue_assignment(
                root_id,
                None,
                "root-turn",
                /*allow_new_generation*/ true,
            )
            .expect("root assignment starts");
        let child_assignment = coordinator
            .reserve_child_assignment(root_assignment.clone(), child_id)
            .expect("child assignment admitted")
            .commit()
            .expect("child assignment commits");
        coordinator
            .begin_or_continue_assignment(
                child_id,
                Some(root_assignment.clone()),
                "child-turn",
                /*allow_new_generation*/ false,
            )
            .expect("child turn starts");
        assert_eq!(
            coordinator.classify_turn_end(
                &child_assignment,
                "child-turn",
                TurnEndDisposition::Succeeded,
            ),
            Ok(AssignmentPhase::Completed)
        );
        let outcome = AgentTurnOutcome {
            thread_id: child_id,
            turn_id: "child-turn".to_string(),
            source: SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root_id,
                depth: 1,
                agent_path: Some(child_path.clone()),
                agent_nickname: None,
                agent_role: None,
            }),
            status: AgentStatus::Completed(Some("done".to_string())),
            blocked: false,
            error_info: None,
            parent_turn_id: None,
            initiating_agent_path: None,
        };

        assert!(
            control
                .notify_parent_of_terminal_turn_with_metrics(
                    outcome.clone(),
                    MultiAgentVersion::V2,
                    None,
                    &trace,
                    Some(&metrics),
                )
                .await
        );
        assert_eq!(
            result_delivery_counts(&metrics),
            BTreeMap::from([("queued".to_string(), 1)])
        );

        // Idempotent re-notification returns true without double-counting (runtime_reader snapshots
        // are delta-based, so no new increments appear).
        assert!(
            control
                .notify_parent_of_terminal_turn_with_metrics(
                    outcome,
                    MultiAgentVersion::V2,
                    None,
                    &trace,
                    Some(&metrics),
                )
                .await
        );
        assert_eq!(result_delivery_counts(&metrics), BTreeMap::new());

        // Failed wake-mode publish (parent assignment already closed) counts as "failed".
        let root_id_2 = ThreadId::new();
        let child_id_2 = ThreadId::new();
        let root_assignment_2 = coordinator
            .begin_or_continue_assignment(
                root_id_2,
                None,
                "root-turn-2",
                /*allow_new_generation*/ true,
            )
            .expect("second root assignment starts");
        let child_assignment_2 = coordinator
            .reserve_child_assignment(root_assignment_2.clone(), child_id_2)
            .expect("second child assignment admitted")
            .commit()
            .expect("second child assignment commits");
        coordinator
            .begin_or_continue_assignment(
                child_id_2,
                Some(root_assignment_2.clone()),
                "child-turn-2",
                /*allow_new_generation*/ false,
            )
            .expect("second child turn starts");
        assert_eq!(
            coordinator.classify_turn_end(
                &child_assignment_2,
                "child-turn-2",
                TurnEndDisposition::Succeeded,
            ),
            Ok(AssignmentPhase::Completed)
        );
        coordinator.cancel_assignment(&root_assignment_2);
        let failed_outcome = AgentTurnOutcome {
            thread_id: child_id_2,
            turn_id: "child-turn-2".to_string(),
            source: SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root_id_2,
                depth: 1,
                agent_path: Some(child_path),
                agent_nickname: None,
                agent_role: None,
            }),
            status: AgentStatus::Completed(Some("done".to_string())),
            blocked: false,
            error_info: None,
            parent_turn_id: None,
            initiating_agent_path: None,
        };
        assert!(
            !control
                .notify_parent_of_terminal_turn_with_metrics(
                    failed_outcome,
                    MultiAgentVersion::V2,
                    None,
                    &trace,
                    Some(&metrics),
                )
                .await
        );
        assert_eq!(
            result_delivery_counts(&metrics),
            BTreeMap::from([("failed".to_string(), 1)])
        );
    }
}
