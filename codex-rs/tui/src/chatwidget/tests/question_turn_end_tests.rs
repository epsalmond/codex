//! Successful turns keep the async editor usable; failures and interrupts recover question drafts.

use super::*;
use crate::bottom_pane::QueuedInputAction;
use codex_app_server_protocol::AgentMessageDelivery;
use codex_app_server_protocol::ThreadItem;
use codex_context_fragments::AnsweredQuestion;
use codex_context_fragments::ContextualUserFragment;
use codex_protocol::items::AsyncUserInputQuestion;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;

fn questions(chat: &mut ChatWidget, message_id: &str, title: &str) {
    chat.add_async_questions(
        message_id,
        &[AsyncUserInputQuestion {
            title: title.into(),
            options: None,
        }],
    );
}

fn question_message(id: &str, titles: &[&str]) -> AppServerThreadItemPayload {
    AppServerThreadItemPayload::AgentMessage {
        file_environment: None,
        moderation: None,
        id: id.into(),
        text: titles.join("\n\n"),
        phase: Some(MessagePhase::FinalAnswer),
        memory_citation: None,
        delivery: Some(AgentMessageDelivery::Async),
        questions: Some(
            titles
                .iter()
                .map(|title| AsyncUserInputQuestion {
                    title: (*title).into(),
                    options: None,
                })
                .collect(),
        ),
    }
}

fn handle_turn_failed(chat: &mut ChatWidget, turn_id: &str) {
    chat.handle_server_notification(
        ServerNotification::TurnCompleted(TurnCompletedNotification {
            context_usage: None,
            thread_id: chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
            turn: app_server_turn(
                turn_id,
                AppServerTurnStatus::Failed,
                /*duration_ms*/ None,
                /*error*/ None,
            ),
        }),
        /*replay_kind*/ None,
    );
}

#[tokio::test]
async fn completed_turn_keeps_questions_answerable_without_touching_main_draft() {
    for answer_started in [false, true] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.bottom_pane
            .set_composer_text("main draft".into(), Vec::new(), Vec::new());
        handle_turn_started(&mut chat, "turn");
        chat.handle_server_notification(
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                "thread".into(),
                "turn".into(),
                question_message("question", &["Which way?"]),
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 0,
            )),
            /*replay_kind*/ None,
        );
        let open = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        if answer_started {
            chat.handle_key_event(open);
            chat.bottom_pane.handle_paste("This way".into());
        }

        handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
        assert!(!chat.bottom_pane.is_task_running());
        assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 1);
        assert_eq!(chat.bottom_pane.question_editor().expanded, answer_started);
        assert!(ops.try_recv().is_err());

        if !answer_started {
            chat.handle_key_event(open);
            chat.bottom_pane.handle_paste("This way".into());
        }
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        let Op::UserTurn { items, .. } = ops.try_recv().unwrap() else {
            panic!("expected a new user turn for the async reply");
        };
        let replies = crate::async_question_reply::parse_input(&items).unwrap();
        assert_eq!(
            replies,
            [crate::async_question_reply::AsyncQuestionReply {
                question_item_id: r#"["request_user_input_async","question",0]"#.into(),
                question: "Which way?".into(),
                answer: "This way".into(),
            }]
        );
        assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 0);
        assert_eq!(chat.bottom_pane.composer_text(), "main draft");
        assert_ne!(
            chat.desired_program_status(),
            crate::terminal_program_status::ProgramStatus::Blocked(
                crate::terminal_program_status::ProgramStatusKind::Question,
            )
        );
    }
}

