use std::sync::Arc;

use super::Buffer;
use super::Emitter;
use super::TRAILING_OUTPUT_GRACE;
use super::exit_watcher;
use super::start_streaming_output;
use super::utf8_boundary;
use crate::session::tests::make_session_and_context_with_rx;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::OutputBuffers;
use crate::unified_exec::process::UnifiedExecProcess;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandOutputDeltaEvent;
use codex_protocol::protocol::ExecOutputStream;
use codex_sandboxing::SandboxType;

use pretty_assertions::assert_eq;
use tokio::time::Duration;
use tokio::time::Instant;

pub(crate) struct StreamingOutputHarness {
    pub(crate) process: Arc<UnifiedExecProcess>,
    pub(crate) stdout_tx: tokio::sync::broadcast::Sender<Vec<u8>>,
    pub(crate) exit_tx: tokio::sync::oneshot::Sender<i32>,
    pub(crate) output_buffer: Arc<tokio::sync::Mutex<OutputBuffers>>,
    pub(crate) context: UnifiedExecContext,
    pub(crate) rx_event: async_channel::Receiver<Event>,
}

/// Call after the terminal event gate is entered, when the watcher owns this lock.
pub(crate) async fn wait_for_exit_watcher(process: &UnifiedExecProcess) {
    let _guard = process.interaction_lock().lock_owned().await;
}

async fn streaming_output_harness() -> anyhow::Result<StreamingOutputHarness> {
    let (session, turn, rx_event) = make_session_and_context_with_rx().await;
    let context = UnifiedExecContext::new(
        session,
        crate::session::step_context::StepContext::for_test(turn),
        tokio_util::sync::CancellationToken::new(),
        "streaming-output-test".to_string(),
    );
    streaming_output_harness_with_context(context, rx_event).await
}

pub(crate) async fn streaming_output_harness_with_context(
    context: UnifiedExecContext,
    rx_event: async_channel::Receiver<Event>,
) -> anyhow::Result<StreamingOutputHarness> {
    let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let (stdout_tx, stdout_rx) = tokio::sync::broadcast::channel::<Vec<u8>>(8);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();
    let spawned = codex_utils_pty::spawn_from_driver(codex_utils_pty::ProcessDriver {
        writer_tx,
        stdout_rx,
        stderr_rx: None,
        exit_rx,
        terminator: None,
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });
    let process = Arc::new(UnifiedExecProcess::from_spawned(spawned, SandboxType::None));
    let output_buffer = Arc::clone(&process.output_handles().output_buffer);

    Ok(StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        output_buffer,
        context,
        rx_event,
    })
}

#[test_case::test_case(true; "exit_during_verification")]
#[test_case::test_case(false; "timeout_after_verification")]
#[tokio::test]
async fn steer_does_not_resume_one_shot_timeout(exits_during_review: bool) -> anyhow::Result<()> {
    let StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        context,
        ..
    } = streaming_output_harness().await?;
    let elicitations = &context.session.services.elicitations;
    tokio::time::pause();
    let budget = Duration::from_secs(10);
    let spent = Duration::from_secs(4);
    let collect = UnifiedExecProcessManager::collect_one_shot_output(
        &process,
        Some(elicitations.tool_results.subscribe()),
        elicitations.command_timeouts.subscribe(),
        Instant::now() + budget,
    );
    tokio::pin!(collect);
    assert!(futures::poll!(&mut collect).is_pending());
    tokio::time::advance(spent).await;

    let review = elicitations.register_retained();
    assert!(futures::poll!(&mut collect).is_pending());
    let _steer = elicitations.on_user_steer(&Arc::default());
    // Let the original collection deadline pass with verification still pending.
    assert!(
        tokio::time::timeout(budget * 2, &mut collect)
            .await
            .is_err()
    );
    assert!(!process.has_exited());

    if exits_during_review {
        stdout_tx.send(b"done".to_vec())?;
        drop(stdout_tx);
        exit_tx.send(0).expect("command should still be running");
        let output = tokio::time::timeout(budget, collect).await?;
        assert_eq!(output.to_bytes(), b"done");
        assert_eq!(process.exit_code(), Some(0));
    } else {
        drop(review);
        let resumed = Instant::now();
        // Confirmed termination waits for the native exit, so acknowledge it once the timeout
        // asks the process to stop.
        let acknowledge_exit = async {
            while !process.termination_requested() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            exit_tx.send(0).expect("command should still be running");
        };
        let (collected, ()) = tokio::join!(tokio::time::timeout(budget, collect), acknowledge_exit);
        collected?;
        assert!(resumed.elapsed() >= budget - spent);
        assert_eq!(process.exit_code(), Some(124));
    }
    Ok(())
}

