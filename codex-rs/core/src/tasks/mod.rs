mod admission;
mod compact;
mod failed_start;
mod lifecycle;
mod owned_completion;
mod recorded_report_wake;
mod regular;
mod review;
mod turn_start_hold;
mod user_shell;
mod worker;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_diagnostics::Gauge;
use codex_extension_api::ThreadIdleCause;
use futures::future::BoxFuture;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::Span;
use tracing::field;
use tracing::info;
use tracing::info_span;
use tracing::trace;
use tracing::warn;

use crate::agent::control::WorkAdmissionError;
use crate::agent::helper_daybreak::turn::DaybreakTurnAdmission;
use crate::codex_thread::BackgroundTerminalInfo;
use crate::codex_thread::PendingCompletionInfo;
use crate::config::Config;
use crate::context::ContextualUserFragment;
use crate::hook_runtime::run_turn_interrupt_hooks;
use crate::session::InputQueueEntry;
use crate::session::SamplingInterrupt;
use crate::session::TurnInput;
use crate::session::multi_agents::ChildReportMode;
use crate::session::session::Session;
use crate::session::turn_context::NewTurnContextOptions;
use crate::session::turn_context::TurnContext;
use crate::session::turn_recording::Recording;
use crate::session::turn_recording::record_delivered_additional_context;
use crate::session::turn_recording::run_hooks_and_record_input_entries;
use crate::state::ActiveTurn;
use crate::state::RunningTask;
use crate::state::TaskKind;
use crate::state::TurnState;
use crate::turn_diff_tracker::TurnDiffTracker;
use crate::turn_milestones::TurnMilestoneWatches;
use codex_analytics::IncompleteReason;
use codex_analytics::TurnProfileFact;
use codex_analytics::TurnTokenUsageFact;
use codex_context_fragments::RenderedFragment;
use codex_otel::SessionTelemetry;
use codex_otel::TURN_E2E_DURATION_METRIC;
use codex_otel::TURN_MEMORY_METRIC;
use codex_otel::TURN_NETWORK_PROXY_METRIC;
use codex_otel::TURN_TOOL_CALL_METRIC;
use codex_otel::TURN_UNIFIED_EXEC_RUNNING_PROCESSES_METRIC;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnDiffEvent;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::turn_input::ResponsesApiClientMetadataUpdate;
use codex_protocol::turn_input::TurnStartOptions;
use codex_thread_store::PersistContext;
use owned_completion::PendingWorkCause;

use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
pub(crate) use compact::CompactTask;
pub(crate) use recorded_report_wake::RecordedReportWakeResult;
pub(crate) use regular::RegularTask;
pub(crate) use review::ReviewTask;
pub use turn_start_hold::TurnStartHold;
pub use turn_start_hold::TurnStartHoldPoint;
pub(crate) use turn_start_hold::hold_next_turn_start;
pub(crate) use turn_start_hold::wait_if_held as wait_if_turn_start_held;
pub(crate) use user_shell::UserShellCommandMode;
pub(crate) use user_shell::UserShellCommandTask;
pub(crate) use user_shell::execute_user_shell_command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingWorkStartResult {
    Started,
    AlreadyActive,
    Deferred,
    Stale,
}

/// The active-turn slot a caller reserved for `start_task`, with the start options of any mail
/// the caller already moved into it, so a start that does not run can requeue that mail as taken.
pub(crate) struct TurnReservation {
    pub(crate) turn_state: Arc<Mutex<TurnState>>,
    pub(crate) mail_start_options: TurnStartOptions,
    /// The caller has not yet told anyone this turn's id, so a start that loses the slot returns
    /// its input instead of ending the turn with `TurnAborted`.
    pub(crate) return_input_if_lost: bool,
}

/// What `start_task` did with a task.
#[derive(Debug)]
pub(crate) enum TaskStartOutcome {
    /// The task is installed in the caller's reservation.
    Started,
    /// Root-turn admission refused the task. The reservation is released and its mail requeued.
    Rejected(WorkAdmissionError),
    /// The reservation was released or replaced, or shutdown closed admission, before the task
    /// was installed. The turn ended with `TurnAborted` and its mail is requeued.
    Aborted,
    /// As `Aborted`, for a reservation that asked for its input back: no `TurnAborted` was sent,
    /// and the caller gets the input to deliver elsewhere.
    Lost(Vec<TurnInput>),
}

pub(crate) const GRACEFULL_INTERRUPTION_TIMEOUT_MS: u64 = 100;

pub(super) enum TaskCancellation {
    Aborted(TurnAbortReason),
    Failed,
}
const TASK_COMPACT_METRIC: &str = "codex.task.compact";
static ACTIVE_TURNS: Gauge = Gauge::new("core.turns.active");

pub(crate) type SessionTaskResult = CodexResult<Option<regular::RegularTaskOutput>>;

/// Whether task completion should publish an interrupted turn.
pub(crate) fn ends_turn_as_interrupted(error: &CodexErr) -> bool {
    matches!(error.details(), CodexErrorDetails::TurnAborted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptedTurnHistoryMarker {
    Disabled,
    ContextualUser,
    Developer,
}

impl InterruptedTurnHistoryMarker {
    pub(crate) fn from_config_and_version(
        config: &Config,
        multi_agent_version: MultiAgentVersion,
    ) -> Self {
        if !config.agent_interrupt_message_enabled {
            return Self::Disabled;
        }
        if multi_agent_version.uses_v2_runtime() {
            Self::Developer
        } else {
            Self::ContextualUser
        }
    }
}

/// Shared model-visible marker used by both the real interrupt path and
/// interrupted fork snapshots.
pub(crate) fn interrupted_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
    cause: Option<&CodexErrorInfo>,
) -> Option<ResponseItem> {
    match (marker, cause.is_some_and(is_automatic_rollout_stop)) {
        (InterruptedTurnHistoryMarker::Disabled, _) => None,
        (InterruptedTurnHistoryMarker::ContextualUser, false) => {
            Some(ContextualUserFragment::into(
                crate::context::TurnAborted::new(crate::context::TurnAborted::INTERRUPTED_GUIDANCE),
            ))
        }
        (InterruptedTurnHistoryMarker::ContextualUser, true)
        | (InterruptedTurnHistoryMarker::Developer, _) => {
            let marker = crate::context::TurnAborted::new(
                crate::context::TurnAborted::INTERRUPTED_NEUTRAL_GUIDANCE,
            );
            let (_, content) = marker.render_fragment().into_parts();
            Some(RenderedFragment::new("developer", content).into())
        }
    }
}

fn is_automatic_rollout_stop(cause: &CodexErrorInfo) -> bool {
    matches!(cause, CodexErrorInfo::SessionBudgetExceeded)
}

fn emit_turn_network_proxy_metric(
    session_telemetry: &SessionTelemetry,
    network_proxy_active: bool,
    tmp_mem: (&str, &str),
) {
    let active = if network_proxy_active {
        "true"
    } else {
        "false"
    };
    session_telemetry.counter(
        TURN_NETWORK_PROXY_METRIC,
        /*inc*/ 1,
        &[("active", active), tmp_mem],
    );
}

fn emit_turn_memory_metric(
    session_telemetry: &SessionTelemetry,
    feature_enabled: bool,
    config_enabled: bool,
    has_citations: bool,
) {
    let read_allowed = feature_enabled && config_enabled;
    session_telemetry.counter(
        TURN_MEMORY_METRIC,
        /*inc*/ 1,
        &[
            ("read_allowed", bool_tag(read_allowed)),
            ("feature_enabled", bool_tag(feature_enabled)),
            ("config_use_memories", bool_tag(config_enabled)),
            ("has_citations", bool_tag(has_citations)),
        ],
    );
}

pub(crate) fn emit_compact_metric(
    session_telemetry: &SessionTelemetry,
    compact_type: &'static str,
    manual: bool,
) {
    session_telemetry.counter(
        TASK_COMPACT_METRIC,
        /*inc*/ 1,
        &[("type", compact_type), ("manual", bool_tag(manual))],
    );
}

fn bool_tag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// A task runs once. The session publishes its start and owns terminal cleanup.
pub(crate) trait SessionTask: Send + Sync + 'static {
    /// Describes the type of work the task performs so the session can
    /// surface it in telemetry and UI.
    fn kind(&self) -> TaskKind;

    /// Returns the tracing name for a spawned task span.
    fn span_name(&self) -> &'static str;

    /// Returns whether the task reads the mail queued in its turn's pending input.
    ///
    /// In wake mode, a task that does not read it returns it to the mailbox when it finishes, so
    /// a wake turn delivers it. Model turns read it; compaction, review and shell commands do not.
    fn reads_pending_input(&self) -> bool {
        self.kind() == TaskKind::Regular
    }
    /// Sets up task-specific bookkeeping once execution capacity is available.
    fn on_admitted(&self, _ctx: &TurnContext) {}

    /// Executes the task until completion or cancellation.
    ///
    /// Implementations typically stream protocol events using `session` and
    /// `ctx`, returning the sampling state for a regular turn when finished. The
    /// provided `cancellation_token` is cancelled when the session requests an
    /// abort; implementers should watch for it and terminate quickly once it
    /// fires. Returning [`Some`] lets finalization continue sampling
    /// if this regular turn accepted more input. Returning
    /// [`CodexErr::TurnAborted`] completes the task through the aborted-turn
    /// lifecycle instead.
    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> impl std::future::Future<Output = SessionTaskResult> + Send;

    /// Gives the task a chance to perform cleanup after an abort.
    ///
    /// The default implementation is a no-op; override this if additional
    /// teardown or notifications are required once
    /// [`Session::abort_all_tasks`] cancels the task.
    fn abort(
        &self,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let _ = (session, ctx);
        }
    }
}

