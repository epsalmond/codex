//! Records prompts and queued input in delivery order after their submit hooks run.
//! A failed write must not discard unrelated input from a drained batch.

use crate::context::world_state::AdditionalContextState;
use crate::hook_runtime::inspect_pending_input;
use crate::hook_runtime::record_additional_contexts;
use crate::session::InputOrigin;
use crate::session::InputQueueEntry;
use crate::session::SubmittedAdditionalContext;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::items::TurnItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::AdditionalContextKind;
use codex_thread_store::PersistContext;
use codex_user_input::ResolvedUserInput;
use std::borrow::Cow;
use std::sync::Arc;
use tracing::instrument;
use uuid::Uuid;

#[derive(Debug)]
pub(crate) struct RecordedInputs {
    pub(super) blocked: bool,
    pub(crate) deferred_mail_sequence: Option<u64>,
}

#[derive(Clone, Copy)]
pub(crate) enum Recording {
    Live(PersistContext),
    Interrupted,
}

pub(crate) async fn run_hooks_and_record_input_entries(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    model_info: &ModelInfo,
    initial_input: Option<&[TurnInput]>,
    pending_input: &[InputQueueEntry],
    recording: Recording,
) -> CodexResult<RecordedInputs> {
    run_hooks_and_record_drained_inputs(
        sess,
        turn_context,
        model_info,
        initial_input,
        pending_input,
        recording,
        None,
    )
    .await
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_hooks_and_record_drained_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    model_info: &ModelInfo,
    initial_input: Option<&[TurnInput]>,
    pending_input: &[InputQueueEntry],
    recording: Recording,
    pending_turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
) -> CodexResult<RecordedInputs> {
    let interrupted = matches!(recording, Recording::Interrupted);
    let persist_context = match recording {
        Recording::Live(c) => c,
        Recording::Interrupted => PersistContext::Standard,
    };
    let mut deferred_mail_sequence = None;
    if (!interrupted || matches!(initial_input, Some([])))
        && let Some(pending) = turn_context.extension_data.get::<PendingToolContext>()
        && can_record_input(sess)
    {
        let sections = std::mem::take(&mut *pending.lock().await);
        for section in sections {
            let mut input = crate::context::world_state::WorldState::default();
            input.add_section(section);
            sess.record_input_world_state(turn_context, model_info, input)
                .await;
        }
    }
    // A started turn owns one initial submission; consume its context exactly once.
    let initial_context = turn_context
        .extension_data
        .remove::<SubmittedAdditionalContext>();
    // Cancellation can reach this path before Guardian's tools and context are
    // resolved. Only finalized evidence may enter reusable reviewer history.
    if !can_record_input(sess) {
        let input = initial_input
            .unwrap_or_default()
            .iter()
            .cloned()
            .chain(pending_input.iter().map(|entry| entry.input.clone()))
            .collect::<Vec<_>>();
        sess.return_coordinator_reports_to_mailbox(&input, pending_turn_state)
            .await;
        return recordable_inputs(
            sess,
            model_info,
            initial_input.unwrap_or_default(),
            pending_input,
            initial_context.as_deref(),
        )
        .next()
        .transpose()
        .map(|_| RecordedInputs {
            blocked: false,
            deferred_mail_sequence: None,
        });
    }
    // An empty original submission can deliver context by itself; missing input
    // means its original submission is no longer available for delivery.
    if matches!(initial_input, Some([]))
        && let Some(context) = initial_context.as_deref()
    {
        record_delivered_additional_context(sess, turn_context, model_info, context).await;
        // A scheduled turn can get its entire prompt from additional context.
        // WorldState can truncate long values or skip unchanged ones. Save the
        // full prompt on each turn so clients can show it alongside the reply
        // when they reload the conversation.
        if let Some(source) = sess.services.extensions.context_only_input_source()
            && let Some(entry) = context.0.get(source)
            && entry.kind == AdditionalContextKind::Untrusted
        {
            let item = TurnItem::FunctionCallOutput(FunctionCallOutputItem {
                id: Uuid::now_v7().to_string(),
                name: source.to_owned(),
                namespace: Some("agent".to_owned()),
                output: FunctionCallOutputBody::Text(entry.value.clone()),
                kind: Some(FunctionCallOutputKind::Automation),
                is_steer: false,
            });
            sess.emit_turn_item_started(turn_context, &item).await;
            sess.emit_turn_item_completed(turn_context, item).await;
        }
    }
    let initial_input = initial_input.unwrap_or_default();
    // A forced interrupt can drop the drained batch while a checkpoint is waiting.
    // Record hosted follow-ups and their injected corrections before that wait.
    let batch_hosted_mail = matches!(
        persist_context,
        PersistContext::TurnStart | PersistContext::SteeredUserInput
    )
        && turn_context.config.multi_agent_v2.disable_native_tools
        && initial_input
            .iter()
            .chain(pending_input.iter().map(|entry| &entry.input))
            .any(|input| matches!(
                input,
                TurnInput::ResponseItem(item) if matches!(item.item, ResponseItem::AgentMessage { .. })
            ));
    let mut checkpoint_agent_mail = false;
    let mut blocked_input = false;
    let mut accepted_user_input = false;
    let mut deferred_reports = Vec::new();
    let mut record_error = None;
    let mut filter_error = None;
    for input_item in recordable_inputs(
        sess,
        model_info,
        initial_input,
        pending_input,
        initial_context.as_deref(),
    ) {
        let (input_item, additional_context) = match input_item {
            Ok(item) => item,
            Err(error) => {
                filter_error = Some(error);
                break;
            }
        };
        let input_item = input_item.as_ref();
        if let Some(report_id) = Session::coordinator_report_id(input_item)
            && !sess.coordinator_report_is_current(report_id)
        {
            sess.input_queue
                .finish_unrecorded_mail(pending_turn_state, std::slice::from_ref(input_item), &[])
                .await;
            sess.services
                .local_agent_runtime
                .release_terminal_report_claim(report_id);
            sess.services
                .local_agent_runtime
                .discard_stale_terminal_report(report_id);
            continue;
        }
        let hook_outcome = inspect_pending_input(sess, turn_context, input_item, interrupted).await;
        let realtime_handoff_id = match input_item {
            TurnInput::UserInput { metadata, .. } => metadata.realtime_handoff_id,
            _ => None,
        };
        if hook_outcome.should_stop {
            if let Some(id) = realtime_handoff_id {
                sess.reject_realtime_handoff(id).await;
            }
            blocked_input = true;
            record_additional_contexts(sess, turn_context, hook_outcome.additional_contexts).await;
            if Session::coordinator_report_id(input_item).is_some()
                && let Some(input_item) = Session::deferred_coordinator_report(input_item)
            {
                deferred_reports.push(input_item);
            } else {
                sess.input_queue
                    .finish_unrecorded_mail(
                        pending_turn_state,
                        std::slice::from_ref(input_item),
                        &[],
                    )
                    .await;
            }
        } else {
            if let Some(context) = additional_context {
                record_delivered_additional_context(sess, turn_context, model_info, context).await;
            } else if !interrupted {
                sess.record_submission_context(turn_context, model_info, /*section*/ None)
                    .await;
            }
            if batch_hosted_mail && let TurnInput::InterAgentCommunication(mail) = input_item {
                // Recording consumes the drained batch's recovery copy, like `record_pending_input`.
                sess.record_inter_agent_communication_with_pending_input(
                    turn_context,
                    model_info,
                    mail.clone(),
                    pending_turn_state,
                )
                .await;
                record_additional_contexts(sess, turn_context, hook_outcome.additional_contexts)
                    .await;
                if let Some(report_id) = Session::coordinator_report_id(input_item) {
                    sess.mark_coordinator_report_recorded(report_id);
                }
                checkpoint_agent_mail = true;
                continue;
            }
            // Tool outputs retain their durability barrier, including in mixed input batches.
            let input_persist_context = if persist_context == PersistContext::SteeredUserInput
                && matches!(input_item, TurnInput::FunctionCallOutput { .. })
            {
                PersistContext::Standard
            } else {
                persist_context
            };
            let is_user_input =
                matches!(input_item, TurnInput::UserInput { content, .. } if !content.is_empty());
            let is_deferred_mail = persist_context == PersistContext::Standard
                && turn_context.config.multi_agent_v2.disable_native_tools
                && matches!(input_item, TurnInput::ResponseItem(item) if item.metadata.is_none() && super::inject::plaintext_agent_messages([&item.item]).is_some());
            let recorded = record_pending_input(
                sess,
                turn_context,
                model_info,
                input_item.clone(),
                hook_outcome.additional_contexts,
                input_persist_context,
                pending_turn_state,
            )
            .await;
            if let Err(error) = recorded {
                // The batch has left the queue. Persist its unrelated siblings before failing.
                record_error.get_or_insert(error);
            } else {
                if is_deferred_mail && let Ok(Some(sequence)) = recorded {
                    deferred_mail_sequence = Some(sequence);
                }
                accepted_user_input |= is_user_input;
                if let Some(report_id) = Session::coordinator_report_id(input_item) {
                    sess.mark_coordinator_report_recorded(report_id);
                }
            }
        }
    }
    if !deferred_reports.is_empty() {
        sess.input_queue
            .finish_unrecorded_mail(pending_turn_state, &deferred_reports, &deferred_reports)
            .await;
    }
    if checkpoint_agent_mail {
        sess.ensure_rollout_materialized(persist_context).await;
    }
    // The batch has left the input queue. Persist every accepted item before the
    // optional lookup can suspend this task long enough for an interrupt to abort it.
    if !interrupted && (!initial_input.is_empty() || !pending_input.is_empty()) {
        super::file_audio::resolve_pending(sess).await;
    }
    if let Some(error) = record_error {
        sess.conversation.stop_for_history_recovery().await;
        return Err(CodexErr::Io(error));
    }
    if let Some(error) = filter_error {
        return Err(error);
    }
    Ok(RecordedInputs {
        blocked: blocked_input && !accepted_user_input,
        deferred_mail_sequence,
    })
}

