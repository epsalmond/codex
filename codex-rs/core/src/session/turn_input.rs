//! Handles reply-bearing turn-input operations.
//!
//! This is the one place Core decides whether submitted input starts a turn,
//! steers an active turn, or is rejected. It replies after that decision; it
//! does not wait for user-prompt hooks, updating the in-memory model context,
//! rollout persistence, or sampling.
//!
//! Persistent thread settings apply on Started and Steered. Turn start
//! options only update turn context on Started; input provenance follows each request.
//! Host shutdown admission is checked before reserving or starting a new turn.
//! Parent-delegated input and native child results finish admitted work during drain.
//! Other automatic starts remain gated.
//! Realtime drain refusals are returned to the fanout for ordered session teardown.
//! Sender evidence is read without the active-turn lock and bound to the accepted turn.

use super::TurnInput;
use super::UserInputMetadata;
use super::input_queue::InputQueueEntry;
use super::input_queue::SubmittedAdditionalContext;
use super::session::Session;
use super::session::SessionConfiguration;
use super::session::SessionSettingsUpdate;
use super::thread_settings;
use super::turn_context::NewTurnContextOptions;
use super::turn_context::TurnContext;
use super::wake_assignments::UnstartedTurnAssignment;
use crate::WithTurnExtensionData;
use crate::agent::control::WorkAdmissionError;
use crate::agent::helper_daybreak::turn::DaybreakTurnAdmission;
use crate::agent::helper_daybreak::turn::SavedProgramResolution;
use crate::context::ContextualUserFragment;
use crate::context::GuardianSenderMessages;
use crate::context::world_state::AdditionalContextState;
use crate::state::ActiveTurn;
use crate::state::TurnState;
use crate::tasks::RegularTask;
use crate::tasks::TaskStartOutcome;
use crate::tasks::TurnReservation;
use crate::tasks::TurnStartHoldPoint;
use crate::tasks::wait_if_turn_start_held;
use codex_extension_api::NativeRealtimeOrigin;
use codex_features::Feature;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::SenderUserMessages;
use codex_history::UserInputOrigin;
use codex_protocol::config_types::ModeKind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::NonSteerableTurnKind;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::turn_input::AnnotatedResponseItem;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::ResponsesApiClientMetadataUpdate;
type SubmittedTurnInput = codex_protocol::turn_input::TurnInput<ResolvedUserInput>;
use codex_protocol::turn_input::TurnInputMode;
type TurnInputRequest = codex_protocol::turn_input::TurnInputRequest<ResolvedUserInput>;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;
use codex_user_input::ResolvedUserInput;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio::time::timeout_at;

/// Longest time explicit input waits for a starting turn (slot reserved, task not installed yet)
/// before replacing it. A start normally takes milliseconds. Input runs on the submission loop,
/// so the bound keeps a reservation that never installs its task from also blocking later ops
/// such as `Interrupt` and `Shutdown`.
const STARTING_TURN_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

/// How many more times explicit input whose reservation another turn took before its task
/// started looks again for a turn to steer into or a free slot.
const LOST_RESERVATION_RETRIES: usize = 2;
#[path = "turn_input_agent.rs"]
mod agent;

#[cfg(test)]
#[path = "turn_input_tests.rs"]
mod tests;

/// Why input is starting a turn; shared by admission and input delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnStartKind {
    User,
    Automatic,
    Recovery,
}

impl TurnStartKind {
    fn permits_mode(self, mode: ModeKind) -> bool {
        match self {
            Self::User | Self::Recovery => true,
            Self::Automatic => mode != ModeKind::Plan,
        }
    }

    /// Automatic work may neither leave an existing Plan mode nor enter it.
    fn permits_settings(
        self,
        current: &SessionConfiguration,
        proposed: &SessionConfiguration,
    ) -> bool {
        self.permits_mode(current.step_settings.collaboration_mode.mode)
            && self.permits_mode(proposed.step_settings.collaboration_mode.mode)
    }
}

/// Input `start_or_steer` or `steer` still has to deliver.
enum ExplicitInput {
    /// As submitted.
    Submitted {
        input: Box<SubmittedTurnInput>,
        /// Sender evidence captured before any admission lock, bound to whichever turn accepts it.
        sender_messages: Option<GuardianSenderMessages>,
        /// Client context delivered with the input once it passes its hooks.
        additional_context: Option<BTreeMap<String, AdditionalContextEntry>>,
    },
    /// Prepared for a start whose reservation was lost before its task was installed: acceptance
    /// order reserved, with the submitted context still undelivered.
    Prepared {
        items: Vec<TurnInput>,
        additional_context: Option<BTreeMap<String, AdditionalContextEntry>>,
    },
}

/// Thread settings and start-only options prepared before Core knows whether
/// turn input starts or steers.
///
/// Thread settings are validated up front but only applied after Core accepts
/// the input. Start-only options are only consumed by `apply_started`.
struct PreparedTurnInputSettings {
    thread_settings_update: Option<SessionSettingsUpdate>,
    start_options: TurnStartOptions,
    idle_admission: Option<DaybreakTurnAdmission>,
}

impl PreparedTurnInputSettings {
    /// Validates turn-input settings without applying them so rejected input
    /// leaves the thread unchanged.
    async fn prepare(
        session: &Session,
        thread_settings: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
        start_options: TurnStartOptions,
    ) -> CodexResult<Self> {
        let thread_settings = thread_settings.into();
        let thread_settings_update = if thread_settings.request
            == ThreadSettingsOverrides::default()
            && thread_settings.turn_extension_init.is_none()
        {
            None
        } else {
            let updates = thread_settings::prepare_update(
                thread_settings,
                &session.services.selected_capability_roots,
            );
            session
                .preview_settings(&updates)
                .await
                .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
            Some(updates)
        };
        Ok(Self {
            thread_settings_update,
            start_options,
            idle_admission: None,
        })
    }

    /// Takes these settings for a start and leaves what another attempt of the same input needs
    /// if that start loses its reservation: the start options, without the persistent settings
    /// the start applies.
    fn take_for_start(&mut self) -> Self {
        let retry = Self {
            thread_settings_update: None,
            start_options: self.start_options.clone(),
            idle_admission: self.idle_admission.clone(),
        };
        std::mem::replace(self, retry)
    }

    fn required_active_final_output_json_schema(&self) -> Option<&Value> {
        self.start_options.final_output_json_schema.as_ref()
    }