pub(crate) trait AnySessionTask: Send + Sync + 'static {
    fn kind(&self) -> TaskKind;

    fn span_name(&self) -> &'static str;

    fn reads_pending_input(&self) -> bool;
    fn on_admitted(&self, ctx: &TurnContext);

    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult>;

    fn abort<'a>(&'a self, session: Arc<Session>, ctx: Arc<TurnContext>) -> BoxFuture<'a, ()>;
}

impl<T> AnySessionTask for T
where
    T: SessionTask,
{
    fn kind(&self) -> TaskKind {
        SessionTask::kind(self)
    }

    fn span_name(&self) -> &'static str {
        SessionTask::span_name(self)
    }

    fn reads_pending_input(&self) -> bool {
        SessionTask::reads_pending_input(self)
    }
    fn on_admitted(&self, ctx: &TurnContext) {
        SessionTask::on_admitted(self, ctx);
    }

    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult> {
        Box::pin(SessionTask::run(
            self,
            session,
            ctx,
            input,
            cancellation_token,
        ))
    }

    fn abort<'a>(&'a self, session: Arc<Session>, ctx: Arc<TurnContext>) -> BoxFuture<'a, ()> {
        Box::pin(SessionTask::abort(self, session, ctx))
    }
}

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "check shutdown admission under the active-turn reservation lock"
    )]
    pub async fn spawn_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) {
        if self
            .admit_root_task_or_emit_error(&turn_context)
            .await
            .is_err()
        {
            return;
        }
        let turn_state = loop {
            self.abort_all_tasks(TurnAbortReason::Replaced).await;
            let mut active = self.active_turn.lock().await;
            if self.is_shutting_down().await {
                drop(active);
                self.abandon_root_turn_lifecycle(&turn_context.sub_id);
                return;
            }
            // A reservation that has not installed its task yet aborts its own start.
            if active.as_ref().is_none_or(|turn| turn.task.is_none()) {
                break Arc::clone(&active.insert(ActiveTurn::default()).turn_state);
            }
        };
        self.clear_connector_selection().await;
        self.start_task(
            turn_context,
            input,
            task,
            TurnReservation {
                turn_state,
                mail_start_options: TurnStartOptions::default(),
                return_input_if_lost: false,
            },
        )
        .await;
    }

    /// Installs `task` in the caller's reserved active-turn slot. The task runs only while that
    /// reservation still holds the slot; a start that does not run releases what it holds.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "register the turn and its pending input atomically with the suspension fence"
    )]
    pub(crate) async fn start_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
        reservation: TurnReservation,
    ) -> TaskStartOutcome {
        reservation.turn_state.lock().await.mail_start_options =
            reservation.mail_start_options.clone();
        // Context construction can outlive the reservation. Avoid applying its plugin
        // selection to a replacement turn; setup can yield, so registration checks again.
        let owns_reservation = self.active_turn.lock().await.as_ref().is_some_and(|turn| {
            turn.task.is_none() && Arc::ptr_eq(&turn.turn_state, &reservation.turn_state)
        });
        if !owns_reservation {
            return self
                .abort_unstarted_task(&turn_context, &reservation, input)
                .await;
        }
        if let Err(error) = self.admit_root_task_or_emit_error(&turn_context).await {
            // Leaving the reservation taskless would make later input wait for a turn that never
            // runs. Another caller's reservation is left alone.
            self.clear_taskless_turn(&reservation.turn_state).await;
            self.requeue_reserved_mail(&reservation).await;
            self.abandon_root_turn_lifecycle(&turn_context.sub_id);
            return TaskStartOutcome::Rejected(error);
        }
        self.end_cloud_plugin_prewarm_idle();
        self.activate_plugin_selection(&turn_context).await;
        let task: Arc<dyn AnySessionTask> = Arc::new(task);
        let task_kind = task.kind();
        let span_name = task.span_name();
        crate::turn_timing::review_execution::observe_pending_review_execution(
            self,
            &turn_context.turn_timing_state,
        )
        .await;
        let started_at = Instant::now();
        let turn_started_at_unix_ms = turn_context
            .turn_timing_state
            .mark_turn_started(started_at)
            .await;
        self.capture_persistent_clock_start(&turn_context);
        turn_context
            .turn_metadata_state
            .set_turn_started_at_unix_ms(turn_started_at_unix_ms);
        let token_usage_at_turn_start = self.total_token_usage().await.unwrap_or_default();

        let cancellation_token = CancellationToken::new();
        let done = Arc::new(Notify::new());

        // Skip blocking on execution admission if setup already lost the reservation or closed
        // turn starts.
        if !self
            .retain_reservation_for_start(&reservation.turn_state)
            .await
        {
            return self
                .abort_unstarted_task(&turn_context, &reservation, input)
                .await;
        }

        let is_explicit_maintenance = turn_context
            .extension_data
            .get::<crate::session::explicit_maintenance::ExplicitMaintenanceTurn>()
            .is_some();
        let host_admission = self.host_turn_admission();
        let agent_execution_guard = if host_admission.is_none() && !is_explicit_maintenance {
            self.services
                .agent_control
                .admit_turn(
                    turn_context.multi_agent_version,
                    &turn_context.session_source,
                )
                .await
        } else {
            None
        };

        if !self
            .retain_reservation_for_start(&reservation.turn_state)
            .await
        {
            // Interrupted, shutting down, or replaced by input that stopped waiting for this
            // start. Never drain mail, emit start lifecycle hooks, or install into a reservation
            // this caller does not hold.
            return self
                .abort_unstarted_task(&turn_context, &reservation, input)
                .await;
        }
        let turn_state = Arc::clone(&reservation.turn_state);
        let hosted = turn_context.config.multi_agent_v2.disable_native_tools;
        let mail_start_options = if is_explicit_maintenance {
            TurnStartOptions::default()
        } else if hosted {
            let (_, options, _) = self.input_queue.preview_deliverable_mail().await;
            if reservation.mail_start_options.parent_turn_id.is_some()
                || reservation.mail_start_options.root_turn_id.is_some()
            {
                reservation.mail_start_options.clone()
            } else {
                options
            }
        } else {
            self.input_queue
                .drain_mailbox_into_turn_state(turn_state.as_ref(), &reservation.mail_start_options)
                .await
        };
        // The delivering turn reports the mail's requester lineage: the drain derived these
        // ids from the triggering mails' start options. A wake turn already set them during
        // its start and wins.
        if let Some(parent_turn_id) = &mail_start_options.parent_turn_id {
            turn_context
                .turn_metadata_state
                .set_parent_turn_id(parent_turn_id.clone());
        }
        if let Some(root_turn_id) = &mail_start_options.root_turn_id {
            turn_context
                .turn_metadata_state
                .set_root_turn_id(root_turn_id.clone());
        }
        // Inherited or recovered roots, including the drain's, are applied before task start.
        // Otherwise this task owns its turn, including background work. Later mail cannot
        // change it.
        turn_context
            .turn_metadata_state
            .set_root_turn_id(turn_context.sub_id.clone());
        {
            let mut turn_state = turn_state.lock().await;
            if hosted {
                turn_state.mail_start_options = mail_start_options;
            }
            turn_state.token_usage_at_turn_start = token_usage_at_turn_start.clone();
        }
        self.emit_turn_start_lifecycle(
            turn_context.as_ref(),
            Some(&token_usage_at_turn_start),
            codex_extension_api::TurnStartPhase::BeforeTaskRegistration,
        )
        .await;

        let mut active = self.active_turn.lock().await;
        // Shutdown takes the same lock before closing admission. Keep it through installation
        // so shutdown either rejects this start or sees the installed task when it aborts tasks.
        // Release the state guard before record_started_turn reacquires it.
        let shutting_down = self.is_shutting_down().await || self.turn_starts_closed();
        let turn = active
            .as_mut()
            .filter(|turn| !shutting_down && Arc::ptr_eq(&turn.turn_state, &turn_state));
        let Some(turn) = turn else {
            drop(active);
            if shutting_down {
                self.clear_taskless_turn(&reservation.turn_state).await;
                self.emit_turn_abort_lifecycle(
                    TurnAbortReason::Interrupted,
                    turn_context.extension_data.as_ref(),
                )
                .await;
                // A turn fenced by shutdown or suspension never started; requeue its mail
                // without emitting `TurnAborted` or marking the session interrupted, so
                // graceful suspension still records pending root wakes cleanly.
                self.requeue_reserved_mail(&reservation).await;
                self.abandon_root_turn_lifecycle(&turn_context.sub_id);
                return if reservation.return_input_if_lost {
                    TaskStartOutcome::Lost(input)
                } else {
                    TaskStartOutcome::Aborted
                };
            }
            self.emit_turn_abort_lifecycle(
                TurnAbortReason::Interrupted,
                turn_context.extension_data.as_ref(),
            )
            .await;
            return self
                .abort_unstarted_task(&turn_context, &reservation, input)
                .await;
        };
        let outcome_handoff = self
            .outcome_reporting
            .as_ref()
            .filter(|reporting| {
                reporting.reporter.is_some()
                    || turn_context.multi_agent_version.uses_v2_runtime()
                        && (!turn_context.session_source.is_non_root_agent()
                            || turn_context.session_source.get_agent_path().is_some())
            })
            .map(|reporting| reporting.handoffs.token());
        debug_assert!(turn.task.is_none());
        if !hosted && !is_explicit_maintenance {
            self.input_queue
                .attach_mailbox_at_task_registration(turn)
                .await;
        }
        // Record lineage only when the task starts: settings changes can invalidate a reservation.
        crate::cyber_access_program::record_prediction_source(self, &turn_context);
        self.record_started_turn(
            &turn_context.sub_id,
            (task_kind == TaskKind::Regular).then(|| turn_context.attribution()),
        )
        .await;
        self.bind_realtime_handoffs_to_turn(&input, &turn_context.sub_id)
            .await;
        if hosted && !is_explicit_maintenance {
            // A replacement, shutdown, or cancelled start can still recover queued mail
            // until this point. Removing it and installing the task have no intervening await.
            self.input_queue
                .attach_mailbox_at_task_registration(turn)
                .await;
        }
        // Installing a task reopens input admission on this slot.
        turn.finishing = None;
        if task_kind == TaskKind::Regular
            && let Some(watches) = turn_context.extension_data.get::<TurnMilestoneWatches>()
        {
            turn_context
                .turn_timing_state
                .bind_milestone_watches(&watches);
        }
        let task_input = if host_admission.is_some() {
            turn_context.park_initial_input(input);
            Vec::new()
        } else {
            input
        };
        // Native admission is synchronous, including unrestricted turns that have no guard.
        turn.admitted = host_admission.is_none();
        self.publish_root_turn_cost(&turn_context);
        let done_clone = Arc::clone(&done);
        let session = Arc::clone(self);
        let ctx = Arc::clone(&turn_context);
        let task_cancellation_token = cancellation_token.child_token();
        self.bind_input_transcription(&turn_context, &task_cancellation_token);
        // Task-owned turn spans keep a core-owned span open for the
        // full task lifecycle after the submission dispatch span ends.
        let reasoning_effort = turn_context.effective_reasoning_effort_for_tracing();
        let task_span = info_span!(
            "turn",
            otel.name = span_name,
            thread.id = %self.thread_id,
            turn.id = %turn_context.sub_id,
            model = %turn_context.model_info().slug,
            codex.turn.reasoning_effort = %reasoning_effort,
            codex.turn.token_usage.input_tokens = field::Empty,
            codex.turn.token_usage.cached_input_tokens = field::Empty,
            codex.turn.token_usage.cache_write_input_tokens = field::Empty,
            codex.turn.token_usage.non_cached_input_tokens = field::Empty,
            codex.turn.token_usage.output_tokens = field::Empty,
            codex.turn.token_usage.reasoning_output_tokens = field::Empty,
            codex.turn.token_usage.total_tokens = field::Empty,
            codex.turn.guardian_completion = field::Empty,
        );
        let storage_originator = AuthStorageOriginator::from_client_name(&turn_context.originator);
        let span_link = codex_otel::SpanLink::capture(&task_span);
        let task_for_run = Arc::clone(&task);
        let task_future = async move {
            session
                .run_task(ctx, task_for_run, task_input, task_cancellation_token)
                .await;
            done_clone.notify_waiters();
        }
        .instrument(task_span);
        if task_kind == TaskKind::Regular {
            crate::agent::turn_metrics::record_start(
                &self.services.thread_extension_data,
                &turn_context,
            );
        }
        // Publish selection identity under the same active-turn lock as live changes.
        self.services
            .thread_extension_data
            .insert_arc(turn_context.capture_current_model_info());
        let handle = tokio::spawn(storage_originator.scope(task_future));
        let timer = turn_context
            .session_telemetry
            .start_timer(TURN_E2E_DURATION_METRIC, &[])
            .ok();
        let running_task = RunningTask {
            task,
            span_link,
            done,
            handle: AbortOnDropHandle::new(handle),
            kind: task_kind,
            mcp_elicitation_cancellation: if SamplingInterrupt::enabled(&turn_context) {
                cancellation_token.child_token()
            } else {
                cancellation_token.clone()
            },
            cancellation_token,
            turn_context: Arc::clone(&turn_context),
            _agent_execution_guard: agent_execution_guard,
            slot_released: self.track_worker_slot(),
            outcome_handoff,
            _diagnostics_guard: ACTIVE_TURNS.track(),
            _timer: timer,
        };
        turn.task = Some(running_task);
        turn.turn_id = Some(turn_context.sub_id.clone());
        turn.task_installed.send_replace(());
        TaskStartOutcome::Started
    }

    async fn retain_reservation_for_start(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) -> bool {
        let shutting_down = self.is_shutting_down().await || self.turn_starts_closed();
        let owns_reservation = if shutting_down {
            false
        } else {
            let active = self.active_turn.lock().await;
            active.as_ref().is_some_and(|turn| {
                turn.task.is_none() && Arc::ptr_eq(&turn.turn_state, turn_state)
            })
        };
        if !owns_reservation && shutting_down {
            self.clear_taskless_turn(turn_state).await;
        }
        owns_reservation
    }

    async fn requeue_reserved_mail(&self, reservation: &TurnReservation) {
        self.input_queue
            .requeue_pending_input_for_turn_state(&reservation.turn_state)
            .await;
    }

    /// Ends a turn whose reservation lost the slot before its task was installed: requeues its
    /// mail, releases its root-turn registration and reports `TurnAborted`, which also releases
    /// an assignment the turn still holds. A reservation that asked for its input back gets it
    /// instead, and its caller's assignment guard keeps the assignment for a retry or releases it.
    async fn abort_unstarted_task(
        &self,
        turn_context: &TurnContext,
        reservation: &TurnReservation,
        input: Vec<TurnInput>,
    ) -> TaskStartOutcome {
        self.cancel_pending_explicit_maintenance_for_turn(
            &turn_context.sub_id,
            "Reserved turn did not start before maintenance ran.",
        )
        .await;
        self.requeue_reserved_mail(reservation).await;
        self.abandon_root_turn_lifecycle(&turn_context.sub_id);
        if reservation.return_input_if_lost {
            return TaskStartOutcome::Lost(input);
        }
        let started_at = turn_context.turn_timing_state.started_at_unix_secs().await;
        let (completed_at, duration_ms, profile) = turn_context
            .turn_timing_state
            .complete_profile_and_duration_ms()
            .await;
        self.services
            .analytics_events_client
            .track_turn_profile(TurnProfileFact {
                turn_id: turn_context.sub_id.clone(),
                profile,
            });
        let event = EventMsg::TurnAborted(TurnAbortedEvent {
            root_turn_id: Some(turn_context.root_turn_id()),
            turn_id: Some(turn_context.sub_id.clone()),
            reason: TurnAbortReason::Interrupted,
            error: None,
            started_at,
            completed_at,
            duration_ms,
            client_turn_id: turn_context.client_turn_id.clone(),
        });
        self.classify_wake_turn_end(turn_context, &event).await;
        self.send_event(turn_context, event).await;
        if let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout after ending a turn that never started: {err}");
        }
        TaskStartOutcome::Aborted
    }

    /// Returns whether an extension has marked this thread as durably asleep.
    pub(crate) fn has_outstanding_durable_sleep(&self) -> bool {
        self.services
            .thread_extension_data
            .get::<codex_extension_items::sleep::SleepItem>()
            .is_some()
    }

    /// Restarts after a stopped turn unless the stop paused wakeups or the thread polls. Then only
    /// mail that arrives later wakes a durable sleep, so Esc never restarts on mail already queued.
    async fn maybe_start_turn_after_stop(self: &Arc<Self>) {
        if !self.input_queue.wakeups_paused()
            && self.child_report_mode().await != Some(ChildReportMode::WaitAgent)
        {
            self.maybe_start_turn_for_pending_work().await;
        }
    }

    /// Starts a regular turn when the session is idle and pending work is waiting.
    ///
    /// Mail can request a new task with `trigger_turn`, wake durable sleep, or wake a root with
    /// `wake_on_agent_messages` enabled.
    ///
    /// This helper generates a fresh sub-id for the synthetic turn before delegating to the
    /// explicit-sub-id variant.
    pub(crate) fn maybe_start_turn_for_pending_work(
        self: &Arc<Self>,
    ) -> BoxFuture<'static, PendingWorkStartResult> {
        let session = Arc::clone(self);
        Box::pin(async move {
            session
                .maybe_start_turn_for_pending_work_with_sub_id(uuid::Uuid::new_v4().to_string())
                .await
        })
    }

    /// Starts a regular turn with the provided sub-id when pending work should wake an idle
    /// session.
    ///
    /// Starts an idle turn for explicit follow-ups, durable sleep, or enabled message wakes.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "check shutdown admission under the active-turn reservation lock"
    )]
    pub(crate) async fn maybe_start_turn_for_pending_work_with_sub_id(
        self: &Arc<Self>,
        sub_id: String,
    ) -> PendingWorkStartResult {
        // A rejected automatic start waits for explicit recovery. A user pause only holds
        // trigger-turn mail and owned completions: queue-only mail still wakes a durable sleep.
        // A failed turn pauses without suppressing starts: its error may be transient, and each
        // retry needs a new message, so a repeating error costs one turn per message, not a loop.
        if self.input_queue.automatic_starts_suppressed() {
            return PendingWorkStartResult::Stale;
        }
        let cause = if self.input_queue.has_pending_mailbox_items().await
            && (self.input_queue.has_trigger_turn_mailbox_items().await
                || (!self.input_queue.wakeups_paused()
                    && self.should_wake_on_agent_messages().await)
                || (self.has_outstanding_durable_sleep()
                    && self
                        .input_queue
                        .has_durable_sleep_wake_mailbox_items(
                            self.get_config().await.multi_agent_v2.sibling_wake,
                        )
                        .await))
        {
            PendingWorkCause::Mailbox
        } else if !self.input_queue.wakeups_paused()
            && let Some(cause) = self.ready_owned_completion().await
        {
            cause
        } else if !self.input_queue.wakeups_paused()
            && self.has_unsampled_recorded_mail().await
            && (self.has_outstanding_durable_sleep() || self.agent_message_wakes_enabled().await)
        {
            PendingWorkCause::RecordedMail
        } else {
            return PendingWorkStartResult::Stale;
        };

        let config = self.get_config().await;
        let source = self.session_source().await;
        let version = self
            .multi_agent_version()
            .unwrap_or_else(|| config.multi_agent_version_from_features());
        if self
            .services
            .agent_control
            .check_turn_admission(version, &source)
            .is_err()
        {
            return PendingWorkStartResult::Deferred;
        }

        let (turn_state, _admission) = {
            let mut active_turn = self.active_turn.lock().await;
            if self.is_shutting_down().await {
                return PendingWorkStartResult::Stale;
            }
            if active_turn.is_some() {
                return PendingWorkStartResult::AlreadyActive;
            }
            if self.turn_starts_closed() {
                return PendingWorkStartResult::Stale;
            }
            if let Err(error) = self.check_rollout_budget() {
                tracing::debug!(%error, "rollout budget stopped a pending-work wake");
                return PendingWorkStartResult::Stale;
            }
            // Explicit follow-ups, native child results, and owned completions finish
            // already-admitted work. Other mail has no terminal-result receipt and still respects
            // host drain; admission reopening rechecks pending work.
            let admission = if matches!(cause, PendingWorkCause::OwnedCompletion(_))
                || self.input_queue.has_trigger_turn_mailbox_items().await
                || self
                    .input_queue
                    .has_mailbox_items_matching(crate::PendingAgentMessage::is_terminal_result)
                    .await
            {
                None
            } else {
                let Some(admission) = self.services.extensions.admit_turn_start() else {
                    return PendingWorkStartResult::Deferred;
                };
                Some(admission)
            };
            let active_turn = active_turn.insert(ActiveTurn {
                reserved_turn_id: Some(sub_id.clone()),
                from_recorded_mail: matches!(cause, PendingWorkCause::RecordedMail),
                ..ActiveTurn::default()
            });
            (Arc::clone(&active_turn.turn_state), admission)
        };
        let mut assignment_guard = self.guard_unstarted_turn_assignment(&sub_id);

        let daybreak_admission = DaybreakTurnAdmission::for_helper(self);
        self.services
            .models_manager
            .refresh_after_auth_change(self.get_config().await.http_client_factory())
            .await;
        let Some(configuration) = self.pending_work_turn_configuration(&turn_state).await else {
            return PendingWorkStartResult::Stale;
        };
        if let Err(error) = self.register_root_turn_lifecycle_for_session(&sub_id).await {
            tracing::warn!(%error, "pending wake turn admission rejected by lifecycle coordinator");
            self.clear_taskless_turn(&turn_state).await;
            return PendingWorkStartResult::Stale;
        }
        let hosted = config.multi_agent_v2.disable_native_tools;
        let (mut input, mut start_options, wakeup_generation) = if hosted {
            self.input_queue.preview_deliverable_mail().await
        } else {
            self.input_queue
                .drain_mailbox_input_items_with_wakeup_generation()
                .await
        };
        // Unread mail can turn out to be held trigger-turn mail; a pause leaves nothing to wake.
        if input.is_empty() && matches!(cause, PendingWorkCause::Mailbox) {
            self.abandon_root_turn_lifecycle(&sub_id);
            self.clear_taskless_turn(&turn_state).await;
            return PendingWorkStartResult::Stale;
        }
        let retained_start_options = start_options.clone();
        let triggered = input.iter().any(
            |item| matches!(item, TurnInput::InterAgentCommunication(mail) if mail.trigger_turn),
        );
        if !triggered {
            // Non-triggered wakes (queue-only mail, recorded mail, and owned completions)
            // resume prior work without selecting a new task's settings, so they inherit
            // the previous turn's start options (including parent/root lineage).
            match cause {
                PendingWorkCause::Mailbox
                | PendingWorkCause::RecordedMail
                | PendingWorkCause::OwnedCompletion(_) => {
                    start_options = self.previous_turn_start_options().await;
                }
            }
            start_options.cyber_access_program = self
                .reference_context_item()
                .await
                .and_then(|context| context.cyber_access_program);
        }
        let options = NewTurnContextOptions {
            client_turn_id: None,
            direct_only_tool_namespaces: start_options.direct_only_tool_namespaces,
            final_output_json_schema: start_options.final_output_json_schema,
            prompt_cache_ttl: start_options.prompt_cache_ttl,
            cyber_access_program: start_options.cyber_access_program,
            daybreak_admission: triggered.then_some(daybreak_admission).flatten(),
        };
        let turn_context = self
            .new_turn_with_configuration(sub_id, configuration, options)
            .await;
        assignment_guard.record_turn_context(&turn_context);
        if let Some(trigger) = start_options.turn_trigger {
            turn_context.turn_metadata_state.set_turn_trigger(trigger);
        }
        if let Some(id) = start_options.parent_turn_id {
            if let Some(initiating_agent_path) = start_options.initiating_agent_path {
                turn_context
                    .turn_metadata_state
                    .set_initiating_agent_path(initiating_agent_path);
            }
            turn_context.turn_metadata_state.set_parent_turn_id(id);
        }
        if let Some(id) = start_options.root_turn_id {
            turn_context.turn_metadata_state.set_root_turn_id(id);
        }
        turn_context
            .turn_metadata_state
            .update_responsesapi_client_metadata(ResponsesApiClientMetadataUpdate {
                replacement: Some(start_options.inherited_client_metadata),
                ..Default::default()
            });
        let _held =
            turn_start_hold::wait_if_held(self.thread_id(), TurnStartHoldPoint::WakeBeforeBind)
                .await;
        let binding = self
            .bind_in_reservation(&turn_state, || match &cause {
                PendingWorkCause::Mailbox | PendingWorkCause::RecordedMail => {
                    Some(self.bind_wake_assignment_for_input(&turn_context, &input))
                }
                PendingWorkCause::OwnedCompletion(assignment) => {
                    let still_ready = !self.input_queue.wakeups_paused()
                        && assignment.as_ref().map_or_else(
                            || {
                                self.services
                                    .async_completions
                                    .has_ready(self.thread_id(), None)
                            },
                            |assignment| {
                                self.services
                                    .local_agent_runtime
                                    .has_ready_owned_completions(assignment)
                            },
                        )
                        && self
                            .services
                            .local_agent_runtime
                            .current_wake_assignment(self.thread_id())
                            == *assignment;
                    still_ready
                        .then(|| self.bind_owned_completion(&turn_context, assignment.as_ref()))
                }
            })
            .await
            .flatten();
        // Input that replaced this reservation, an interrupt that cleared it, or a completion
        // that went stale leaves this wake nothing to start. It bound nothing, so it ends quietly
        // and the replacing turn, if any, takes the mail and the completion.
        let Some(binding) = binding else {
            self.abandon_root_turn_lifecycle(&turn_context.sub_id);
            if !hosted {
                self.input_queue
                    .return_to_mailbox_with_start_options(&mut input, retained_start_options)
                    .await;
            }
            self.clear_taskless_turn(&turn_state).await;
            return PendingWorkStartResult::Stale;
        };
        if let Err(error) = binding {
            self.abandon_root_turn_lifecycle(&turn_context.sub_id);
            // Binding already discards fenced coordinator reports. Ordinary accepted mail must
            // survive failed startup, without automatically repeating a deterministic rejection.
            let mut has_attached_injections = false;
            if hosted {
                let reports: Vec<_> = input
                    .iter()
                    .filter_map(Self::coordinator_report_id)
                    .collect();
                if !reports.is_empty() {
                    has_attached_injections =
                        self.input_queue.discard_failed_wake_reports(&reports).await;
                }
            }
            input.retain(|item| Self::coordinator_report_id(item).is_none());
            let has_accepted_mail = !input.is_empty() || has_attached_injections;
            let has_held_work =
                has_accepted_mail || matches!(cause, PendingWorkCause::OwnedCompletion(_));
            let initiator = input.iter().rev().find_map(|item| match item {
                TurnInput::InterAgentCommunication(mail) if mail.trigger_turn => {
                    Some(mail.author.clone())
                }
                _ => None,
            });
            let _failed = turn_start_hold::wait_if_held(
                self.thread_id(),
                TurnStartHoldPoint::WakeBeforeSuppress,
            )
            .await;
            let suppressed = has_held_work
                && self
                    .input_queue
                    .suppress_automatic_starts(wakeup_generation);
            if !hosted && has_held_work {
                self.input_queue
                    .return_to_mailbox_with_start_options(&mut input, retained_start_options)
                    .await;
            }
            // Release startup's reservation before notifying an orchestrator that may recover
            // immediately by sending another explicit follow-up.
            self.clear_taskless_turn(&turn_state).await;
            if has_held_work {
                let recovery_message = if suppressed {
                    "Accepted messages remain queued; automatic wakeups are paused until an explicit follow-up or user turn."
                } else {
                    "Accepted messages remain queued; automatic wakeups have already been resumed by an explicit follow-up or user turn."
                };
                self.send_event(
                    turn_context.as_ref(),
                    EventMsg::Warning(WarningEvent {
                        message: format!(
                            "Automatic turn did not start: {error}. {recovery_message}"
                        ),
                    }),
                )
                .await;
                self.emit_agent_wakeups_updated().await;
                self.report_failed_automatic_start(
                    turn_context.as_ref(),
                    initiator,
                    &error,
                    recovery_message,
                )
                .await;
            }
            warn!("failed to bind automatic turn to agent assignment: {error}");
            // An accepted followup may have found this reservation busy. Give it a start
            // now; suppression prevents retrying the same deterministic rejection, and
            // the next drain includes any recovery mail in its own failure generation.
            drop(assignment_guard);
            self.maybe_start_turn_for_pending_work().await;
            return PendingWorkStartResult::Stale;
        }
        // Native wake input has been removed from the mailbox. Keep it available if pre-turn
        // compaction fails. Hosted wake input remains queued until registration.
        if !hosted {
            self.input_queue
                .extend_pending_input_for_turn_state(turn_state.as_ref(), input)
                .await;
        }
        let _held =
            turn_start_hold::wait_if_held(self.thread_id(), TurnStartHoldPoint::WakeBeforeInstall)
                .await;
        let reservation = TurnReservation {
            turn_state,
            mail_start_options: retained_start_options,
            return_input_if_lost: false,
        };
        match self
            .start_task(turn_context, Vec::new(), RegularTask::new(), reservation)
            .await
        {
            TaskStartOutcome::Started => {
                assignment_guard.started();
                PendingWorkStartResult::Started
            }
            TaskStartOutcome::Rejected(_)
            | TaskStartOutcome::Aborted
            | TaskStartOutcome::Lost(_) => PendingWorkStartResult::Stale,
        }
    }

    pub(crate) fn interrupt_task_with_admission(
        self: &Arc<Self>,
        active: MutexGuard<'_, Option<ActiveTurn>>,
    ) -> impl Future<Output = ()> + Send + use<> {
        info!("interrupt received: abort current task, if any");
        // Release the admission lock before creating the asynchronous cleanup.
        let turn = self.take_active_turn(active, &TurnAbortReason::Interrupted);
        let session = Arc::clone(self);
        async move {
            session.pause_wakeups_for_interrupt().await;
            let had_active_turn = turn.is_some();
            session
                .abort_taken_tasks(turn, TurnAbortReason::Interrupted)
                .await;
            if !had_active_turn {
                session.cancel_mcp_startup();
                if session.services.local_agent_runtime.wake_mode_enabled() {
                    let turn_context = session.new_default_turn().await;
                    if let Some(assignment) = session
                        .services
                        .local_agent_runtime
                        .interrupt_idle_wake_assignment(session.thread_id, &turn_context.sub_id)
                    {
                        let _ = turn_context.agent_assignment.set(assignment);
                        session
                            .send_event(
                                turn_context.as_ref(),
                                EventMsg::TurnAborted(TurnAbortedEvent {
                                    root_turn_id: Some(turn_context.root_turn_id()),
                                    turn_id: Some(turn_context.sub_id.clone()),
                                    reason: TurnAbortReason::Interrupted,
                                    error: None,
                                    started_at: None,
                                    completed_at: None,
                                    duration_ms: None,
                                    client_turn_id: turn_context.client_turn_id.clone(),
                                }),
                            )
                            .await;
                    }
                }
            }
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "return mailbox injections before releasing active-turn ownership"
    )]
    pub async fn abort_all_tasks(self: &Arc<Self>, reason: TurnAbortReason) {
        let active = self.active_turn.lock().await;
        self.requeue_mail_on_replacement(active.as_ref(), &reason)
            .await;
        let active = self.take_active_turn(active, &reason);
        self.abort_taken_tasks(active, reason).await;
    }

    async fn abort_taken_tasks(
        self: &Arc<Self>,
        active: Option<ActiveTurn>,
        reason: TurnAbortReason,
    ) {
        let mut aborted_turn = false;
        let mut active_turn_to_clear = None;
        if let Some(mut active_turn) = active {
            let aborted_turn_id = active_turn
                .task
                .as_ref()
                .map(|task| task.turn_context.sub_id.clone())
                .or_else(|| active_turn.turn_id.clone())
                .or_else(|| active_turn.reserved_turn_id.clone());
            let task = active_turn.task.take();
            aborted_turn = task.is_some();
            if let Some(task) = task {
                self.handle_task_abort(
                    task,
                    reason.clone(),
                    &active_turn,
                    /*error*/ None,
                    /*record_interrupted_turn_marker*/ true,
                    std::future::ready(()),
                )
                .await;
            }
            if let Some(turn_id) = aborted_turn_id.as_deref() {
                self.cancel_pending_explicit_maintenance_for_turn(
                    turn_id,
                    "Target turn was interrupted before maintenance ran.",
                )
                .await;
            }
            if aborted_turn {
                active_turn_to_clear = Some(active_turn);
            }
        }

        if let Some(active_turn) = active_turn_to_clear {
            // Let interrupted tasks observe cancellation before dropping pending approvals, or an
            // in-flight approval wait can surface as a model-visible rejection before TurnAborted.
            let mode = self.child_report_mode().await.unwrap_or_default();
            if self
                .input_queue
                .clear_pending(&active_turn, &reason, mode)
                .await
            {
                self.emit_agent_wakeups_updated().await;
            }
        }
        if reason == TurnAbortReason::Interrupted && aborted_turn {
            self.maybe_start_turn_after_stop().await;
        }
    }

    pub(crate) async fn abort_turn_if_active(
        self: &Arc<Self>,
        turn_id: &str,
        reason: TurnAbortReason,
        error: Option<ErrorEvent>,
    ) -> bool {
        self.abort_turn_if_active_with_publication(turn_id, reason, error, std::future::ready(()))
            .await
    }

    /// Signal the matching task before waiting for an item that must precede TurnAborted.
    /// Publish the item even if its turn has already finished.
    pub(crate) async fn abort_turn_if_active_with_publication(
        self: &Arc<Self>,
        turn_id: &str,
        reason: TurnAbortReason,
        error: Option<ErrorEvent>,
        publication: impl Future<Output = ()>,
    ) -> bool {
        let active_turn = self.take_named_active_turn(turn_id, &reason).await;
        let Some(active_turn) = active_turn else {
            publication.await;
            return false;
        };

        self.finish_turn_abort(
            active_turn,
            reason,
            error,
            /*record_interrupted_turn_marker*/ true,
            publication,
        )
        .await;
        true
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "return mailbox injections before releasing active-turn ownership"
    )]
    async fn take_named_active_turn(
        &self,
        turn_id: &str,
        reason: &TurnAbortReason,
    ) -> Option<ActiveTurn> {
        let mut active = self.active_turn.lock().await;
        let turn = &active.as_ref()?.task.as_ref()?.turn_context;
        if turn.sub_id != turn_id {
            return None;
        }
        if matches!(
            reason,
            TurnAbortReason::Interrupted | TurnAbortReason::BudgetLimited
        ) {
            self.mark_interrupted();
        }
        self.requeue_mail_on_replacement(active.as_ref(), reason)
            .await;
        active.take()
    }

    async fn requeue_mail_on_replacement(
        &self,
        turn: Option<&ActiveTurn>,
        reason: &TurnAbortReason,
    ) {
        if *reason == TurnAbortReason::Replaced
            && let Some(turn) = turn
        {
            self.input_queue
                .requeue_unread_mail_with_injections(&turn.turn_state, /*pause*/ false)
                .await;
        }
    }

    pub(crate) async fn finish_turn_abort(
        self: &Arc<Self>,
        mut active_turn: ActiveTurn,
        reason: TurnAbortReason,
        error: Option<ErrorEvent>,
        record_interrupted_turn_marker: bool,
        publication: impl Future<Output = ()>,
    ) {
        let aborted_turn_id = active_turn
            .task
            .as_ref()
            .map(|task| task.turn_context.sub_id.clone())
            .or_else(|| active_turn.turn_id.clone())
            .or_else(|| active_turn.reserved_turn_id.clone());
        let task = active_turn.task.take();
        if let Some(task) = task {
            self.handle_task_abort(
                task,
                reason.clone(),
                &active_turn,
                error,
                record_interrupted_turn_marker,
                publication,
            )
            .await;
        } else {
            publication.await;
        }
        if let Some(turn_id) = aborted_turn_id.as_deref() {
            self.cancel_pending_explicit_maintenance_for_turn(
                turn_id,
                "Target turn was interrupted before maintenance ran.",
            )
            .await;
        }
        // Let interrupted tasks observe cancellation before dropping pending approvals, or an
        // in-flight approval wait can surface as a model-visible rejection before TurnAborted.
        let mode = self.child_report_mode().await.unwrap_or_default();
        if self
            .input_queue
            .clear_pending(&active_turn, &reason, mode)
            .await
        {
            self.emit_agent_wakeups_updated().await;
        }

        if active_turn.finishing.is_some() {
            self.clear_taskless_turn(&active_turn.turn_state).await;
        }
        if reason == TurnAbortReason::Interrupted {
            self.maybe_start_turn_after_stop().await;
        }
    }

    /// Closes admission, or returns the regular turn's sampling state if a steer won the race.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the final input check and task removal must be atomic with steer admission"
    )]
    pub(crate) async fn on_task_finished(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        task_result: SessionTaskResult,
    ) -> Option<regular::RegularTaskOutput> {
        // The task detaches its own JoinHandle below; keep recursive cleanup observable.
        let _finalization = turn_context.agent_assignment.get().and_then(|assignment| {
            self.services
                .local_agent_runtime
                .retain_assignment_finalization(assignment)
        });
        let task_succeeded = task_result.is_ok();
        let (regular_output, abort, task_error) = match task_result {
            Ok(output) => (output, None, None),
            Err(err) if ends_turn_as_interrupted(&err) => {
                let error: Option<ErrorEvent> = None;
                (None, Some((TurnAbortReason::Interrupted, error)), None)
            }
            Err(err) => {
                warn!(%err, "session task returned an unexpected error");
                (None, None, Some(err))
            }
        };
        let failure_disposition = if abort.is_none() {
            let terminal_error = turn_context.terminal_error.lock().await;
            let task_error = task_error
                .as_ref()
                .map(|err| err.to_error_event(/*message_prefix*/ None))
                .filter(ErrorEvent::affects_turn_status);
            task_error
                .as_ref()
                .or(terminal_error.as_ref())
                .map(crate::agent::control::TurnEndDisposition::for_turn_error)
        } else {
            None
        };
        let failed = failure_disposition.is_some();
        let ended_by_typed_report = turn_context
            .extension_data
            .get::<crate::session::typed_reports::PendingTerminalReport>()
            .is_some();
        let can_continue = regular_output.is_some()
            && !ended_by_typed_report
            && self.may_continue_sampling(&turn_context).await;
        let finishing = CancellationToken::new();
        let finish_recording = finishing.clone().drop_guard();
        let (
            turn_state,
            unadmitted_task,
            mut initial_input,
            outcome_handoff,
            slot_released,
            sampling_interrupted,
            read_pending_input,
            failed_cells,
            failure_work,
        ) = {
            let mut active = self.active_turn.lock().await;
            let active_turn = active.as_mut()?;
            if !Arc::ptr_eq(&active_turn.task.as_ref()?.turn_context, &turn_context) {
                return None;
            }
            let sampling_interrupted = active_turn
                .sampling_interrupt
                .as_ref()
                .is_some_and(SamplingInterrupt::is_requested);
            if can_continue && !sampling_interrupted {
                let state = active_turn.turn_state.lock().await;
                if state.accepts_mailbox_delivery_for_current_turn()
                    && !state.pending_input.is_empty()
                {
                    return regular_output;
                }
            }
            let failed_cells = failed.then(|| self.services.code_mode_service.active_cell_ids());
            // Capture descendants before cell termination or hooks can detach them.
            let failure_work = failure_disposition.and_then(|disposition| {
                let assignment = turn_context.agent_assignment.get()?;
                match self.services.local_agent_runtime.prepare_wake_turn_end(
                    assignment,
                    &turn_context.sub_id,
                    disposition,
                    || self.input_queue.pause_wakeups(),
                ) {
                    Ok(classification) => Some((assignment.clone(), classification)),
                    Err(error) => {
                        tracing::warn!(%error, "failed to classify natural turn failure");
                        None
                    }
                }
            });
            let task = active_turn.task.take()?;
            if failed {
                if self.services.async_completions.has_owned_work() {
                    self.input_queue.pause_wakeups();
                }
                // Fence work retained by yielded cells before terminating their runtime.
                task.cancellation_token.cancel();
            }
            task.handle.detach();
            active_turn.finishing = Some(finishing);
            let initial_input = turn_context.take_initial_input();
            (
                Arc::clone(&active_turn.turn_state),
                (task._agent_execution_guard.is_none() && initial_input.is_some())
                    .then(|| Arc::clone(&task.task)),
                initial_input,
                task.outcome_handoff,
                task.slot_released,
                sampling_interrupted,
                task.task.reads_pending_input(),
                failed_cells,
                failure_work,
            )
        };
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();
        if failure_work
            .as_ref()
            .is_some_and(|(_, classification)| classification.newly_classified)
        {
            self.emit_agent_wakeups_updated().await;
        }
        if failed && failure_work.is_none() && self.services.async_completions.has_owned_work() {
            self.emit_agent_wakeups_updated().await;
        }
        if let Some(cells) = failed_cells {
            self.services.code_mode_service.interrupt_cells(cells).await;
        }
        // Questions asked during this turn were covered by its report.
        self.clear_answer_credits();
        let last_agent_message = regular_output.and_then(|output| output.last_agent_message);
        let mut pending_input = self
            .input_queue
            .take_grouped_pending_input(turn_state.as_ref())
            .await;
        // In wake mode, a task that never reads the mail `start_task` handed it returns all of
        // it, in order, so the wake below delivers it. A model turn records unread mail as
        // upstream does, so a turn that ended before reading it cannot restart on it; so does a
        // failed task. A turn ended by `report_to_parent(blocked|final)` stops without sampling again, so
        // mail that joined it, such as a follow-up, also returns and starts the next turn.
        if (!read_pending_input || ended_by_typed_report)
            && task_succeeded
            && turn_context.terminal_error.lock().await.is_none()
            && (ended_by_typed_report
                || self.child_report_mode().await == Some(ChildReportMode::WakeOnReport))
        {
            // Return the later queue first: each return goes to the mailbox front.
            self.input_queue
                .return_entries_to_mailbox(&mut pending_input)
                .await;
            if let Some(initial_input) = initial_input.as_mut() {
                self.input_queue.return_to_mailbox(initial_input).await;
            }
        }
        let (
            turn_had_memory_citation,
            turn_tool_calls,
            token_usage_at_turn_start,
            token_usage_by_model,
        ) = {
            let mut ts = turn_state.lock().await;
            (
                ts.has_memory_citation,
                ts.tool_calls,
                ts.token_usage_at_turn_start.clone(),
                std::mem::take(&mut ts.token_usage_by_model),
            )
        };
        let pending_input = InputQueueEntry::flatten_mailbox_batch(pending_input);
        let record_result = run_hooks_and_record_input_entries(
            self,
            &turn_context,
            &turn_context.capture_current_model_info(),
            initial_input.as_deref(),
            &pending_input,
            Recording::Live(PersistContext::Standard),
        )
        .await;
        let recheck_deferred_mail = if !pending_input.is_empty()
            && can_continue
            && !sampling_interrupted
            && let Ok(recorded) = &record_result
            && let Some(sequence) = recorded.deferred_mail_sequence
        {
            self.mark_deferred_mail_for_wake(&turn_context, sequence)
                .await
        } else {
            false
        };
        self.reject_realtime_handoffs_for_turn(&turn_context.sub_id)
            .await;
        if let Some(task) = unadmitted_task {
            // The task never ran; let it unwind any setup performed before admission.
            task.abort(Arc::clone(self), Arc::clone(&turn_context))
                .await;
        }
        let stop_cause = {
            let terminal_error = turn_context.terminal_error.lock().await;
            abort
                .as_ref()
                .and_then(|(_, error)| error.as_ref())
                .and_then(|error| error.codex_error_info.clone())
                .or_else(|| task_error.as_ref().map(CodexErr::to_codex_protocol_error))
                .or_else(|| {
                    terminal_error
                        .as_ref()
                        .and_then(|error| error.codex_error_info.clone())
                })
                .filter(is_automatic_rollout_stop)
        };
        if sampling_interrupted
            && turn_context
                .config
                .features
                .enabled(Feature::CodeModeInterrupt)
        {
            // A cell can finish registering while its dispatch is being cancelled.
            self.services
                .code_mode_service
                .interrupt_active_cells()
                .await;
        }
        if sampling_interrupted || stop_cause.is_some() {
            self.record_interrupted_turn_history(&turn_context, stop_cause.as_ref())
                .await;
            self.flush_rollout_before_terminal_event().await;
        }
        drop(finish_recording);
        // A retry on the first error must start a new turn with the denied turn's input in history.
        for err in task_error.into_iter().chain(record_result.err()) {
            self.emit_turn_error_lifecycle(
                turn_context.as_ref(),
                err.to_codex_protocol_error(),
                err.details(),
            )
            .await;
            self.track_turn_codex_error(turn_context.as_ref(), &err);
            self.send_event(
                turn_context.as_ref(),
                EventMsg::Error(err.to_error_event(/*message_prefix*/ None)),
            )
            .await;
        }
        let turn_telemetry = &turn_context.session_telemetry;
        // Emit token usage metrics.
        {
            // TODO(jif): drop this
            let tmp_mem = (
                "tmp_mem_enabled",
                if self.enabled(Feature::MemoryTool) {
                    "true"
                } else {
                    "false"
                },
            );
            let network_proxy = self.services.network_proxy.load_full();
            let network_proxy_active = match network_proxy.as_ref() {
                Some(started_network_proxy) => {
                    match started_network_proxy.proxy().current_cfg().await {
                        Ok(config) => config.enabled,
                        Err(err) => {
                            warn!(
                                "failed to read managed network proxy state for turn metrics: {err:#}"
                            );
                            false
                        }
                    }
                }
                None => false,
            };
            emit_turn_network_proxy_metric(turn_telemetry, network_proxy_active, tmp_mem);
            turn_telemetry.histogram(
                TURN_TOOL_CALL_METRIC,
                i64::try_from(turn_tool_calls).unwrap_or(i64::MAX),
                &[tmp_mem],
            );
            let total_token_usage = self.total_token_usage().await.unwrap_or_default();
            let turn_token_usage = TokenUsage {
                input_tokens: (total_token_usage.input_tokens
                    - token_usage_at_turn_start.input_tokens)
                    .max(0),
                cached_input_tokens: (total_token_usage.cached_input_tokens
                    - token_usage_at_turn_start.cached_input_tokens)
                    .max(0),
                cache_write_input_tokens: (total_token_usage.cache_write_input_tokens
                    - token_usage_at_turn_start.cache_write_input_tokens)
                    .max(0),
                output_tokens: (total_token_usage.output_tokens
                    - token_usage_at_turn_start.output_tokens)
                    .max(0),
                reasoning_output_tokens: (total_token_usage.reasoning_output_tokens
                    - token_usage_at_turn_start.reasoning_output_tokens)
                    .max(0),
                total_tokens: (total_token_usage.total_tokens
                    - token_usage_at_turn_start.total_tokens)
                    .max(0),
                codex_rollout_budget_units: None,
            };
            let current_span = Span::current();
            current_span.record(
                "codex.turn.token_usage.input_tokens",
                turn_token_usage.input_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.cached_input_tokens",
                turn_token_usage.cached_input(),
            );
            current_span.record(
                "codex.turn.token_usage.cache_write_input_tokens",
                turn_token_usage.cache_write_input_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.non_cached_input_tokens",
                turn_token_usage.non_cached_input(),
            );
            current_span.record(
                "codex.turn.token_usage.output_tokens",
                turn_token_usage.output_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.reasoning_output_tokens",
                turn_token_usage.reasoning_output_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.total_tokens",
                turn_token_usage.total_tokens,
            );
            self.services
                .analytics_events_client
                .track_turn_token_usage(TurnTokenUsageFact {
                    turn_id: turn_context.sub_id.clone(),
                    thread_id: self.thread_id.to_string(),
                    token_usage: turn_token_usage,
                });
            token_usage_by_model.emit(turn_telemetry, tmp_mem);
        }
        emit_turn_memory_metric(
            turn_telemetry,
            turn_context.config.features.enabled(Feature::MemoryTool),
            turn_context.config.memories.use_memories,
            turn_had_memory_citation,
        );
        turn_telemetry.counter(
            TURN_UNIFIED_EXEC_RUNNING_PROCESSES_METRIC,
            i64::try_from(self.list_background_terminals().await.len()).unwrap_or(i64::MAX),
            &[],
        );
        let started_at = turn_context.turn_timing_state.started_at_unix_secs().await;
        let (completed_at, duration_ms, profile) = turn_context
            .turn_timing_state
            .complete_profile_and_duration_ms()
            .await;
        crate::turn_timing::record_terminal_turn_profile(self.thread_id, &turn_context, &profile);
        self.services
            .analytics_events_client
            .track_turn_profile(TurnProfileFact {
                turn_id: turn_context.sub_id.clone(),
                profile,
            });
        let idle_cause = if matches!(
            abort.as_ref().map(|(reason, _)| reason),
            Some(TurnAbortReason::Interrupted | TurnAbortReason::BudgetLimited)
        ) {
            ThreadIdleCause::Interrupted
        } else if abort.is_none() && turn_context.terminal_error.lock().await.is_some() {
            ThreadIdleCause::Failed
        } else {
            ThreadIdleCause::Completed
        };
        let stopped = abort.is_some();
        let event = if let Some((reason, error)) = abort {
            if reason == TurnAbortReason::Interrupted {
                run_turn_interrupt_hooks(self, &turn_context, &turn_state).await;
            }
            self.emit_turn_abort_lifecycle(reason.clone(), turn_context.extension_data.as_ref())
                .await;
            let event = EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: Some(turn_context.root_turn_id()),
                turn_id: Some(turn_context.sub_id.clone()),
                client_turn_id: turn_context.client_turn_id.clone(),
                reason,
                error,
                started_at,
                completed_at,
                duration_ms,
            });
            if let Some((assignment, classification)) = failure_work {
                self.services
                    .local_agent_runtime
                    .finish_wake_turn_end(&assignment, classification)
                    .await;
            } else {
                self.classify_wake_turn_end(turn_context.as_ref(), &event)
                    .await;
            }
            event
        } else {
            let time_to_first_token_ms = turn_context
                .turn_timing_state
                .time_to_first_token_ms()
                .await;
            let error = turn_context.terminal_error.lock().await.clone();
            let event = EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: Some(turn_context.root_turn_id()),
                turn_id: turn_context.sub_id.clone(),
                client_turn_id: turn_context.client_turn_id.clone(),
                last_agent_message,
                error,
                started_at,
                completed_at,
                duration_ms,
                time_to_first_token_ms,
            });
            // Release the assignment's active turn before awaiting stop hooks, because
            // `active_turn.task` is already cleared and a new turn can start concurrently.
            if let Some((assignment, classification)) = failure_work {
                self.services
                    .local_agent_runtime
                    .finish_wake_turn_end(&assignment, classification)
                    .await;
            } else {
                self.classify_wake_turn_end(turn_context.as_ref(), &event)
                    .await;
            }
            self.emit_turn_stop_lifecycle(turn_context.extension_data.as_ref())
                .await;
            event
        };
        let private_guardian_completion =
            matches!(event, EventMsg::TurnComplete(_)) && self.is_private_guardian_reviewer().await;
        self.finish_turn_diff(&turn_context, &event).await;
        if !private_guardian_completion {
            self.send_event(turn_context.as_ref(), event.clone()).await;
        }

        let close_after_final = turn_context
            .extension_data
            .get::<crate::session::typed_reports::CloseAfterFinalReport>()
            .is_some()
            && self.input_queue.trigger_turn_mailbox_count().await == 0;
        let (cleared_active_turn, maintenance_handoff) = self
            .clear_taskless_turn_or_handoff_maintenance(
                turn_context.as_ref(),
                &turn_state,
                stopped || sampling_interrupted || close_after_final,
            )
            .await;
        drop(slot_released);
        if private_guardian_completion {
            // The parent can request another review as soon as it receives this event.
            self.send_event(turn_context.as_ref(), event).await;
        }
        drop(outcome_handoff);
        if cleared_active_turn {
            self.services
                .local_agent_runtime
                .notify_active_turn_cleared();
            if !sampling_interrupted {
                self.emit_thread_idle_lifecycle_if_idle(idle_cause).await;
            }
        }
        // Private reviewers already queued or flushed the save before delivering the terminal event.
        // Other buffering writers still need a barrier for the terminal event.
        if !private_guardian_completion && let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout after emitting terminal turn event: {err}");
        }
        crate::thread_manager::FiniteWorkHold::release_turn(&turn_context);
        if let Some(handoff) = maintenance_handoff {
            self.launch_handed_off_idle_maintenance(handoff).await;
        }
        if cleared_active_turn && !sampling_interrupted {
            if stopped {
                self.maybe_start_turn_after_stop().await;
            } else if close_after_final {
                // A follow-up queued before the final report keeps the agent for one more turn.
                self.close_after_final_report();
            } else {
                self.maybe_start_turn_for_pending_work().await;
            }
        }
        if recheck_deferred_mail && !cleared_active_turn && !sampling_interrupted {
            self.maybe_start_turn_for_pending_work().await;
        }
        None
    }

    /// Closes this task agent after its final report reached the parent. Closing waits for this
    /// session to stop, so it runs detached from the finishing task.
    fn close_after_final_report(&self) {
        let control = Arc::clone(&self.services.agent_control);
        let thread_id = self.thread_id;
        tokio::spawn(async move {
            if let Err(err) = control.close_task_agent_after_final(thread_id).await {
                warn!("failed to close task agent {thread_id} after its final report: {err}");
            }
        });
    }

    async fn finish_turn_diff(&self, turn: &TurnContext, terminal_event: &EventMsg) {
        let tracker = turn.extension_data.remove::<Mutex<TurnDiffTracker>>();
        let (EventMsg::TurnComplete(_), Some(tracker)) = (terminal_event, tracker) else {
            return;
        };
        let (edits, unified_diff) = {
            let tracker = tracker.lock().await;
            (tracker.file_edits(), tracker.get_unified_diff())
        };
        if let Some(edits) = edits
            && let Some(thread) = &self.services.live_thread
            && let Some(send) = thread.file_edit_subscriber()
        {
            send(&turn.sub_id, edits);
        }
        if let Some(unified_diff) = unified_diff {
            self.send_event(turn, EventMsg::TurnDiff(TurnDiffEvent { unified_diff }))
                .await;
        }
    }

    fn take_active_turn(
        &self,
        mut active: MutexGuard<'_, Option<ActiveTurn>>,
        reason: &TurnAbortReason,
    ) -> Option<ActiveTurn> {
        if matches!(
            reason,
            TurnAbortReason::Interrupted | TurnAbortReason::BudgetLimited
        ) && active.as_ref().is_some_and(|turn| {
            turn.task.is_some()
                || (self.enabled(Feature::WakeOnAgentMessages) && turn.finishing.is_none())
        }) {
            // A message wake can reserve work before registering a task. Mark
            // it interrupted too, but leave a finishing turn's status intact
            // until its terminal event is persisted.
            self.mark_interrupted();
        }
        active.take()
    }

    pub(crate) async fn close_unified_exec_processes(&self) {
        self.services
            .unified_exec_manager
            .terminate_all_processes(/*graceful*/ true)
            .await;
    }

    pub(crate) async fn list_background_terminals(&self) -> Vec<BackgroundTerminalInfo> {
        let mut terminals = self.services.unified_exec_manager.list_processes().await;
        let waking = self
            .services
            .async_completions
            .pending()
            .into_iter()
            .filter(|completion| !completion.ready && completion.wakes_owner)
            .filter_map(|completion| completion.process_id)
            .map(|process_id| process_id.to_string())
            .collect::<std::collections::HashSet<_>>();
        for terminal in &mut terminals {
            terminal.wakes_owner = waking.contains(&terminal.process_id);
        }
        terminals
    }

    /// Yielded completions the owner has not accepted yet.
    pub(crate) async fn list_pending_completions(&self) -> Vec<PendingCompletionInfo> {
        self.services
            .async_completions
            .pending()
            .into_iter()
            .map(|completion| PendingCompletionInfo {
                id: completion.id,
                call_id: completion.call_id,
                process_id: completion.process_id.map(|id| id.to_string()),
                cell_id: completion.cell_id,
                command: completion.command,
                title: completion.title,
                is_finite: completion.is_finite,
                created_at: completion.created_at,
                ready: completion.ready,
                wakes_owner: completion.wakes_owner,
            })
            .collect()
    }

    pub(crate) async fn terminate_background_terminal(&self, process_id: i32) -> bool {
        self.services
            .unified_exec_manager
            .terminate_process(process_id)
            .await
    }

    async fn record_interrupted_turn_history(
        &self,
        turn_context: &TurnContext,
        cause: Option<&CodexErrorInfo>,
    ) {
        if let Some(marker) = interrupted_turn_history_marker(
            InterruptedTurnHistoryMarker::from_config_and_version(
                turn_context.config.as_ref(),
                turn_context.multi_agent_version,
            ),
            cause,
        ) {
            self.record_conversation_items(
                turn_context,
                turn_context.model_info(),
                std::slice::from_ref(&marker),
            )
            .await;
        }
    }

    async fn flush_rollout_before_terminal_event(&self) {
        // Clients may re-read the rollout as soon as they receive the terminal event.
        if let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout before terminal event: {err}");
        }
    }

    /// Injection acknowledges queueing. After the task stops, save its mail
    /// before interruption or suspension discards the remaining input.
    ///
    /// Native client injections keep their order relative to one another.
    /// They can appear in history before older mail that stays queued for
    /// the next turn, which preserves that mail's wake and receipt handling.
    pub(crate) async fn record_pending_agent_mail(
        &self,
        context: &TurnContext,
        turn: &ActiveTurn,
        save_attached_injections: bool,
    ) {
        let model_info = context.capture_current_model_info();
        let mut remaining_input = Vec::new();
        let pending_input = self
            .input_queue
            .take_grouped_pending_input(&turn.turn_state)
            .await;
        let pending_input = if save_attached_injections {
            // Suspension drops the in-memory queue when handing off to another worker.
            InputQueueEntry::flatten_mailbox_batch(pending_input)
        } else {
            pending_input
        };
        for entry in pending_input {
            match entry {
                InputQueueEntry {
                    input: TurnInput::ResponseItem(item),
                    additional_context,
                    ..
                } if matches!(item.item, ResponseItem::AgentMessage { .. }) => {
                    if let Some(additional_context) = additional_context {
                        record_delivered_additional_context(
                            self,
                            context,
                            &model_info,
                            &additional_context,
                        )
                        .await;
                    }
                    self.record_annotated_conversation_items(context, &model_info, vec![item])
                        .await;
                }
                InputQueueEntry {
                    input: TurnInput::InterAgentCommunication(communication),
                    ..
                } if communication.is_client_injection() => {
                    self.record_inter_agent_communication(context, &model_info, communication)
                        .await;
                }
                entry => remaining_input.push(entry),
            }
        }
        // Existing cleanup requeues native terminal results from this input.
        self.input_queue
            .extend_pending_input_for_turn_state(&turn.turn_state, remaining_input)
            .await;
        // Native injections not yet claimed by the task follow the recovery copies above.
        for communication in self.input_queue.take_mailbox_client_injections().await {
            self.record_inter_agent_communication(context, &model_info, communication)
                .await;
        }
    }

    pub(super) async fn cancel_running_task(
        self: &Arc<Self>,
        task: &mut RunningTask,
        cancellation: &TaskCancellation,
        publication: impl Future<Output = ()>,
    ) -> bool {
        let sub_id = task.turn_context.sub_id.clone();
        if task.cancellation_token.is_cancelled()
            && let TaskCancellation::Aborted(reason) = cancellation
        {
            publication.await;
            self.emit_turn_abort_lifecycle(
                reason.clone(),
                task.turn_context.extension_data.as_ref(),
            )
            .await;
            return false;
        }

        trace!(task_kind = ?task.kind, sub_id, "aborting running task");
        task.cancellation_token.cancel();
        let interrupt = async {
            if matches!(cancellation, TaskCancellation::Failed)
                || (matches!(
                    cancellation,
                    TaskCancellation::Aborted(TurnAbortReason::Interrupted)
                ) && task
                    .turn_context
                    .config
                    .features
                    .enabled(Feature::CodeModeInterrupt))
            {
                self.services
                    .code_mode_service
                    .interrupt_active_cells()
                    .await;
            }
            task.turn_context
                .turn_metadata_state
                .cancel_git_enrichment_task();
        };
        // Publication can hold the writer the task needs to drain completed tool results.
        // Give the task its full grace period once that writer is available.
        tokio::join!(interrupt, publication);
        let grace = Duration::from_millis(GRACEFULL_INTERRUPTION_TIMEOUT_MS);
        let joined = match tokio::time::timeout(grace, &mut task.handle).await {
            Ok(joined) => joined,
            Err(_) => {
                task.handle.abort();
                (&mut task.handle).await
            }
        };
        // A task may finish normally between the deadline and the abort.
        if let Err(error) = joined {
            warn!(%error, "task {sub_id} did not finish gracefully");
            let reason = if error.is_cancelled() {
                IncompleteReason::ForcedTeardown
            } else {
                IncompleteReason::Unclassified
            };
            task.turn_context
                .turn_timing_state
                .invalidate_critical_path(&[reason]);
        }

        true
    }

    async fn handle_task_abort(
        self: &Arc<Self>,
        mut task: RunningTask,
        reason: TurnAbortReason,
        active_turn: &ActiveTurn,
        error: Option<ErrorEvent>,
        record_interrupted_turn_marker: bool,
        publication: impl Future<Output = ()>,
    ) {
        let turn_state = active_turn.turn_state.as_ref();
        let finish_recording = active_turn
            .finishing
            .clone()
            .map(CancellationToken::drop_guard);
        if task.cancellation_token.is_cancelled() {
            drop(finish_recording);
            publication.await;
            self.emit_turn_abort_lifecycle(reason, task.turn_context.extension_data.as_ref())
                .await;
            return;
        }
        if !self
            .cancel_running_task(
                &mut task,
                &TaskCancellation::Aborted(reason.clone()),
                publication,
            )
            .await
        {
            return;
        }

        if let Err(error) = self
            .record_pending_initial_input(&task.turn_context, turn_state, Some(&reason))
            .await
        {
            self.send_event(
                &task.turn_context,
                EventMsg::Error(error.to_error_event(/*message_prefix*/ None)),
            )
            .await;
        }

        self.reject_realtime_handoffs_for_turn(&task.turn_context.sub_id)
            .await;

        task.task
            .abort(Arc::clone(self), Arc::clone(&task.turn_context))
            .await;

        if reason == TurnAbortReason::Interrupted {
            // Unpaused wake-mode interruption discards ordinary typed mail. Save its accepted
            // injections independently in that case, like suspension does.
            let save_attached_injections = !self.input_queue.wakeups_paused()
                && self.child_report_mode().await == Some(ChildReportMode::WakeOnReport);
            self.record_pending_agent_mail(
                &task.turn_context,
                active_turn,
                save_attached_injections,
            )
            .await;
            if record_interrupted_turn_marker {
                self.record_interrupted_turn_history(
                    &task.turn_context,
                    error
                        .as_ref()
                        .and_then(|error| error.codex_error_info.as_ref()),
                )
                .await;
            }
            self.flush_rollout_before_terminal_event().await;
            drop(finish_recording);
            run_turn_interrupt_hooks(self, &task.turn_context, turn_state).await;
        }

        let started_at = task
            .turn_context
            .turn_timing_state
            .started_at_unix_secs()
            .await;
        let (completed_at, duration_ms, profile) = task
            .turn_context
            .turn_timing_state
            .complete_profile_and_duration_ms()
            .await;
        crate::turn_timing::record_terminal_turn_profile(
            self.thread_id,
            &task.turn_context,
            &profile,
        );
        self.services
            .analytics_events_client
            .track_turn_profile(TurnProfileFact {
                turn_id: task.turn_context.sub_id.clone(),
                profile,
            });
        self.emit_turn_abort_lifecycle(reason.clone(), task.turn_context.extension_data.as_ref())
            .await;
        let event = EventMsg::TurnAborted(TurnAbortedEvent {
            root_turn_id: Some(task.turn_context.root_turn_id()),
            turn_id: Some(task.turn_context.sub_id.clone()),
            client_turn_id: task.turn_context.client_turn_id.clone(),
            reason,
            error,
            started_at,
            completed_at,
            duration_ms,
        });
        self.classify_wake_turn_end(task.turn_context.as_ref(), &event)
            .await;
        self.finish_turn_diff(&task.turn_context, &event).await;
        self.send_event(task.turn_context.as_ref(), event).await;
        // Regular items were flushed before this terminal event was appended; buffering
        // thread writers may not flush it without another explicit barrier.
        if let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout after emitting terminal turn event: {err}");
        }
        crate::thread_manager::FiniteWorkHold::release_turn(&task.turn_context);
    }
}

mod failure;

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