/// Returns the history sequence for an injected response item.
pub(super) async fn record_pending_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    model_info: &ModelInfo,
    pending_input: TurnInput,
    additional_contexts: Vec<codex_hooks::HookContext>,
    persist_context: PersistContext,
    pending_turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
) -> std::io::Result<Option<u64>> {
    let mut response_item_sequence = None;
    match pending_input {
        TurnInput::UserInput {
            content,
            client_id,
            metadata,
        } => {
            sess.record_user_prompt_and_emit_turn_item(
                turn_context.as_ref(),
                model_info,
                content.as_slice(),
                client_id,
                metadata,
                persist_context,
            )
            .await?;
        }
        // Raw steers can imitate any context wrapper and have no verified source.
        TurnInput::ResponseItem(item) => {
            response_item_sequence = Some(
                sess.record_input_item(turn_context, model_info, item, InputOrigin::UNKNOWN)
                    .await?,
            );
        }
        TurnInput::FunctionCallOutput {
            item,
            kind,
            is_steer,
        } => {
            sess.record_input_item(turn_context, model_info, item.clone(), InputOrigin::UNKNOWN)
                .await?;
            if let ResponseItem::FunctionCallOutput {
                id: Some(id),
                name: Some(name),
                namespace,
                output,
                ..
            } = item.item
            {
                let item = TurnItem::FunctionCallOutput(FunctionCallOutputItem {
                    id: id.to_string(),
                    name,
                    namespace,
                    output: output.body,
                    kind,
                    is_steer,
                });
                sess.emit_turn_item_started(turn_context, &item).await;
                sess.emit_turn_item_completed(turn_context, item).await;
            }
            sess.ensure_rollout_materialized(persist_context).await;
        }
        TurnInput::InterAgentCommunication(communication) => {
            sess.record_inter_agent_communication_with_pending_input(
                turn_context,
                model_info,
                communication,
                pending_turn_state,
            )
            .await;
            sess.ensure_rollout_materialized(persist_context).await;
        }
    }
    record_additional_contexts(sess, turn_context, additional_contexts).await;
    Ok(response_item_sequence)
}