#[tokio::test]
async fn completed_turn_reconnect_keeps_local_questions_and_reconciles_remote_answers() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn");
    let local = question_message("local", &["Which way?", "Any details?"]);
    chat.handle_thread_item(local.clone(), "turn".into(), ThreadItemRenderSource::Live);
    let open = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    chat.handle_key_event(open);
    chat.bottom_pane.handle_paste("unsent first draft".into());
    chat.handle_key_event(open);
    chat.bottom_pane.handle_paste("local draft".into());
    chat.hold_cloud_input();
    let mut turn = app_server_turn(
        "turn",
        AppServerTurnStatus::Completed,
        /*duration_ms*/ None,
        /*error*/ None,
    );
    turn.items = vec![
        ThreadItem::untimed(local),
        ThreadItem::untimed(question_message("history-only", &["Other question?"])),
        ThreadItem::untimed(AppServerThreadItemPayload::UserMessage {
            id: "reply".into(),
            client_id: None,
            content: vec![UserInput::Text {
                text: AnsweredQuestion::new(
                    r#"["request_user_input_async","local",0]"#,
                    "Which way?",
                    "From another client",
                )
                .render()
                .expect_text(),
                text_elements: Vec::new(),
            }],
        }),
    ];
    let (mut fresh, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    fresh.replay_thread_turns(vec![turn.clone()], ReplayKind::ResumeInitialMessages);
    assert_eq!(fresh.bottom_pane.question_editor().unanswered_count(), 0);
    assert!(fresh.pending_notification.is_none());

    chat.prepare_automatic_question_recovery(std::slice::from_ref(&turn));
    chat.replay_cloud_recovery(
        vec![turn],
        Some("turn"),
        &std::collections::HashSet::from(["local".into()]),
        &CloudReplayCorrections::default(),
        /*active_turn*/ None,
    );
    assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 1);
    assert_eq!(
        chat.bottom_pane.composer_text(),
        "> Which way?\n\nunsent first draft"
    );
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("local draft"));
    chat.thread_stream_disconnected = false;
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let Op::UserTurn { items, .. } = ops.try_recv().unwrap() else {
        panic!("expected a new user turn for the retained question");
    };
    let replies = crate::async_question_reply::parse_input(&items).unwrap();
    assert_eq!(
        replies[0].question_item_id,
        r#"["request_user_input_async","local",1]"#
    );
    assert_eq!(replies[0].answer, "local draft");
}

#[tokio::test]
async fn cloud_reconnect_restores_missed_questions_only_from_the_attached_completed_turn() {
    for still_latest in [false, true] {
        let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        handle_turn_started(&mut chat, "turn");
        let skipped = question_message("skipped", &["Already dismissed?"]);
        chat.handle_thread_item(skipped.clone(), "turn".into(), ThreadItemRenderSource::Live);
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.handle_key_event(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL));
        chat.hold_cloud_input();
        let completed_turn = |id| {
            app_server_turn(
                id,
                AppServerTurnStatus::Completed,
                /*duration_ms*/ None,
                /*error*/ None,
            )
        };
        let mut attached = completed_turn("turn");
        attached.items = vec![
            ThreadItem::untimed(question_message("superseded", &["Earlier question?"])),
            ThreadItem::untimed(AppServerThreadItemPayload::UserMessage {
                id: "ordinary-prompt".into(),
                client_id: None,
                content: vec![UserInput::Text {
                    text: "Switch topics".into(),
                    text_elements: Vec::new(),
                }],
            }),
            ThreadItem::untimed(skipped),
            ThreadItem::untimed(question_message("missed", &["Question from the outage?"])),
        ];
        let mut unrelated = completed_turn("unrelated");
        unrelated.items = vec![ThreadItem::untimed(question_message(
            "unrelated-question",
            &["From an unrelated turn?"],
        ))];
        let turns = if still_latest {
            vec![unrelated, attached]
        } else {
            vec![attached, unrelated]
        };
        chat.prepare_automatic_question_recovery(&turns);
        chat.replay_cloud_recovery(
            turns,
            Some("turn"),
            &std::collections::HashSet::from(["skipped".into()]),
            &CloudReplayCorrections::default(),
            Some("turn"),
        );
        assert_eq!(
            chat.bottom_pane.question_editor().unanswered_count(),
            usize::from(still_latest)
        );
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(
            render_bottom_popup(&chat, /*width*/ 80).contains("Question from the outage?"),
            still_latest
        );
    }
}