    /// Applies persistent settings and start-only options before creating a
    /// new turn context. Returns `None` if admission rejects the candidate,
    /// without committing its settings.
    async fn apply_started(
        self,
        session: &Arc<Session>,
        submission_id: String,
        kind: TurnStartKind,
    ) -> CodexResult<Option<Arc<TurnContext>>> {
        let TurnStartOptions {
            client_turn_id,
            inferred_workspace_kind,
            turn_trigger,
            final_output_json_schema,
            direct_only_tool_namespaces,
            service_tier,
            prompt_cache_ttl,
            parent_turn_id,
            initiating_agent_path,
            root_turn_id,
            cyber_access_program,
            inherited_client_metadata,
        } = self.start_options;
        // Children inherit the queue trigger for attribution. Only the original
        // queued message carries a one-shot admission, including an unset choice.
        let queued_input = matches!(self.idle_admission, Some(DaybreakTurnAdmission::Queue(_)));
        let daybreak_admission = if kind == TurnStartKind::User && !queued_input {
            DaybreakTurnAdmission::for_helper(session)
        } else {
            self.idle_admission
        };
        let emit_thread_settings_applied = self.thread_settings_update.is_some();
        let _settings_guard = if emit_thread_settings_applied {
            Some(thread_settings::acquire_persistence_lock(session).await)
        } else {
            None
        };
        let mut updates = self.thread_settings_update.unwrap_or_default();
        updates.service_tier_for_turn = service_tier;

        let options = NewTurnContextOptions {
            client_turn_id,
            direct_only_tool_namespaces,
            final_output_json_schema,
            prompt_cache_ttl,
            cyber_access_program,
            daybreak_admission,
        };
        let turn_context = match kind {
            TurnStartKind::User | TurnStartKind::Recovery => Some(
                session
                    .new_turn_with_sub_id(submission_id.clone(), updates, options)
                    .await?,
            ),
            TurnStartKind::Automatic => {
                session
                    .new_turn_with_sub_id_if(
                        submission_id.clone(),
                        updates,
                        options,
                        |current, proposed| kind.permits_settings(current, proposed),
                    )
                    .await?
            }
        };
        let Some((turn_context, settings_snapshot)) = turn_context else {
            return Ok(None);
        };
        // Both queue dispatchers remove the item on Started. Reject it before
        // recording any input so the user can retry it with a compatible model.
        if queued_input
            && let Some(saved) = turn_context.extension_data.get::<SavedProgramResolution>()
        {
            saved.validate()?;
        }
        if kind == TurnStartKind::Recovery {
            // Recovered prompts are already in model history, but their live provenance
            // cannot be renewed. A later steer must not reinterpret the recovered input.
            super::InputOrigin::UNKNOWN.record(&turn_context);
        }
        turn_context
            .turn_metadata_state
            .update_responsesapi_client_metadata(ResponsesApiClientMetadataUpdate {
                replacement: Some(inherited_client_metadata),
                ..Default::default()
            });
        if let Some(kind) = inferred_workspace_kind {
            turn_context
                .turn_metadata_state
                .set_inferred_workspace_kind(kind);
        }
        if let Some(turn_trigger) = turn_trigger {
            turn_context
                .turn_metadata_state
                .set_turn_trigger(turn_trigger);
        }
        if emit_thread_settings_applied {
            thread_settings::emit_applied(session, submission_id, settings_snapshot).await;
        }
        if let Some(parent_turn_id) = parent_turn_id {
            if let Some(initiating_agent_path) = initiating_agent_path {
                turn_context
                    .turn_metadata_state
                    .set_initiating_agent_path(initiating_agent_path);
            }
            turn_context
                .turn_metadata_state
                .set_parent_turn_id(parent_turn_id);
        }
        if let Some(root_turn_id) = root_turn_id {
            turn_context
                .turn_metadata_state
                .set_root_turn_id(root_turn_id);
        }
        Ok(Some(turn_context))
    }

    /// Applies only persistent settings after steering succeeds. The active
    /// turn keeps its existing context; subsequent turns see the update.
    async fn apply_steered(self, session: &Session, submission_id: String) -> CodexResult<()> {
        let Some(thread_settings_update) = self.thread_settings_update else {
            return Ok(());
        };
        thread_settings::apply_update(session, submission_id, thread_settings_update)
            .await
            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))
    }
}

#[cfg(test)]
pub(super) async fn handle(
    session: &Arc<Session>,
    request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
    mode: TurnInputMode,
    submission_id: String,
) -> CodexResult<TurnInputSubmission> {
    admit(
        session,
        &tracing::Span::none(),
        request.into(),
        mode,
        submission_id,
        /*realtime_admission*/ None,
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) struct RealtimeAdmission<'a> {
    pub(super) handoff_id: Option<uuid::Uuid>,
    pub(super) media_call_id: Option<&'a str>,
}

#[tracing::instrument(
    name = "codex.turn_input",
    level = "trace",
    skip_all,
    fields(conversation.id = %session.thread_id, turn.id)
)]
pub(super) async fn admit(
    session: &Arc<Session>,
    dispatch_span: &tracing::Span,
    request: WithTurnExtensionData<TurnInputRequest>,
    mode: TurnInputMode,
    submission_id: String,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    session.conversation.check_history_recovery()?;
    if request.request.start.service_tier.is_some()
        && let Some(reason) = crate::agent::host::service_tier_override_rejection(session)
    {
        return Err(CodexErr::InvalidRequest(reason.into()));
    }
    if let SubmittedTurnInput::ResponseItem(item)
    | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. }) =
        &request.request.input
    {
        session.validate_injected_response_item(item)?;
    }
    // Native agent follow-ups do not use the request's additional context.
    if !(matches!(mode, TurnInputMode::StartOrSteer)
        && matches!(
            request.request.input,
            SubmittedTurnInput::InterAgentCommunication(_)
        ))
    {
        request
            .request
            .additional_context
            .iter()
            .flat_map(BTreeMap::values)
            .try_for_each(AdditionalContextEntry::validate)
            .map_err(|message| CodexErr::InvalidRequest(message.to_owned()))?;
    }
    let result = match mode {
        TurnInputMode::StartOrSteer => {
            start_or_steer(
                session,
                dispatch_span,
                request,
                submission_id,
                realtime_admission,
            )
            .await
        }
        TurnInputMode::StartIfIdle => {
            let kind = match &request.request.input {
                SubmittedTurnInput::UserInput { content, .. } if !content.is_empty() => {
                    TurnStartKind::User
                }
                SubmittedTurnInput::UserInput { .. }
                | SubmittedTurnInput::ResponseItem(_)
                | SubmittedTurnInput::AnnotatedResponseItem(_)
                | SubmittedTurnInput::InterAgentCommunication(_) => TurnStartKind::Automatic,
            };
            start_if_idle(
                session,
                request,
                submission_id,
                kind,
                /*expected_previous_turn_id*/ None,
                realtime_admission,
            )
            .await
        }
        TurnInputMode::ContinueIfIdle {
            expected_previous_turn_id,
        } => {
            let mut request = request;
            match &request.request.input {
                SubmittedTurnInput::ResponseItem(_)
                | SubmittedTurnInput::AnnotatedResponseItem(_) => {
                    request.request.start.client_turn_id = None;
                }
                SubmittedTurnInput::UserInput { content, .. } if content.is_empty() => {
                    request.request.start = session.agent_message_wake_options().await;
                }
                SubmittedTurnInput::UserInput { .. }
                | SubmittedTurnInput::InterAgentCommunication(_) => {
                    return Err(CodexErr::InvalidRequest(
                        "continuation requires internal response input or an empty wake"
                            .to_string(),
                    ));
                }
            }
            start_if_idle(
                session,
                request,
                submission_id,
                TurnStartKind::Recovery,
                Some(expected_previous_turn_id),
                realtime_admission,
            )
            .await
        }
        TurnInputMode::Steer { expected_turn_id } => {
            steer(
                session,
                dispatch_span,
                request,
                expected_turn_id,
                submission_id,
                realtime_admission,
            )
            .await
        }
    };
    // Record the turn ID on the input span, including when it starts a new turn.
    if let Ok(
        TurnInputSubmission::Started { turn_id, .. } | TurnInputSubmission::Steered { turn_id, .. },
    ) = &result
    {
        tracing::Span::current().record("turn.id", turn_id);
    }
    result
}