#[test_case::test_case(b""; "no_late_output")]
#[test_case::test_case(b"late\n"; "with_late_output")]
#[tokio::test]
async fn completed_output_preserves_bytes_before_subscription(
    late_output: &[u8],
) -> anyhow::Result<()> {
    let StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        output_buffer,
        context,
        rx_event,
    } = streaming_output_harness().await?;

    let collected = process.output_handles().output_notify.notified();
    tokio::pin!(collected);
    collected.as_mut().enable();
    stdout_tx.send(b"early\n".to_vec())?;
    collected.await;

    let model_output = UnifiedExecProcessManager::collect_output_until_deadline(
        process.output_handles(),
        /*pause_state*/ None,
        Instant::now(),
    )
    .await;
    assert_eq!(model_output.to_bytes(), b"early\n");

    start_streaming_output(&process, &context);
    #[allow(deprecated)]
    let cwd = context.step_context.turn.cwd.clone().into();
    tokio::spawn(exit_watcher(
        Arc::clone(&process),
        &context,
        vec!["proof".to_string()],
        cwd,
        /*process_id*/ 123,
        /*plugin_attribution*/ None,
        output_buffer,
        Instant::now(),
        /*network_denial_monitor*/ None,
        /*publication*/ None,
        /*plugin_metrics_sidecar*/ None,
        /*completion_publisher*/ None,
        /*registration*/ None,
    ));
    stdout_tx.send(late_output.to_vec())?;
    drop(stdout_tx);
    exit_tx.send(0).expect("send exit");

    let item = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let EventMsg::ItemCompleted(completed) = rx_event.recv().await?.msg
                && let TurnItem::CommandExecution(item) = completed.item
            {
                return Ok::<_, async_channel::RecvError>(item);
            }
        }
    })
    .await??;
    let expected_output = String::from_utf8([b"early\n".as_slice(), late_output].concat())?;
    assert_eq!(
        (item.status, item.exit_code, item.aggregated_output),
        (
            CommandExecutionStatus::Completed,
            Some(0),
            Some(expected_output)
        )
    );
    Ok(())
}

#[tokio::test]
async fn streaming_output_preserves_multibyte_characters_across_chunks() -> anyhow::Result<()> {
    let StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        output_buffer,
        rx_event,
        context,
    } = streaming_output_harness().await?;
    start_streaming_output(&process, &context);
    let output_drained = process.output_drained_notify();
    let drained = output_drained.notified();
    tokio::pin!(drained);

    stdout_tx.send(vec![0xc3]).expect("send UTF-8 lead byte");
    stdout_tx
        .send(vec![0xa9])
        .expect("send UTF-8 continuation byte");
    drop(stdout_tx);
    exit_tx.send(0).expect("send exit");
    (&mut drained).await;

    let event = rx_event.recv().await.expect("receive output delta");
    let EventMsg::ExecCommandOutputDelta(delta) = event.msg else {
        panic!("expected ExecCommandOutputDelta");
    };
    assert_eq!(
        delta,
        ExecCommandOutputDeltaEvent {
            call_id: "streaming-output-test".to_string(),
            stream: ExecOutputStream::Stdout,
            chunk: "é".as_bytes().to_vec(),
        }
    );
    assert_eq!(
        output_buffer
            .lock()
            .await
            .transcript
            .to_bytes_with_omission_marker(),
        "é".as_bytes()
    );
    assert!(rx_event.try_recv().is_err());

    Ok(())
}