#[tokio::test]
async fn cloud_reconnect_restores_questions_from_a_turn_admitted_before_its_stream_start() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.turn_lifecycle.admitted_turn_id = Some("admitted".into());
    chat.update_task_running_state();
    chat.hold_cloud_input();

    let mut turn = app_server_turn(
        "admitted",
        AppServerTurnStatus::Completed,
        /*duration_ms*/ None,
        /*error*/ None,
    );
    let mut question = ThreadItem::untimed(question_message("missed", &["Which way?"]));
    question.completed_at_ms = Some(1);
    turn.items.push(question);

    chat.prepare_automatic_question_recovery(std::slice::from_ref(&turn));
    chat.replay_cloud_recovery(
        vec![turn],
        /*latest*/ None,
        &Default::default(),
        &CloudReplayCorrections::default(),
        /*active_turn*/ None,
    );
    assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 1);

    chat.thread_stream_disconnected = false;
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.bottom_pane.handle_paste("This way".into());
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let Op::UserTurn { items, .. } = ops.try_recv().unwrap() else {
        panic!("expected a new user turn for the recovered question");
    };
    assert_eq!(
        crate::async_question_reply::parse_input(&items).unwrap(),
        [crate::async_question_reply::AsyncQuestionReply {
            question_item_id: r#"["request_user_input_async","missed",0]"#.into(),
            question: "Which way?".into(),
            answer: "This way".into(),
        }]
    );
}

#[tokio::test]
async fn question_turn_end_escapes_command_drafts_before_submission() {
    for (draft, escaped, queued_action) in [
        ("!echo partial", "\\!echo partial", QueuedInputAction::Plain),
        (
            "  !echo partial",
            "  !echo partial",
            QueuedInputAction::Literal,
        ),
        ("/", "\\/", QueuedInputAction::Plain),
        ("/diff", "\\/diff", QueuedInputAction::Plain),
        ("\t/diff", "\t\\/diff", QueuedInputAction::Plain),
        (" /diff", " /diff", QueuedInputAction::Plain),
        ("/tmp/file", "/tmp/file", QueuedInputAction::ParseSlash),
        ("\\/diff", "\\/diff", QueuedInputAction::Plain),
    ] {
        for queued in [false, true] {
            let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
            chat.thread_id = Some(ThreadId::new());
            chat.show_welcome_banner = false;
            handle_turn_started(&mut chat, "turn");
            questions(&mut chat, "question", "Which way?");
            chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
            chat.bottom_pane.handle_paste("answer".into());
            chat.bottom_pane
                .set_composer_text(draft.into(), Vec::new(), Vec::new());

            handle_turn_failed(&mut chat, "turn");
            let expected = format!("{escaped}\n\n> Which way?\n\nanswer");
            let submitted_text = expected.trim().to_string();
            assert_eq!(chat.bottom_pane.composer_text(), expected);
            if draft == "!echo partial" && !queued {
                insta::assert_snapshot!(
                    "question_turn_end_escaped_shell_command",
                    normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
                );
            }

            if queued {
                chat.on_task_started();
                chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
                let queued_message = chat.input_queue.queued_user_messages.front().unwrap();
                assert_eq!(queued_message.text, submitted_text);
                assert_eq!(queued_message.action, queued_action);
                assert!(ops.try_recv().is_err());
            } else {
                chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
                let Op::UserTurn { items, .. } = ops.try_recv().unwrap() else {
                    panic!("expected user turn");
                };
                assert_eq!(
                    items,
                    vec![UserInput::Text {
                        text: submitted_text,
                        text_elements: Vec::new(),
                    }]
                );
            }
        }
    }
}