pub(crate) async fn record_delivered_additional_context(
    sess: &Session,
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    context: &SubmittedAdditionalContext,
) {
    let section = AdditionalContextState::new(
        &context.0,
        sess.enabled(Feature::UntrustedAsToolOutput),
        &turn_context.session_telemetry,
        &sess.context_ids,
    );
    sess.record_submission_context(turn_context, model_info, Some(section))
        .await;
}

pub(super) type PendingToolContext = tokio::sync::Mutex<Vec<AdditionalContextState>>;

/// Yields usable input with its context in order, then reports unsupported audio after valid siblings can be recorded.
fn recordable_inputs<'a>(
    sess: &Session,
    model_info: &ModelInfo,
    initial_input: &'a [TurnInput],
    pending_input: &'a [InputQueueEntry],
    initial_context: Option<&'a SubmittedAdditionalContext>,
) -> impl Iterator<Item = CodexResult<(Cow<'a, TurnInput>, Option<&'a SubmittedAdditionalContext>)>>
{
    let input = initial_input
        .iter()
        .enumerate()
        .map(move |(index, item)| (item, initial_context.filter(|_| index == 0)))
        .chain(pending_input.iter().map(InputQueueEntry::input_and_context));
    let rejected_audio = !model_info.input_modalities.contains(&InputModality::Audio)
        && input
            .clone()
            .any(|(item, _)| turn_input_has_uploaded_audio_file(item));
    let can_record = can_record_input(sess);
    input
        .filter_map(move |(item, context)| {
            if !can_record {
                return None;
            }
            let mut item = Cow::Borrowed(item);
            if rejected_audio
                && turn_input_has_uploaded_audio_file(&item)
                && let TurnInput::UserInput { content, .. } = item.to_mut()
            {
                content.retain(|part| !part.is_uploaded_audio_file());
                if content.is_empty() {
                    return None;
                }
            }
            Some(Ok((item, context)))
        })
        .chain(rejected_audio.then(|| Err(unsupported_uploaded_audio_error())))
}

pub(super) fn can_record_input(sess: &Session) -> bool {
    // Only finalized evidence may enter reusable Guardian history.
    sess.services
        .thread_extension_data
        .get::<crate::guardian::PendingReviewContext>()
        .is_none()
}

pub(super) fn turn_input_has_uploaded_audio_file(input: &TurnInput) -> bool {
    matches!(input, TurnInput::UserInput { content, .. } if content.iter().any(ResolvedUserInput::is_uploaded_audio_file))
}

pub(super) fn unsupported_uploaded_audio_error() -> CodexErr {
    CodexErr::UnsupportedOperation(
        "The selected model does not support uploaded audio. Choose an audio-capable model or remove the attachment.".to_string(),
    )
}