#[tokio::test]
async fn streaming_output_finishes_on_close_without_waiting_for_grace() -> anyhow::Result<()> {
    let StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        output_buffer,
        context,
        ..
    } = streaming_output_harness().await?;
    start_streaming_output(&process, &context);
    let output_drained = process.output_drained_notify();
    let drained = output_drained.notified();
    tokio::pin!(drained);

    tokio::time::pause();
    let exited_at = Instant::now();
    exit_tx.send(0).expect("send exit");
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        stdout_tx
            .send(b"LATE-OUTPUT-MARKER\xc3".to_vec())
            .expect("send late output");
    });

    (&mut drained).await;
    let elapsed = Instant::now().saturating_duration_since(exited_at);
    tokio::time::resume();

    assert!(
        elapsed >= Duration::from_millis(50) && elapsed < TRAILING_OUTPUT_GRACE,
        "output close should finish before the grace fallback: {elapsed:?}"
    );
    assert_eq!(
        output_buffer
            .lock()
            .await
            .transcript
            .to_bytes_with_omission_marker(),
        b"LATE-OUTPUT-MARKER\xc3"
    );

    Ok(())
}

#[tokio::test]
async fn streaming_output_keeps_grace_as_fallback_without_close() -> anyhow::Result<()> {
    let StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        output_buffer,
        rx_event,
        context,
    } = streaming_output_harness().await?;
    start_streaming_output(&process, &context);
    let output_drained = process.output_drained_notify();
    let drained = output_drained.notified();
    tokio::pin!(drained);

    tokio::time::pause();
    let exited_at = Instant::now();
    stdout_tx.send(vec![0xc3]).expect("send UTF-8 lead byte");
    exit_tx.send(0).expect("send exit");
    process.cancellation_token().cancelled().await;
    (&mut drained).await;
    let elapsed = Instant::now().saturating_duration_since(exited_at);
    tokio::time::resume();

    assert!(
        elapsed >= TRAILING_OUTPUT_GRACE
            && elapsed <= TRAILING_OUTPUT_GRACE + Duration::from_millis(10),
        "missing output close should use the grace fallback: {elapsed:?}"
    );
    assert_eq!(
        output_buffer
            .lock()
            .await
            .transcript
            .to_bytes_with_omission_marker(),
        vec![0xc3]
    );
    let event = rx_event.try_recv().expect("receive final output delta");
    let EventMsg::ExecCommandOutputDelta(delta) = event.msg else {
        panic!("expected ExecCommandOutputDelta");
    };
    assert_eq!(
        delta,
        ExecCommandOutputDeltaEvent {
            call_id: "streaming-output-test".to_string(),
            stream: ExecOutputStream::Stdout,
            chunk: vec![0xc3],
        }
    );
    assert!(rx_event.try_recv().is_err());

    Ok(())
}