#[tracing::instrument(
    name = "codex.turn_input",
    level = "trace",
    skip_all,
    fields(conversation.id = %session.thread_id, turn.id)
)]
pub(super) async fn handle_recovery(
    session: &Arc<Session>,
    thread_settings: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    start_options: TurnStartOptions,
    submission_id: String,
) -> CodexResult<TurnInputSubmission> {
    session.conversation.check_history_recovery()?;
    let WithTurnExtensionData {
        request: thread_settings,
        turn_extension_init,
    } = thread_settings.into();
    let request = TurnInputRequest::user_input(Vec::new())
        .with_thread_settings(thread_settings)
        .on_start(start_options);
    let result = start_if_idle(
        session,
        WithTurnExtensionData {
            request,
            turn_extension_init,
        },
        submission_id,
        TurnStartKind::Recovery,
        /*expected_previous_turn_id*/ None,
        /*realtime_admission*/ None,
    )
    .await;
    if let Ok(TurnInputSubmission::Started { turn_id, .. }) = &result {
        tracing::Span::current().record("turn.id", turn_id);
    }
    result
}

/// Maps a reserved start's outcome to its submission. Only a turn whose task was installed is
/// reported as started.
fn started_submission(
    outcome: TaskStartOutcome,
    turn_id: String,
    root_turn_id: String,
) -> CodexResult<TurnInputSubmission> {
    Ok(match outcome {
        TaskStartOutcome::Started => TurnInputSubmission::Started {
            turn_id,
            root_turn_id,
        },
        TaskStartOutcome::Rejected(error) => TurnInputSubmission::NotSubmitted {
            reason: not_submitted_reason(&error),
        },
        // Another turn took the slot, or an interrupt cleared it, before the task was installed.
        // The turn ended with `TurnAborted` and only reserved mail went back to the mailbox, so
        // the caller keeps its own input instead of losing it with a turn that never ran.
        TaskStartOutcome::Aborted | TaskStartOutcome::Lost(_) => {
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::NotIdle,
            }
        }
    })
}

fn not_submitted_reason(error: &WorkAdmissionError) -> NotSubmittedReason {
    match error {
        WorkAdmissionError::Closed => NotSubmittedReason::ServerDraining,
        WorkAdmissionError::CapacityReached => NotSubmittedReason::RootTurnCapacityReached,
    }
}

fn user_input_metadata(
    request: &mut TurnInputRequest,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> UserInputMetadata {
    const DICTATION_KEY: &str = "codex_app_used_dictation";
    // Capture provenance on this input before applying mutable turn metadata.
    let metadata = &mut request.responsesapi_client_metadata;
    let replacement = metadata
        .replacement
        .as_mut()
        .and_then(|map| map.remove(DICTATION_KEY));
    let patch = metadata
        .patch
        .as_mut()
        .and_then(|map| map.remove(DICTATION_KEY));
    let native_realtime_origin = match realtime_admission {
        Some(admission) => super::input_origin::voice_origin(admission.media_call_id),
        None if request.start.turn_trigger.as_deref() == Some("realtime") => {
            NativeRealtimeOrigin::Ambiguous
        }
        None => NativeRealtimeOrigin::Typed,
    };
    UserInputMetadata {
        native_realtime_origin,
        used_dictation: patch.or(replacement).and_then(|value| value.parse().ok()),
        origin: UserInputOrigin::from_turn_trigger(request.start.turn_trigger.as_deref()),
        response_item_uuid: request.user_item_uuid,
        realtime_handoff_id: realtime_admission.and_then(|admission| admission.handoff_id),
        extension_data: request.user_input_extension_data.clone(),
        ..Default::default()
    }
}

async fn start_or_steer(
    session: &Arc<Session>,
    dispatch_span: &tracing::Span,
    request: WithTurnExtensionData<TurnInputRequest>,
    submission_id: String,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    if matches!(
        request.request.input,
        SubmittedTurnInput::InterAgentCommunication(_)
    ) {
        return agent::submit(session, request, submission_id).await;
    }
    let WithTurnExtensionData {
        mut request,
        turn_extension_init,
    } = request;
    let input_metadata = user_input_metadata(&mut request, realtime_admission);
    let TurnInputRequest {
        input,
        thread_settings,
        start,
        additional_context,
        responsesapi_client_metadata,
        ..
    } = request;
    match &input {
        SubmittedTurnInput::UserInput { .. }
        | SubmittedTurnInput::ResponseItem(ResponseItem::FunctionCallOutput {
            call_id: None,
            ..
        })
        | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem {
            item: ResponseItem::FunctionCallOutput { call_id: None, .. },
            ..
        }) => {}
        _ => {
            return Err(CodexErr::InvalidRequest(
                "only user input, agent messages, or standalone function-call outputs can start or steer a turn"
                    .to_string(),
            ));
        }
    }
    let mut settings = PreparedTurnInputSettings::prepare(
        session,
        WithTurnExtensionData {
            request: thread_settings,
            turn_extension_init,
        },
        start,
    )
    .await?;
    // MAv1 sends explicit input to spawned agents as part of an existing
    // parent's work. Client RPCs are gated separately by the host.
    let is_delegated_input = settings.start_options.parent_turn_id.is_some()
        && matches!(
            session
                .state
                .lock()
                .await
                .session_configuration
                .session_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        );
    let mut input = input;
    let sender_messages = capture_sender_user_messages(session, &mut input).await;
    let mut input = ExplicitInput::Submitted {
        input: Box::new(input),
        sender_messages,
        additional_context,
    };
    let mut retries_left = LOST_RESERVATION_RETRIES;
    // Input never races a starting turn, one that reserved the slot without installing its task
    // yet, such as an automatic wake binding its assignment. It steers into that turn once it
    // runs, or starts after the turn releases the slot. A finishing turn, or a start that outlives
    // the wait, is replaced as before. A free slot is reserved before this turn binds its
    // assignment. One deadline covers every attempt, so retries cannot stretch how long this
    // input holds the submission loop.
    let deadline = Instant::now() + STARTING_TURN_WAIT_TIMEOUT;
    // An attempt whose reservation is lost keeps the assignment it holds for the next attempt,
    // which binds under the same submission id and so continues it rather than starting another
    // generation. Only giving up releases it, by dropping this guard: when the retries run out,
    // when input is not submitted, on an error, or when the input steers into a turn that took
    // the slot. That turn already runs without this binding, so it could never end the
    // assignment; a waiting parent instead learns the generation did no work.
    let mut held_assignment: Option<UnstartedTurnAssignment<'_>> = None;
    loop {
        let (turn_state, assignment_guard, _admission) = loop {
            match session
                .steer_input(
                    dispatch_span,
                    &mut input,
                    /*expected_turn_id*/ None,
                    settings.required_active_final_output_json_schema(),
                    responsesapi_client_metadata.clone(),
                    input_metadata.clone(),
                )
                .await
            {
                Ok((turn_id, root_turn_id)) => {
                    settings.apply_steered(session, submission_id).await?;
                    return Ok(TurnInputSubmission::Steered {
                        turn_id,
                        root_turn_id,
                    });
                }
                Err(NotSubmittedReason::NoActiveTurn) => {}
                Err(reason) => return Ok(TurnInputSubmission::NotSubmitted { reason }),
            }
            let mut slot_wait = {
                let mut active_turn = session.active_turn.lock().await;
                let wait = match active_turn.as_ref() {
                    Some(turn)
                        if turn.task.as_ref().is_some_and(|task| {
                            task.kind != crate::state::TaskKind::Regular
                                || task.task.reads_pending_input()
                        }) =>
                    {
                        continue;
                    }
                    // A running task that does not read pending input (such as a user shell
                    // command) cannot accept steers and must not be clobbered on timeout; wait
                    // for its slot up to the deadline instead of dropping a held assignment.
                    Some(turn) if turn.task.is_some() => {
                        if Instant::now() < deadline {
                            Some(turn.task_installed.subscribe())
                        } else {
                            return Ok(TurnInputSubmission::NotSubmitted {
                                reason: NotSubmittedReason::NotIdle,
                            });
                        }
                    }
                    Some(turn) if turn.finishing.is_none() && Instant::now() < deadline => {
                        Some(turn.task_installed.subscribe())
                    }
                    None | Some(_) => None,
                };
                match wait {
                    Some(slot_wait) => slot_wait,
                    None => {
                        let admission = if is_delegated_input {
                            None
                        } else {
                            let Some(admission) = session.services.extensions.admit_turn_start()
                            else {
                                return Ok(TurnInputSubmission::NotSubmitted {
                                    reason: NotSubmittedReason::ServerDraining,
                                });
                            };
                            Some(admission)
                        };
                        // From here until its task is installed, every exit gives back the
                        // assignment this turn holds, including one handed over below.
                        let assignment_guard = held_assignment.take().unwrap_or_else(|| {
                            session.guard_unstarted_turn_assignment(&submission_id)
                        });
                        // A replaced start's own bind, release or task start later finds this
                        // reservation and leaves it alone. It binds only while it holds the slot,
                        // under this lock, so handing its binding over here, under the same lock,
                        // leaves no window in which either start can bind against the other.
                        if let Some(replaced_turn_id) = active_turn
                            .take()
                            .filter(|turn| turn.finishing.is_none())
                            .and_then(|turn| turn.reserved_turn_id)
                        {
                            session.services.local_agent_runtime.hand_off_wake_turn(
                                session.thread_id,
                                &replaced_turn_id,
                                &submission_id,
                            );
                        }
                        let reserved = active_turn.insert(ActiveTurn {
                            reserved_turn_id: Some(submission_id.clone()),
                            ..ActiveTurn::default()
                        });
                        break (
                            Arc::clone(&reserved.turn_state),
                            assignment_guard,
                            admission,
                        );
                    }
                }
            };
            // The sender closes when the starting or non-reading turn releases the slot.
            tokio::select! {
                _ = timeout_at(deadline, slot_wait.changed()) => {}
                () = session.services.local_agent_runtime.shutdown.cancelled() => {
                    return Ok(TurnInputSubmission::NotSubmitted {
                        reason: NotSubmittedReason::ServerDraining,
                    });
                }
            }
        };
        match start_reserved(
            session,
            ReservedExplicitStart {
                turn_state,
                assignment_guard,
                settings: settings.take_for_start(),
                submission_id: &submission_id,
                input_metadata: input_metadata.clone(),
                responsesapi_client_metadata: &responsesapi_client_metadata,
            },
            &mut input,
        )
        .await?
        {
            ReservedStart::Submitted(submission) => return Ok(submission),
            ReservedStart::Lost(assignment_guard) => held_assignment = Some(assignment_guard),
        }
        // Another turn took the slot, or an interrupt cleared it, before this turn's task was
        // installed. Nothing announced this turn, so look again for a turn to steer into or a
        // free slot rather than hand the caller back its input.
        if retries_left == 0 {
            return Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::NotIdle,
            });
        }
        retries_left -= 1;
    }
}

