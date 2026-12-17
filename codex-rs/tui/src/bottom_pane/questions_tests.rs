//! Question orchestration retains input buffers and renders pending-question summaries.
use super::*;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc::unbounded_channel;

#[test]
fn questions_flush_buffered_typing_and_record_activity() {
    let (tx, _rx) = unbounded_channel();
    let mut pane = super::tests::test_pane(AppEventSender::new(tx));
    let questions = [codex_protocol::items::AsyncUserInputQuestion {
        title: "Which way?".into(),
        options: None,
    }];
    pane.push_async_questions("message", &questions);
    pane.questions
        .as_mut()
        .unwrap()
        .set_expanded(/*expanded*/ true);
    pane.handle_paste("pasted ".into());
    assert!(pane.last_composer_activity_at.is_some());
    pane.last_composer_activity_at = None;
    for ch in "answer".chars() {
        pane.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
    }
    assert!(pane.last_composer_activity_at.is_some());
    std::thread::sleep(paste_burst::PasteBurst::recommended_active_flush_delay());
    assert!(pane.flush_paste_burst_if_due());
    assert_eq!(
        pane.questions.as_ref().unwrap().composer.current_text(),
        "pasted answer"
    );
    pane.questions
        .as_mut()
        .unwrap()
        .set_expanded(/*expanded*/ false);
    pane.push_async_questions("next", &questions);
    insta::assert_snapshot!(
        pane.question_summary()
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        @r"
      ? 2 questions
        ⇧← to answer
    "
    );
}