#[tokio::test]
async fn question_turn_end_appends_open_drafts_in_order_once() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.show_welcome_banner = false;
    handle_turn_started(&mut chat, "turn");
    chat.bottom_pane
        .record_replayed_user_message_history(crate::bottom_pane::HistoryEntry::new(
            "Earlier answer".into(),
        ));
    let element = TextElement::new((0..5).into(), Some("$tool".into()));
    chat.bottom_pane.set_composer_text(
        "$tool existing draft".into(),
        vec![element.clone()],
        Vec::new(),
    );
    chat.bottom_pane.set_composer_cursor(/*cursor*/ 0);
    questions(&mut chat, "first", "Which style?");
    questions(&mut chat, "second", "What budget?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.bottom_pane.handle_paste("  Over-ear  ".into());
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.bottom_pane.handle_paste("Under 250".into());
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    chat.handle_key_event(KeyEvent::from(KeyCode::Char('e')));

    let recovered =
        "$tool existing draft\n\n> Which style?\n\nOver-ear\n\n> What budget?\n\nUnder 250";
    handle_turn_failed(&mut chat, "ended-turn");
    assert_eq!(
        (
            chat.bottom_pane.composer_text(),
            chat.bottom_pane.composer_text_elements(),
            chat.bottom_pane.question_editor().unanswered_count()
        ),
        (recovered.into(), vec![element], 0)
    );
    assert!(ops.try_recv().is_err());
    insta::assert_snapshot!(
        "question_turn_end_recovered_composer",
        normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
    );

    handle_turn_failed(&mut chat, "ended-turn");
    assert_recovered_draft(&mut chat, recovered);

    questions(&mut chat, "large", "Which way?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    let large_answer = "long answer ".repeat(/*n*/ 200);
    chat.bottom_pane.handle_paste(large_answer.clone());
    handle_turn_failed(&mut chat, "ended-turn");
    assert_eq!(
        chat.bottom_pane.composer_text_with_pending(),
        format!("{recovered}\n\n> Which way?\n\n{}", large_answer.trim())
    );
    assert_eq!(chat.bottom_pane.composer_pending_pastes().len(), 1);
    insta::assert_snapshot!(
        "question_turn_end_large_draft",
        normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
    );
}

#[tokio::test]
async fn question_turn_end_recovers_collapsed_drafts_with_or_without_error_event() {
    for has_error in [false, true] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.bottom_pane.set_disable_paste_burst(/*disabled*/ false);
        handle_turn_started(&mut chat, "turn");
        questions(&mut chat, "question", "Which way?");
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        // Leave typing buffered, then collapse before completion.
        for ch in "answer".chars() {
            chat.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
        }
        chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
        for ch in "main".chars() {
            chat.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
        }
        chat.bottom_pane.record_replayed_user_message_history(
            crate::bottom_pane::HistoryEntry::new("earlier prompt".into()),
        );
        chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        chat.handle_key_event(KeyEvent::from(KeyCode::Char('e')));
        if has_error {
            chat.input_queue
                .queued_user_messages
                .push_back(UserMessage::from("queued prompt").into());
            handle_error(&mut chat, "Turn failed", /*codex_error_info*/ None);
            insta::assert_debug_snapshot!(
                chat.pending_notification.as_ref().map(Notification::display),
                @"None"
            );
            assert!(matches!(ops.try_recv().unwrap(), Op::UserTurn { .. }));
            assert_eq!(
                chat.capture_thread_input_state()
                    .unwrap()
                    .composer
                    .unwrap()
                    .text,
                "main\n\n> Which way?\n\nanswer"
            );
        }
        chat.handle_server_notification(
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                context_usage: None,
                thread_id: chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                turn: app_server_turn(
                    "turn",
                    AppServerTurnStatus::Failed,
                    /*duration_ms*/ None,
                    has_error.then(|| AppServerTurnError {
                        misalignment: None,
                        message: "Turn failed".into(),
                        codex_error_info: None,
                        additional_details: None,
                    }),
                ),
            }),
            /*replay_kind*/ None,
        );
        assert_eq!(chat.bottom_pane.composer_text(), "earlier prompt");
        assert!(!chat.bottom_pane.no_modal_or_popup_active());
        chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
        assert_recovered_draft(&mut chat, "main\n\n> Which way?\n\nanswer");
        assert!(ops.try_recv().is_err());
    }
}