/// What `start_reserved` needs besides the input it may hand back.
struct ReservedExplicitStart<'a, 's> {
    turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    assignment_guard: UnstartedTurnAssignment<'s>,
    settings: PreparedTurnInputSettings,
    submission_id: &'a str,
    input_metadata: UserInputMetadata,
    responsesapi_client_metadata: &'a ResponsesApiClientMetadataUpdate,
}

enum ReservedStart<'s> {
    Submitted(TurnInputSubmission),
    /// The reservation was replaced or released before the task was installed. No `TurnAborted`
    /// announces the turn, and the guard still holds any assignment the turn bound.
    Lost(UnstartedTurnAssignment<'s>),
}

/// Starts explicit input in the slot `start_or_steer` reserved for it. If the reservation is lost
/// before the task is installed, `input` holds what is left to deliver.
async fn start_reserved<'s>(
    session: &Arc<Session>,
    start: ReservedExplicitStart<'_, 's>,
    input: &mut ExplicitInput,
) -> CodexResult<ReservedStart<'s>> {
    let ReservedExplicitStart {
        turn_state,
        mut assignment_guard,
        settings,
        submission_id,
        input_metadata,
        responsesapi_client_metadata,
    } = start;
    let delegated = settings.start_options.parent_turn_id.is_some();
    let turn_context = match settings
        .apply_started(session, submission_id.to_string(), TurnStartKind::User)
        .await
    {
        Ok(Some(turn_context)) => turn_context,
        Ok(None) => unreachable!("explicit user input can enter Plan mode"),
        Err(error) => {
            session.clear_taskless_turn(&turn_state).await;
            return Err(error);
        }
    };
    if delegated
        && matches!(
            turn_context.session_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        )
    {
        turn_context.turn_metadata_state.sampling.mark_unknown();
    }
    assignment_guard.record_turn_context(&turn_context);
    let held =
        wait_if_turn_start_held(session.thread_id, TurnStartHoldPoint::InputBeforeBind).await;
    match session
        .bind_in_reservation(&turn_state, || {
            if held.injected_failure() {
                return Err(CodexErr::InvalidRequest(
                    "turn start failed at a test hold point".to_string(),
                ));
            }
            session.bind_wake_assignment(&turn_context, /*allow_new_generation*/ true)
        })
        .await
    {
        Some(Ok(())) => {}
        Some(Err(error)) => {
            session.clear_taskless_turn(&turn_state).await;
            return Err(error);
        }
        // Replaced or interrupted before this attempt bound anything.
        None => return Ok(ReservedStart::Lost(assignment_guard)),
    }
    if let Err(error) = session.register_root_turn_lifecycle(turn_context.as_ref()) {
        tracing::warn!(%error, "root turn admission rejected by lifecycle coordinator");
        session.clear_taskless_turn(&turn_state).await;
        return Ok(ReservedStart::Submitted(
            TurnInputSubmission::NotSubmitted {
                reason: not_submitted_reason(&error),
            },
        ));
    }
    turn_context
        .turn_metadata_state
        .update_responsesapi_client_metadata(responsesapi_client_metadata.clone());
    let (task_input, additional_context) = match std::mem::replace(
        input,
        ExplicitInput::Prepared {
            items: Vec::new(),
            additional_context: None,
        },
    ) {
        ExplicitInput::Submitted {
            input: submitted,
            sender_messages,
            additional_context,
        } => {
            let submitted = *submitted;
            let has_explicit_input = match &submitted {
                SubmittedTurnInput::UserInput { content, .. } => !content.is_empty(),
                SubmittedTurnInput::ResponseItem(_)
                | SubmittedTurnInput::AnnotatedResponseItem(_)
                | SubmittedTurnInput::InterAgentCommunication(_) => true,
            };
            let mut task_input = Vec::new();
            if has_explicit_input {
                task_input.push(
                    pending_turn_input(
                        session,
                        submitted,
                        sender_messages.as_ref(),
                        &turn_context.sub_id,
                        input_metadata,
                    )
                    .await,
                );
            }
            (task_input, additional_context)
        }
        ExplicitInput::Prepared {
            mut items,
            additional_context,
        } => {
            rebind_receiver_turn_id(&mut items, &turn_context.sub_id);
            (items, additional_context)
        }
    };
    if let Some(context) = additional_context.clone() {
        turn_context
            .extension_data
            .insert(SubmittedAdditionalContext(context));
    }
    let resumes_wakeups = task_input
        .iter()
        .any(|item| matches!(item, TurnInput::UserInput { .. }));
    session.clear_connector_selection().await;
    if resumes_wakeups {
        // The reservation above keeps held mail from starting a wake turn once the pause clears.
        session.resume_paused_wakeups().await;
    }
    let _held =
        wait_if_turn_start_held(session.thread_id, TurnStartHoldPoint::InputBeforeInstall).await;
    let reservation = TurnReservation {
        turn_state,
        mail_start_options: TurnStartOptions::default(),
        return_input_if_lost: true,
    };
    let root_turn_id = turn_context.root_turn_id();
    let submission = match session
        .start_task(turn_context, task_input, RegularTask::new(), reservation)
        .await
    {
        TaskStartOutcome::Started => {
            assignment_guard.started();
            TurnInputSubmission::Started {
                turn_id: submission_id.to_string(),
                root_turn_id,
            }
        }
        TaskStartOutcome::Rejected(error) => TurnInputSubmission::NotSubmitted {
            reason: not_submitted_reason(&error),
        },
        TaskStartOutcome::Lost(task_input) => {
            *input = ExplicitInput::Prepared {
                items: task_input,
                additional_context,
            };
            return Ok(ReservedStart::Lost(assignment_guard));
        }
        // A reservation that asks for its input back is never aborted this way.
        TaskStartOutcome::Aborted => TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        },
    };
    Ok(ReservedStart::Submitted(submission))
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "the previous turn check and idle reservation must be atomic"
)]
async fn start_if_idle(
    session: &Arc<Session>,
    request: WithTurnExtensionData<TurnInputRequest>,
    submission_id: String,
    kind: TurnStartKind,
    expected_previous_turn_id: Option<String>,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    let WithTurnExtensionData {
        mut request,
        mut turn_extension_init,
    } = request;
    // Goals and queued messages supply a private one-shot attachment. Consume it
    // without replacing the host's persistent turn defaults.
    let idle_admission = turn_extension_init
        .as_ref()
        .and_then(codex_extension_api::ExtensionDataInit::get::<DaybreakTurnAdmission>);
    if idle_admission.is_some() {
        turn_extension_init = None;
    }
    let input_metadata = user_input_metadata(&mut request, realtime_admission);
    let TurnInputRequest {
        mut input,
        thread_settings,
        start,
        additional_context,
        responsesapi_client_metadata,
        ..
    } = request;
    let recovering = kind == TurnStartKind::Recovery && expected_previous_turn_id.is_none();
    if expected_previous_turn_id.is_none()
        && session.input_queue.has_trigger_turn_mailbox_items().await
    {
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        });
    }
    // Preserve current-Plan rejection before reservation and settings errors.
    // The commit-time decision also checks the proposed mode.
    if kind == TurnStartKind::Automatic
        && !kind.permits_mode(session.collaboration_mode().await.mode)
    {
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        });
    }

    let _admission = session.services.extensions.admit_turn_start();
    // A one-shot review delegate completes its already-running parent's work.
    // Its explicit input carries parent lineage; automatic starts do not qualify.
    if _admission.is_none()
        && !(kind == TurnStartKind::User
            && start.parent_turn_id.is_some()
            && matches!(
                session
                    .state
                    .lock()
                    .await
                    .session_configuration
                    .session_source,
                SessionSource::SubAgent(SubAgentSource::Review)
            ))
    {
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ServerDraining,
        });
    }

    let turn_state = {
        let mut active_turn = session.active_turn.lock().await;
        if let Some(expected) = expected_previous_turn_id {
            let state = session.state.lock().await;
            // A registered successor already owns this work, even if it is still running.
            // An unregistered reservation can still fail to start and must be retried.
            if state.last_started_turn_id.as_ref() != Some(&expected)
                && (state.last_started_turn_id.is_some() || active_turn.is_none())
            {
                return Ok(TurnInputSubmission::NotSubmitted {
                    reason: NotSubmittedReason::Superseded,
                });
            }
        }
        if active_turn.is_some() {
            return Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::NotIdle,
            });
        }
        // Idle observers can retry a failed turn. Check before reserving so a permanent
        // stop cannot create a loop of new turns that never reach the provider.
        if kind != TurnStartKind::User {
            session.check_rollout_budget()?;
        }
        let active_turn = active_turn.insert(ActiveTurn {
            reserved_turn_id: Some(submission_id.clone()),
            ..ActiveTurn::default()
        });
        Arc::clone(&active_turn.turn_state)
    };
    // Every exit before the task is installed gives back the assignment this turn binds.
    let mut assignment_guard = session.guard_unstarted_turn_assignment(&submission_id);

    if session.input_queue.has_trigger_turn_mailbox_items().await {
        session.clear_taskless_turn(&turn_state).await;
        session.maybe_start_turn_for_pending_work().await;
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        });
    }

    let mut settings = match PreparedTurnInputSettings::prepare(
        session,
        WithTurnExtensionData {
            request: thread_settings,
            turn_extension_init,
        },
        start,
    )
    .await
    {
        Ok(settings) => settings,
        Err(error) => {
            session.clear_taskless_turn(&turn_state).await;
            return Err(error);
        }
    };
    settings.idle_admission = idle_admission
        .map(Arc::unwrap_or_clone)
        .filter(|admission| {
            matches!(
                (kind, admission),
                (TurnStartKind::Automatic, DaybreakTurnAdmission::Goal(_))
                    | (TurnStartKind::User, DaybreakTurnAdmission::Queue(_))
            )
        });
    let turn_context = match settings
        .apply_started(session, submission_id.clone(), kind)
        .await
    {
        Ok(Some(turn_context)) => turn_context,
        Ok(None) => {
            session.clear_taskless_turn(&turn_state).await;
            return Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::PlanMode,
            });
        }
        Err(error) => {
            session.clear_taskless_turn(&turn_state).await;
            return Err(error);
        }
    };
    assignment_guard.record_turn_context(&turn_context);
    let allow_new_generation = kind != TurnStartKind::Automatic
        || !matches!(
            &input,
            SubmittedTurnInput::InterAgentCommunication(communication)
                if super::wake_reports::coordinator_report_id_of(communication).is_some()
        );
    let _held =
        wait_if_turn_start_held(session.thread_id, TurnStartHoldPoint::InputBeforeBind).await;
    match session
        .bind_in_reservation(&turn_state, || {
            session.bind_wake_assignment(&turn_context, allow_new_generation)
        })
        .await
    {
        Some(Ok(())) => {}
        Some(Err(error)) => {
            session.clear_taskless_turn(&turn_state).await;
            return Err(error);
        }
        // Replaced or interrupted before it bound anything. The caller keeps its input.
        None => {
            return Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::NotIdle,
            });
        }
    }
    if let Err(error) = session.register_root_turn_lifecycle(turn_context.as_ref()) {
        tracing::warn!(%error, "root turn admission rejected by lifecycle coordinator");
        session.clear_taskless_turn(&turn_state).await;
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: not_submitted_reason(&error),
        });
    }
    // Only recovery reuses a turn ID. ContinueIfIdle starts a fresh chain.
    if recovering {
        turn_context.turn_metadata_state.sampling.mark_unknown();
    }
    turn_context
        .turn_metadata_state
        .apply_start_responsesapi_client_metadata(responsesapi_client_metadata);

    let mut additional_context = additional_context.map(SubmittedAdditionalContext);
    let mut task_input = Vec::new();
    let sender_messages = capture_sender_user_messages(session, &mut input).await;
    match kind {
        TurnStartKind::User => {
            session.clear_connector_selection().await;
            session.resume_paused_wakeups().await;
            task_input.push(
                pending_turn_input(
                    session,
                    input,
                    sender_messages.as_ref(),
                    &turn_context.sub_id,
                    input_metadata,
                )
                .await,
            );
        }
        TurnStartKind::Automatic | TurnStartKind::Recovery => {
            // Empty automatic user input resumes sampling without a new message.
            if !matches!(&input, SubmittedTurnInput::UserInput { .. }) {
                // Automatic turns drain their queued input before sampling. Keep the
                // context and the input it describes together for the first request.
                session
                    .input_queue
                    .extend_pending_input_for_turn_state(
                        turn_state.as_ref(),
                        vec![InputQueueEntry {
                            input: pending_turn_input(
                                session,
                                input,
                                sender_messages.as_ref(),
                                &turn_context.sub_id,
                                input_metadata,
                            )
                            .await,
                            additional_context: additional_context.take(),
                            mailbox_injections: Vec::new(),
                        }],
                    )
                    .await;
            }
        }
    }
    if let Some(context) = additional_context {
        turn_context.extension_data.insert(context);
    }
    let _held =
        wait_if_turn_start_held(session.thread_id, TurnStartHoldPoint::InputBeforeInstall).await;
    let reservation = TurnReservation {
        turn_state,
        mail_start_options: TurnStartOptions::default(),
        return_input_if_lost: false,
    };
    let root_turn_id = turn_context.root_turn_id();
    let outcome = session
        .start_task(turn_context, task_input, RegularTask::new(), reservation)
        .await;
    if matches!(outcome, TaskStartOutcome::Started) {
        assignment_guard.started();
    }
    started_submission(outcome, submission_id, root_turn_id)
}