#[tokio::test]
async fn exit_watcher_waits_for_late_network_denial_before_classifying_end() -> anyhow::Result<()> {
    let StreamingOutputHarness {
        mut process,
        stdout_tx,
        exit_tx,
        output_buffer,
        mut context,
        rx_event,
    } = streaming_output_harness().await?;
    Arc::get_mut(&mut process)
        .expect("unshared test process")
        .executor_environment_id = Some("at-launch".to_string());
    start_streaming_output(&process, &context);

    tokio::time::pause();
    let process_for_late_denial = Arc::clone(&process);
    let (late_denial_armed_tx, late_denial_armed_rx) = tokio::sync::oneshot::channel();
    let network_denial_monitor = tokio::spawn(async move {
        let sleep = tokio::time::sleep(Duration::from_millis(10));
        tokio::pin!(sleep);
        late_denial_armed_tx.send(()).expect("arm late denial");
        sleep.await;
        process_for_late_denial.fail_and_terminate("LATE_DENIAL".to_string());
    });
    late_denial_armed_rx.await.expect("late denial armed");

    #[allow(deprecated)]
    let cwd = context.step_context.turn.cwd.clone().into();
    let step = Arc::get_mut(&mut context.step_context).expect("unshared test step");
    let model_info = Arc::make_mut(&mut Arc::make_mut(&mut step.settings).model_info);
    model_info.truncation_policy = codex_protocol::openai_models::TruncationPolicyConfig {
        mode: codex_protocol::openai_models::TruncationMode::Bytes,
        limit: 4,
    };
    tokio::spawn(exit_watcher(
        Arc::clone(&process),
        &context,
        vec!["proof".to_string()],
        cwd,
        /*process_id*/ 123,
        /*plugin_attribution*/ None,
        output_buffer,
        Instant::now(),
        Some(network_denial_monitor),
        /*publication*/ None,
        /*plugin_metrics_sidecar*/ None,
        /*completion_publisher*/ None,
        /*registration*/ None,
    ));

    let exited_at = Instant::now();
    exit_tx.send(0).expect("send exit");
    drop(stdout_tx);

    let event = rx_event.recv().await.expect("command end event");
    let elapsed = Instant::now().saturating_duration_since(exited_at);
    tokio::time::resume();
    let EventMsg::ItemCompleted(completed) = event.msg else {
        panic!("expected ItemCompleted");
    };
    let TurnItem::CommandExecution(item) = completed.item else {
        panic!("expected CommandExecution");
    };
    assert_eq!(
        (
            item.status,
            item.exit_code,
            item.aggregated_output.as_deref()
        ),
        (
            CommandExecutionStatus::Failed,
            Some(-1),
            Some("LATE_DENIAL")
        )
    );
    assert_eq!(item.executor_environment_id.as_deref(), Some("at-launch"));
    assert!(
        elapsed >= Duration::from_millis(10) && elapsed < TRAILING_OUTPUT_GRACE,
        "completion should wait for denial without falling back to the output grace: {elapsed:?}"
    );

    Ok(())
}

#[test]
fn utf8_boundary_preserves_complete_characters() {
    assert_eq!(utf8_boundary(b"hello"), 5);

    let bytes = "ééé".as_bytes();
    assert_eq!(utf8_boundary(&bytes[..3]), 2);

    let bytes = "😀".as_bytes();
    assert_eq!(utf8_boundary(bytes), bytes.len());
    for len in 1..bytes.len() {
        assert_eq!(utf8_boundary(&bytes[..len]), 0);
    }
    assert_eq!(utf8_boundary(&[0xf0, 0x9f, 0x98, 0x80, 0xc3]), 4);
}

#[test]
fn utf8_boundary_batches_malformed_output() {
    assert_eq!(utf8_boundary(&[0xff, b'a', b'b']), 3);
    assert_eq!(utf8_boundary(&[0xff, 0xc3]), 1);
    assert_eq!(utf8_boundary(&[0xff, 0xc3, 0xa9]), 3);
    assert_eq!(utf8_boundary(&[0xe0, 0x80]), 2);

    assert_eq!(utf8_boundary(b"a\xffbbb"), 5);
}