#[tokio::test]
async fn question_turn_end_recovers_after_interruption_restores_queued_input() {
    enum MainInput {
        HistoryAccept,
        HistoryCancel,
        BufferedTyping,
    }
    for main_input in [
        MainInput::HistoryAccept,
        MainInput::HistoryCancel,
        MainInput::BufferedTyping,
    ] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        handle_turn_started(&mut chat, "turn");
        chat.bottom_pane.set_disable_paste_burst(/*disabled*/ false);
        chat.bottom_pane
            .set_composer_text("main draft".into(), Vec::new(), Vec::new());
        questions(&mut chat, "question", "Which way?");
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.bottom_pane.handle_paste("answer".into());
        chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
        let main_draft = match main_input {
            MainInput::HistoryAccept | MainInput::HistoryCancel => {
                chat.bottom_pane.record_replayed_user_message_history(
                    crate::bottom_pane::HistoryEntry::new("earlier prompt".into()),
                );
                chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
                chat.handle_key_event(KeyEvent::from(KeyCode::Char('e')));
                assert_eq!(chat.bottom_pane.composer_text(), "earlier prompt");
                if matches!(main_input, MainInput::HistoryAccept) {
                    "earlier prompt"
                } else {
                    "main draft"
                }
            }
            MainInput::BufferedTyping => {
                chat.handle_key_event(KeyEvent::from(KeyCode::Char('+')));
                "main draft+"
            }
        };
        chat.input_queue
            .queued_user_messages
            .push_back(UserMessage::from("queued prompt").into());
        chat.input_queue
            .pending_steers
            .push_back(pending_steer("pending steer"));
        handle_turn_interrupted(&mut chat, "turn");
        if !matches!(main_input, MainInput::BufferedTyping) {
            assert_eq!(chat.bottom_pane.composer_text(), "earlier prompt");
            assert!(!chat.bottom_pane.no_modal_or_popup_active());
            assert_eq!(
                chat.capture_thread_input_state()
                    .unwrap()
                    .composer
                    .unwrap()
                    .text,
                "pending steer\nqueued prompt\nmain draft\n\n> Which way?\n\nanswer"
            );
            // A query miss and unsuccessful Enter must retain both the search and the answers.
            chat.handle_key_event(KeyEvent::from(KeyCode::Char('z')));
            chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
            assert!(!chat.bottom_pane.no_modal_or_popup_active());
            assert_eq!(chat.bottom_pane.composer_text(), "main draft");
            chat.handle_key_event(KeyEvent::from(KeyCode::Backspace));
            if matches!(main_input, MainInput::HistoryAccept) {
                insta::assert_snapshot!(
                    "question_turn_end_keeps_history_search",
                    normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
                );
            }
            chat.handle_key_event(match main_input {
                MainInput::HistoryAccept => KeyEvent::from(KeyCode::Enter),
                _ => KeyEvent::from(KeyCode::Esc),
            });
        }
        if matches!(main_input, MainInput::HistoryAccept) {
            assert_recovered_draft(&mut chat, "earlier prompt");
        } else {
            assert_recovered_draft(
                &mut chat,
                &format!("pending steer\nqueued prompt\n{main_draft}\n\n> Which way?\n\nanswer"),
            );
        }
        assert!(!chat.has_queued_follow_up_messages());
        assert!(ops.try_recv().is_err());
    }
}

#[tokio::test]
async fn question_turn_end_keeps_multiline_question_and_answer_as_text() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn");
    questions(
        &mut chat,
        "question",
        "First line\r\n\r\n\x1b[31mLast\r line?\x1b[0m\x07",
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.bottom_pane
        .handle_paste("  First answer line\n\nLast answer line  ".into());
    chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));

    handle_turn_failed(&mut chat, "turn");
    let recovered = "> First line\n>\n> Last line?\n\nFirst answer line\n\nLast answer line";
    assert_eq!(
        (
            chat.bottom_pane.composer_text_with_pending(),
            chat.bottom_pane.question_editor().unanswered_count(),
        ),
        (recovered.to_string(), 0),
    );
    assert!(ops.try_recv().is_err());

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let Op::UserTurn { items, .. } = ops.try_recv().unwrap() else {
        panic!("user turn")
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: recovered.into(),
            text_elements: Vec::new(),
        }]
    );
}

fn assert_recovered_draft(chat: &mut ChatWidget, text: &str) {
    assert_eq!(
        (
            chat.bottom_pane.composer_text(),
            chat.bottom_pane.question_editor().unanswered_count()
        ),
        (text.into(), 0)
    );
}