async fn steer(
    session: &Arc<Session>,
    dispatch_span: &tracing::Span,
    request: WithTurnExtensionData<TurnInputRequest>,
    expected_turn_id: String,
    submission_id: String,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    let WithTurnExtensionData {
        mut request,
        turn_extension_init,
    } = request;
    let input_metadata = user_input_metadata(&mut request, realtime_admission);
    let TurnInputRequest {
        input,
        thread_settings,
        start,
        additional_context,
        responsesapi_client_metadata,
        ..
    } = request;
    if !matches!(&input, SubmittedTurnInput::UserInput { .. }) {
        return Err(CodexErr::InvalidRequest(
            "only user input can steer a turn".to_string(),
        ));
    }
    let settings = PreparedTurnInputSettings::prepare(
        session,
        WithTurnExtensionData {
            request: thread_settings,
            turn_extension_init,
        },
        start,
    )
    .await?;
    let mut input = ExplicitInput::Submitted {
        input: Box::new(input),
        sender_messages: None,
        additional_context,
    };
    match session
        .steer_input(
            dispatch_span,
            &mut input,
            Some(expected_turn_id.as_str()),
            settings.required_active_final_output_json_schema(),
            responsesapi_client_metadata,
            input_metadata,
        )
        .await
    {
        Ok((turn_id, root_turn_id)) => {
            settings.apply_steered(session, submission_id).await?;
            Ok(TurnInputSubmission::Steered {
                turn_id,
                root_turn_id,
            })
        }
        Err(reason) => Ok(TurnInputSubmission::NotSubmitted { reason }),
    }
}

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "deliver context atomically to its originating turn"
    )]
    pub(crate) async fn inject_untrusted_context_for_turn(
        &self,
        turn_id: &str,
        key: &str,
        value: String,
    ) {
        let active = self.active_turn.lock().await;
        let Some(turn) = active.as_ref().filter(|turn| turn.finishing.is_none()) else {
            return;
        };
        let Some(task) = turn
            .task
            .as_ref()
            .filter(|task| task.turn_context.sub_id == turn_id)
        else {
            return;
        };
        let section = AdditionalContextState::new(
            &BTreeMap::from([(
                key.to_owned(),
                AdditionalContextEntry::new(value, AdditionalContextKind::Untrusted),
            )]),
            self.enabled(Feature::UntrustedAsToolOutput),
            &task.turn_context.session_telemetry,
            &self.context_ids,
        )
        .extending();
        // Tool-produced context belongs after tool results and before the next prompt.
        task.turn_context
            .extension_data
            .get_or_init(super::turn_recording::PendingToolContext::default)
            .lock()
            .await
            .push(section);
    }

    /// Called under the active-turn lock when registering a task (or a realtime transcript turn).
    pub(crate) async fn record_started_turn(
        &self,
        turn_id: &str,
        attribution: Option<codex_history::TurnAttribution>,
    ) {
        let mut state = self.state.lock().await;
        state.last_started_turn_id = Some(turn_id.to_owned());
        if let Some(attribution) = attribution {
            state.pending_recorded_mail_sequence = 0;
            state.turn_attribution = Some(attribution);
        }
    }

    /// Injected mail recorded after the last sampled request still needs a wake. A turn that
    /// already sampled it clears the marker.
    pub(crate) async fn has_unsampled_recorded_mail(&self) -> bool {
        let mut state = self.state.lock().await;
        if state.pending_recorded_mail_sequence == 0 {
            return false;
        }
        if state.pending_recorded_mail_sequence
            <= crate::context_manager::sampled_through(state.history.annotated_items())
        {
            state.pending_recorded_mail_sequence = 0;
            return false;
        }
        true
    }
    /// Start options non-triggered wakes (queue-only mail, recorded mail, and owned completions)
    /// inherit from the previous turn.
    ///
    /// Callers read this while holding a taskless reservation; if another turn replaces that
    /// reservation before this wake installs its task, this wake aborts without starting.
    pub(crate) async fn previous_turn_start_options(&self) -> TurnStartOptions {
        self.state
            .lock()
            .await
            .turn_attribution
            .as_ref()
            .map(codex_history::TurnAttribution::start_options)
            .unwrap_or_default()
    }

    async fn agent_message_wake_options(&self) -> TurnStartOptions {
        let state = self.state.lock().await;
        let mut options = state
            .turn_attribution
            .as_ref()
            .map(codex_history::TurnAttribution::start_options)
            .unwrap_or_default();
        options.cyber_access_program = state
            .reference_context_item()
            .and_then(|context| context.cyber_access_program);
        options
    }

    /// Revalidates a reserved wake and selects its settings before any mail is consumed.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "capture wake settings and cancel rejected reservations under the admission lock"
    )]
    pub(crate) async fn pending_work_turn_configuration(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) -> Option<SessionConfiguration> {
        // Discovery can outlive an interrupt or a settings update. Keep cancellation
        // atomic with admission so newly arriving mail can retry a rejected wake.
        let mut active = self.active_turn.lock().await;
        if active
            .as_ref()
            .is_none_or(|turn| !Arc::ptr_eq(&turn.turn_state, turn_state))
        {
            return None;
        }
        let has_trigger_turn = self.input_queue.has_trigger_turn_mailbox_items().await;
        let state = self.state.lock().await;
        let configuration = &state.session_configuration;
        if (self.enabled(Feature::WakeOnAgentMessages)
            && !has_trigger_turn
            && !self.has_outstanding_durable_sleep()
            && !TurnStartKind::Automatic
                .permits_mode(configuration.step_settings.collaboration_mode.mode))
            || configuration
                .step_settings
                .validate(&configuration.step_settings_constraints(&configuration.environments))
                .is_err()
        {
            *active = None;
            return None;
        }
        Some(configuration.clone())
    }

    pub(crate) async fn should_wake_on_agent_messages(&self) -> bool {
        self.input_queue.has_pending_mailbox_items().await
            && self.agent_message_wakes_enabled().await
    }

    /// Whether agent messages may wake this idle root, whether they wait in the mailbox or were
    /// recorded straight into history.
    pub(crate) async fn agent_message_wakes_enabled(&self) -> bool {
        if !self.features.enabled(Feature::WakeOnAgentMessages) || self.is_interrupted() {
            return false;
        }

        let state = self.state.lock().await;
        let config = &state.session_configuration;
        !config.session_source.is_non_root_agent()
            && TurnStartKind::Automatic.permits_mode(config.step_settings.collaboration_mode.mode)
    }

    /// Runs `bind` only while `turn_state` still holds the active-turn slot without a task, and
    /// returns `None` when it no longer does.
    ///
    /// Binding is synchronous, so the ownership check and the bind happen under one hold of the
    /// active-turn lock. Input that replaces a reservation hands that reservation's binding over
    /// under the same lock, so a reserving start either binds before it is replaced, and the
    /// replacing turn takes the binding over, or finds it was replaced and binds nothing.
    pub(crate) async fn bind_in_reservation<T>(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
        bind: impl FnOnce() -> T,
    ) -> Option<T> {
        let active_turn = self.active_turn.lock().await;
        let owns_reservation = active_turn
            .as_ref()
            .is_some_and(|turn| turn.task.is_none() && Arc::ptr_eq(&turn.turn_state, turn_state));
        let bound = owns_reservation.then(bind);
        drop(active_turn);
        bound
    }

    pub(crate) async fn clear_taskless_turn(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) -> bool {
        let mut active_turn_guard = self.active_turn.lock().await;
        if let Some(active_turn) = active_turn_guard.as_ref()
            && active_turn.task.is_none()
            && Arc::ptr_eq(&active_turn.turn_state, turn_state)
        {
            *active_turn_guard = None;
            true
        } else {
            false
        }
    }

    /// Inject additional user input or a standalone tool output into the active turn.
    ///
    /// Returns the active turn id when accepted.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    async fn steer_input(
        &self,
        dispatch_span: &tracing::Span,
        input: &mut ExplicitInput,
        expected_turn_id: Option<&str>,
        required_final_output_json_schema: Option<&Value>,
        responsesapi_client_metadata: ResponsesApiClientMetadataUpdate,
        input_metadata: UserInputMetadata,
    ) -> Result<(String, String), NotSubmittedReason> {
        let mut active = loop {
            let active = self.active_turn.lock().await;
            let Some(interrupt) = active
                .as_ref()
                .and_then(|turn| turn.sampling_interrupt.as_ref())
                .filter(|interrupt| interrupt.is_requested())
            else {
                break active;
            };
            if expected_turn_id.is_some() {
                return Err(NotSubmittedReason::NoActiveTurn);
            }
            // Start-or-steer can open a new turn once the old terminal event is published.
            let finished = interrupt.finished.clone();
            drop(active);
            tokio::select! {
                () = finished.cancelled() => {}
                () = self.services.local_agent_runtime.shutdown.cancelled() => return Err(NotSubmittedReason::ServerDraining),
            }
        };
        let Some(active_turn) = active.as_mut() else {
            return Err(NotSubmittedReason::NoActiveTurn);
        };

        let Some(active_task) = active_turn.task.as_ref() else {
            return Err(NotSubmittedReason::NoActiveTurn);
        };
        let active_turn_id = &active_task.turn_context.sub_id;

        if let Some(expected_turn_id) = expected_turn_id
            && expected_turn_id != active_turn_id
        {
            return Err(NotSubmittedReason::ExpectedTurnMismatch {
                expected: expected_turn_id.to_string(),
                actual: active_turn_id.clone(),
            });
        }

        match active_task.kind {
            crate::state::TaskKind::Regular => {}
            crate::state::TaskKind::Review => {
                return Err(NotSubmittedReason::ActiveTurnNotSteerable {
                    turn_kind: NonSteerableTurnKind::Review,
                });
            }
            crate::state::TaskKind::Compact => {
                return Err(NotSubmittedReason::ActiveTurnNotSteerable {
                    turn_kind: NonSteerableTurnKind::Compact,
                });
            }
        }
        if !active_task.task.reads_pending_input() {
            return Err(NotSubmittedReason::NoActiveTurn);
        }

        let is_empty = match &*input {
            ExplicitInput::Submitted { input, .. } => matches!(
                input.as_ref(),
                SubmittedTurnInput::UserInput { content, .. } if content.is_empty()
            ),
            ExplicitInput::Prepared { items, .. } => !items.iter().any(|item| {
                matches!(
                    item,
                    TurnInput::UserInput { .. } | TurnInput::FunctionCallOutput { .. }
                )
            }),
        };
        if is_empty {
            return Err(NotSubmittedReason::EmptyInput);
        }
        // Compare JSON values directly instead of serialized schema text.
        // Value equality ignores object key order while preserving array and
        // scalar distinctions; broader JSON Schema equivalence is out of scope.
        if let Some(required_schema) = required_final_output_json_schema
            && active_task.turn_context.final_output_json_schema.as_ref() != Some(required_schema)
        {
            return Err(NotSubmittedReason::ActiveTurnOutputSchemaMismatch);
        }
        active_task
            .turn_context
            .turn_metadata_state
            .update_responsesapi_client_metadata(responsesapi_client_metadata);

        let (mut pending_input, additional_context, is_user_input) = match input {
            ExplicitInput::Submitted {
                input,
                sender_messages,
                additional_context,
            } => {
                let is_user_input = matches!(input.as_ref(), SubmittedTurnInput::UserInput { .. });
                let input = match input.as_mut() {
                    SubmittedTurnInput::UserInput { content, client_id } => TurnInput::UserInput {
                        content: std::mem::take(content),
                        client_id: client_id.clone(),
                        metadata: super::UserInputMetadata {
                            acceptance_order: Some(self.reserve_user_input_order().await),
                            ..input_metadata
                        },
                    },
                    input => {
                        pending_turn_input(
                            self,
                            input.clone(),
                            sender_messages.as_ref(),
                            active_turn_id,
                            input_metadata,
                        )
                        .await
                    }
                };
                (vec![input], additional_context.take(), is_user_input)
            }
            // Its acceptance order and telemetry were taken when it first started.
            ExplicitInput::Prepared {
                items,
                additional_context,
            } => {
                let items = std::mem::take(items);
                let is_user_input = items
                    .iter()
                    .any(|item| matches!(item, TurnInput::UserInput { .. }));
                (items, additional_context.take(), is_user_input)
            }
        };
        for input in &mut pending_input {
            if let TurnInput::FunctionCallOutput { is_steer, .. } = input {
                *is_steer = true;
            }
        }
        rebind_receiver_turn_id(&mut pending_input, active_turn_id);
        self.bind_realtime_handoffs_to_turn(&pending_input, active_turn_id)
            .await;
        // A user message clears an Esc pause before the turn drains its held results.
        let resumed_wakeups = is_user_input && self.input_queue.resume_wakeups();
        let user_steer = pending_input.iter().any(|input| {
            matches!(input, TurnInput::UserInput { metadata, .. } if metadata.origin.is_user())
        });
        {
            // Keep the steer and its delivery hold in the same batch.
            let mut state = active_turn.turn_state.lock().await;
            self.input_queue.enqueue_and_notify(
                &mut state,
                entries_with_context(pending_input, additional_context),
            );
            if user_steer {
                state.pending_input.queued_steer = Some(
                    self.services
                        .elicitations
                        .on_user_steer(&active_task.turn_context.retained_prompts),
                );
            }
        }
        if let Some(link) = active_task.span_link.clone() {
            link.add_to(dispatch_span);
        }
        let active_turn_id = active_turn_id.clone();
        let root_turn_id = active_task.turn_context.root_turn_id();
        drop(active);
        if resumed_wakeups {
            self.emit_agent_wakeups_updated().await;
        }
        Ok((active_turn_id, root_turn_id))
    }
}