#[tokio::test]
async fn streaming_output_bounds_invalid_bytes() {
    let (session, turn, rx_event) = make_session_and_context_with_rx().await;
    let mut output = Buffer::<8> {
        pending: Vec::new(),
        emitter: Emitter {
            remaining_deltas: 2,
            session: Arc::downgrade(&session),
            turn,
            call_id: "bounded-output-test".to_string(),
        },
    };

    // The first frame splits 😀; the last allowed frame leaves é incomplete.
    let bytes = b"\xff\xff\xff\xff\xff\xff\xf0\x9f\x98\x80\xff\xff\xff\xc3\xa9";
    output.push(bytes.to_vec()).await;
    output.push(vec![0xfe, 0xfe]).await;
    output.finish().await;

    let mut chunks = Vec::new();
    while let Ok(event) = rx_event.try_recv() {
        let EventMsg::ExecCommandOutputDelta(delta) = event.msg else {
            panic!("expected ExecCommandOutputDelta");
        };
        chunks.push(delta.chunk);
    }
    assert_eq!(
        chunks,
        vec![
            b"\xff\xff\xff\xff\xff\xff".to_vec(),
            b"\xf0\x9f\x98\x80\xff\xff\xff".to_vec(),
        ]
    );
}

#[tokio::test]
async fn native_watcher_retains_registration_through_terminal_output_and_end_event()
-> anyhow::Result<()> {
    use crate::agent::control::WorkKind;
    for kind in [WorkKind::Task, WorkKind::Service] {
        let StreamingOutputHarness {
            process,
            stdout_tx,
            exit_tx,
            output_buffer,
            context,
            rx_event,
        } = streaming_output_harness().await?;
        let runtime = &context.session.services.local_agent_runtime;
        let observation = runtime.work_observation();
        let (_, mut changes) = observation.subscribe();
        let registration = runtime
            .reserve_owned_work(
                &context.session,
                &context.step_context.turn,
                &context.call_id,
                kind,
                None,
            )
            .expect("registration");
        registration.mark_started();
        registration.mark_yielded(false);
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let terminal_monitor = tokio::spawn(async move {
            let _ = finish_rx.await;
        });
        start_streaming_output(&process, &context);
        #[allow(deprecated)]
        let cwd = context.step_context.turn.cwd.clone().into();
        tokio::spawn(exit_watcher(
            Arc::clone(&process),
            &context,
            vec!["registered-process".into()],
            cwd,
            123,
            None,
            output_buffer,
            Instant::now(),
            Some(terminal_monitor),
            /*publication*/ None,
            None,
            None,
            Some(registration),
        ));
        stdout_tx.send(b"LAST-TERMINAL-OUTPUT".to_vec())?;
        drop(stdout_tx);
        exit_tx.send(0).expect("native exit");
        process.cancellation_token().cancelled().await;
        let output = rx_event.recv().await?;
        assert!(matches!(output.msg, EventMsg::ExecCommandOutputDelta(_)));
        // Terminal event classification remains behind the explicit monitor gate.
        assert!(runtime.has_live_owned_work(context.session.thread_id()));
        assert_eq!(
            observation.snapshot().running_finite_work,
            usize::from(kind == WorkKind::Task)
        );
        finish_tx.send(()).expect("finish terminal event work");
        let end = rx_event.recv().await?;
        assert!(matches!(end.msg, EventMsg::ItemCompleted(_)));
        while runtime.has_live_owned_work(context.session.thread_id()) {
            changes.changed().await?;
        }
        assert_eq!(observation.snapshot().running_finite_work, 0);
    }
    Ok(())
}

#[tokio::test]
async fn native_observers_do_not_pin_session_while_service_is_running() -> anyhow::Result<()> {
    let StreamingOutputHarness {
        process,
        stdout_tx,
        exit_tx,
        output_buffer,
        context,
        ..
    } = streaming_output_harness().await?;
    let session = Arc::downgrade(&context.session);
    start_streaming_output(&process, &context);
    #[allow(deprecated)]
    let cwd = context.step_context.turn.cwd.clone().into();
    tokio::spawn(exit_watcher(
        Arc::clone(&process),
        &context,
        vec!["service".into()],
        cwd,
        123,
        None,
        output_buffer,
        Instant::now(),
        None,
        /*publication*/ None,
        None,
        None,
        None,
    ));
    drop(context);
    assert!(session.upgrade().is_none());
    drop(stdout_tx);
    exit_tx.send(0).expect("service native exit");
    Ok(())
}