/// Updates `SenderUserMessages.receiver_turn_id` on prepared function-call outputs when retried
/// input is accepted by a different turn, so rollback of that turn drops the sender evidence.
fn rebind_receiver_turn_id(items: &mut [TurnInput], turn_id: &str) {
    for input in items {
        if let TurnInput::FunctionCallOutput { item, .. } = input
            && let Some(messages) = item
                .metadata
                .as_mut()
                .and_then(|metadata| metadata.sender_user_messages.as_deref_mut())
        {
            messages.receiver_turn_id = turn_id.to_owned();
            messages.bound();
        }
    }
}

/// Queues `items` with the submitted context attached to the input it was submitted with.
fn entries_with_context(
    items: Vec<TurnInput>,
    additional_context: Option<BTreeMap<String, AdditionalContextEntry>>,
) -> Vec<InputQueueEntry> {
    let mut entries: Vec<InputQueueEntry> = items.into_iter().map(InputQueueEntry::from).collect();
    if let Some(entry) = entries.last_mut() {
        entry.additional_context = additional_context.map(SubmittedAdditionalContext);
    }
    entries
}

async fn capture_sender_user_messages(
    session: &Session,
    input: &mut SubmittedTurnInput,
) -> Option<GuardianSenderMessages> {
    let (SubmittedTurnInput::ResponseItem(item)
    | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. })) = input
    else {
        return None;
    };
    if !matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. }) {
        return None;
    }
    session.assign_missing_response_item_id(item);
    session
        .services
        .local_agent_runtime
        .capture_sender_user_messages(item, session.thread_id)
        .await
}

async fn pending_turn_input(
    session: &Session,
    input: SubmittedTurnInput,
    sender_messages: Option<&GuardianSenderMessages>,
    turn_id: &str,
    input_metadata: UserInputMetadata,
) -> TurnInput {
    let (retain, kind) = match &input {
        SubmittedTurnInput::AnnotatedResponseItem(input) => {
            (input.annotations.retain, input.annotations.kind)
        }
        _ => (false, None),
    };
    match input {
        SubmittedTurnInput::UserInput { content, client_id } => TurnInput::UserInput {
            content,
            client_id,
            metadata: super::UserInputMetadata {
                acceptance_order: Some(session.reserve_user_input_order().await),
                ..input_metadata
            },
        },
        SubmittedTurnInput::ResponseItem(item)
        | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. })
            if matches!(
                &item,
                ResponseItem::FunctionCallOutput { call_id: None, .. }
            ) =>
        {
            let mut metadata = if let Some(fragment) = sender_messages {
                let config = session.get_config().await;
                let text = if let Some(budget) = &config.guardian_sync_elastic_budget {
                    fragment.render_elastic(budget)
                } else {
                    const FIXED_SENDER_CONTEXT_BYTES: usize = 3_600;
                    let text = fragment.render().into_text().unwrap_or_default();
                    if text.len() <= FIXED_SENDER_CONTEXT_BYTES {
                        text
                    } else {
                        "Host: Sender context exceeds the evidence budget. Do not infer permission from missing evidence.\n".to_owned()
                    }
                };
                let mut messages = SenderUserMessages {
                    receiver_turn_id: turn_id.to_owned(),
                    receiver_message_id: fragment.delivery.clone(),
                    text,
                };
                messages.bound();
                Some(CodexHarnessMetadata {
                    user_input_order: Some(session.reserve_user_input_order().await),
                    sender_user_messages: Some(Box::new(messages)),
                    ..Default::default()
                })
            } else {
                None
            };
            if retain
                && session.enabled(Feature::RetainClientToolOutputs)
                && matches!(item, ResponseItem::FunctionCallOutput { name: Some(_), .. })
            {
                metadata.get_or_insert_default().retain_across_windows = Some(true);
            }
            TurnInput::FunctionCallOutput {
                item: ResponseItemEnvelope { item, metadata },
                kind,
                is_steer: false,
            }
        }
        SubmittedTurnInput::ResponseItem(item)
        | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. }) => {
            TurnInput::ResponseItem(item.into())
        }
        SubmittedTurnInput::InterAgentCommunication(communication) => {
            TurnInput::InterAgentCommunication(communication.into())
        }
    }
}
