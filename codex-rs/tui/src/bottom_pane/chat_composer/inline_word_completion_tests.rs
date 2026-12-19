use super::*;
use pretty_assertions::assert_eq;
use std::sync::Arc;

fn composer_with_vocabulary() -> ChatComposer {
    let (mut composer, _) = super::super::tests::new_test_composer();
    composer.configure_word_completion(
        /*enabled*/ true,
        Path::new(""),
        HistoryPersistence::None,
    );
    composer.word_completion.predictor.observe_word("qzornwind");
    composer
        .word_completion
        .predictor
        .observe_word("例示確認語彙");
    composer
}

fn key(composer: &mut ChatComposer, code: KeyCode) -> InputResult {
    composer.handle_key_event(KeyEvent::from(code)).0
}

fn render(composer: &ChatComposer, width: u16) -> (Buffer, (u16, u16)) {
    let area = Rect::new(0, 0, width, composer.desired_height(width));
    let mut buffer = Buffer::empty(area);
    composer.render_with_mask(area, &mut buffer, /*mask_char*/ None);
    (buffer, composer.cursor_pos(area).expect("caret is visible"))
}

fn set_draft(composer: &mut ChatComposer, text: &str, cursor: usize) {
    composer.set_text_content(text.to_string(), Vec::new(), Vec::new());
    composer.draft.textarea.set_cursor(cursor);
}

async fn type_settled(composer: &mut ChatComposer, text: &str) {
    for ch in text.chars() {
        assert!(matches!(
            key(composer, KeyCode::Char(ch)),
            InputResult::None
        ));
        tokio::time::advance(ChatComposer::recommended_paste_flush_delay()).await;
        composer.flush_paste_burst_if_due();
    }
}

#[tokio::test(start_paused = true)]
async fn word_completion_tracks_settled_typing_and_tab_only_edits() {
    let mut composer = composer_with_vocabulary();
    type_settled(&mut composer, "Check qzor").await;
    let (buffer, (x, y)) = render(&composer, /*width*/ 50);
    assert_eq!(buffer[(x, y)].symbol(), "n");
    assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
    assert_eq!(composer.current_text(), "Check qzor");

    key(&mut composer, KeyCode::Char('n'));
    tokio::time::advance(ChatComposer::recommended_paste_flush_delay()).await;
    composer.flush_paste_burst_if_due();
    let (buffer, (x, y)) = render(&composer, /*width*/ 50);
    assert_eq!(buffer[(x, y)].symbol(), "w");
    assert_eq!(composer.current_text(), "Check qzorn");

    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind ");
    assert_eq!(composer.current_cursor(), "Check qzornwind ".len());
    assert!(matches!(
        key(&mut composer, KeyCode::Enter),
        InputResult::Submitted { text, .. } if text == "Check qzornwind"
    ));
}

#[test]
fn word_completion_preserves_following_prose_and_delimiters() {
    for (accept, delimiter) in [
        (KeyCode::Right, ", then continue"),
        (KeyCode::Tab, ", then continue"),
        (KeyCode::Tab, " again"),
    ] {
        let mut composer = composer_with_vocabulary();
        let typed = "Check qzor";
        set_draft(&mut composer, &format!("{typed}{delimiter}"), typed.len());
        let (buffer, (x, y)) = render(&composer, /*width*/ 50);
        assert_eq!(buffer[(x, y)].symbol(), "n");
        assert_eq!(buffer[(x + 5, y)].symbol(), &delimiter[..1]);

        assert!(matches!(key(&mut composer, accept), InputResult::None));
        assert_eq!(
            composer.current_text(),
            format!("Check qzornwind{delimiter}")
        );
        assert_eq!(composer.current_cursor(), "Check qzornwind".len());
    }
}

#[test]
fn word_completion_right_only_accepts_a_painted_word_boundary() {
    for text in ["Check qzornal", "Check qzor.rs", "Check qzor/input"] {
        let mut composer = composer_with_vocabulary();
        let cursor = "Check qzor".len();
        set_draft(&mut composer, text, cursor);
        let (buffer, (x, y)) = render(&composer, /*width*/ 50);
        assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));

        assert!(matches!(
            key(&mut composer, KeyCode::Right),
            InputResult::None
        ));
        assert_eq!(composer.current_text(), text);
        assert_eq!(composer.current_cursor(), cursor + 1);
    }

    let mut composer = composer_with_vocabulary();
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::Right),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind");
}

#[test]
fn word_completion_clips_at_graphemes_on_a_wrapped_row() {
    let mut composer = composer_with_vocabulary();
    let text = "Please confirm\n例示確";
    set_draft(&mut composer, text, text.len());
    // Three wide typed characters, one whole wide ghost character and one spare cell.
    let width = LIVE_PREFIX_COLS + 1 + 9;
    let (buffer, (x, y)) = render(&composer, width);
    assert_eq!(buffer[(x, y)].symbol(), "認");
    assert_eq!(buffer[(x + 2, y)].symbol(), " ");
    assert_eq!(composer.current_text(), text);
    assert!(matches!(
        key(&mut composer, KeyCode::Right),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Please confirm\n例示確認語彙");
}

#[test]
fn word_completion_during_a_task_accepts_tab_and_right_then_queues_with_tab() {
    let mut composer = composer_with_vocabulary();
    composer.set_task_running(/*running*/ true);
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    let (buffer, (x, y)) = render(&composer, /*width*/ 50);
    assert_eq!(buffer[(x, y)].symbol(), "n");
    assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
    assert!(matches!(
        key(&mut composer, KeyCode::Right),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind");

    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    let (buffer, (x, y)) = render(&composer, /*width*/ 50);
    assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind ");
    assert_eq!(composer.current_cursor(), "Check qzornwind ".len());

    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Queued { text, .. } if text == "Check qzornwind"
    ));
}

#[test]
fn word_completion_yields_to_forced_queue_submissions() {
    let mut composer = composer_with_vocabulary();
    let draft = "Check qzor";
    set_draft(&mut composer, draft, draft.len());
    let (buffer, caret) = render(&composer, /*width*/ 50);
    assert!(buffer[caret].modifier.contains(Modifier::DIM));

    composer.set_queue_submissions(/*queue_submissions*/ true);
    let (buffer, caret) = render(&composer, /*width*/ 50);
    assert!(!buffer[caret].modifier.contains(Modifier::DIM));
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Queued { text, .. } if text == draft
    ));
}

#[test]
fn word_completion_keeps_visible_preview_across_task_state_transitions() {
    let mut composer = composer_with_vocabulary();
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    composer.set_task_running(/*running*/ true);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind ");

    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    composer.set_task_running(/*running*/ false);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind ");

    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    composer.set_task_running(/*running*/ true);
    assert!(matches!(
        key(&mut composer, KeyCode::Right),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind");
}

#[tokio::test(start_paused = true)]
async fn word_completion_enabled_idle_tab_never_submits_and_preserves_typing() {
    let mut composer = composer_with_vocabulary();
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "");

    type_settled(&mut composer, "Zephryx").await;
    let (buffer, (x, y)) = render(&composer, /*width*/ 50);
    assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));

    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Zephryx");

    type_settled(&mut composer, " ").await;
    assert_eq!(
        composer.word_completion.predictor.predict("Ask Zeph"),
        Some("ryx".into())
    );
    assert!(matches!(
        key(&mut composer, KeyCode::Enter),
        InputResult::Submitted { text, .. } if text == "Zephryx"
    ));
}

#[test]
fn word_completion_respects_custom_queue_and_submit_keybindings() {
    let mut composer = composer_with_vocabulary();
    let mut keymap = RuntimeKeymap::defaults();
    keymap.composer.queue = vec![key_hint::ctrl(KeyCode::Char('q'))];
    composer.set_keymap_bindings(&keymap);

    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzor");
    assert!(matches!(
        composer
            .handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
            .0,
        InputResult::Submitted { text, .. } if text == "Check qzor"
    ));

    let mut composer = composer_with_vocabulary();
    let mut keymap = RuntimeKeymap::defaults();
    keymap.composer.submit = vec![key_hint::plain(KeyCode::Tab)];
    keymap.composer.queue = vec![key_hint::ctrl(KeyCode::Char('q'))];
    composer.set_keymap_bindings(&keymap);

    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Submitted { text, .. } if text == "Check qzor"
    ));

    composer.set_task_running(/*running*/ true);
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Submitted { text, .. } if text == "Check qzor"
    ));

    set_draft(&mut composer, "hello", "hello".len());
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Submitted { text, .. } if text == "hello"
    ));
}

#[test]
fn word_completion_opt_out_preserves_idle_tab_submission() {
    let mut composer = composer_with_vocabulary();
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    composer.configure_word_completion(
        /*enabled*/ false,
        Path::new(""),
        HistoryPersistence::None,
    );
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Submitted { text, .. } if text == "Check qzor"
    ));
}

#[test]
fn word_completion_keeps_undo_and_hides_when_no_suffix_fits() {
    let mut composer = composer_with_vocabulary();
    let typed = "Check qzor";
    set_draft(&mut composer, typed, typed.len());
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    key(&mut composer, KeyCode::F(7));
    assert_eq!(composer.current_text(), typed);

    // The first character of the completion is wide and the visual row has one cell left.
    let wide = "例示確";
    set_draft(&mut composer, wide, wide.len());
    let width = LIVE_PREFIX_COLS + 1 + 7;
    let (buffer, (x, y)) = render(&composer, width);
    assert_eq!(buffer[(x, y)].symbol(), " ");
    assert!(matches!(
        key(&mut composer, KeyCode::Right),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), wide);
}

#[test]
fn word_completion_leaves_popup_and_remapped_right_in_control() {
    let mut composer = composer_with_vocabulary();
    set_draft(&mut composer, "/dif", "/dif".len());
    composer.sync_popups();
    assert!(matches!(composer.popups.active, ActivePopup::Command(_)));
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert!(composer.current_text().starts_with("/diff"));

    let mut keymap = RuntimeKeymap::defaults();
    Arc::make_mut(&mut keymap.editor).move_right = vec![key_hint::ctrl(KeyCode::Char('f'))];
    composer.set_keymap_bindings(&keymap);
    let draft = "Check qzor";
    set_draft(&mut composer, draft, draft.len());
    let (buf, caret) = render(&composer, /*width*/ 50);
    assert!(buf[caret].modifier.contains(Modifier::DIM));
    assert!(matches!(
        key(&mut composer, KeyCode::Right),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), draft);
}

#[test]
fn word_completion_remains_acceptable_after_a_no_op_key() {
    let mut composer = composer_with_vocabulary();
    let draft = "Check qzor";
    set_draft(&mut composer, draft, draft.len());
    render(&composer, /*width*/ 50);
    assert!(matches!(
        key(&mut composer, KeyCode::F(24)),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), draft);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::None
    ));
    assert_eq!(composer.current_text(), "Check qzornwind ");
}

#[test]
fn word_completion_hides_when_both_acceptance_keys_are_remapped() {
    let mut composer = composer_with_vocabulary();
    let mut keymap = RuntimeKeymap::defaults();
    Arc::make_mut(&mut keymap.editor).move_right = vec![key_hint::ctrl(KeyCode::Char('f'))];
    keymap.composer.queue = vec![key_hint::ctrl(KeyCode::Char('q'))];
    composer.set_keymap_bindings(&keymap);
    let draft = "Check qzor";
    set_draft(&mut composer, draft, draft.len());
    let (buffer, caret) = render(&composer, /*width*/ 50);
    assert_eq!(buffer[caret].symbol(), " ");
    assert!(!buffer[caret].modifier.contains(Modifier::DIM));
}

#[tokio::test(start_paused = true)]
async fn word_completion_learns_manually_finished_words_only() {
    let (mut composer, _) = super::super::tests::new_test_composer();
    composer.configure_word_completion(
        /*enabled*/ true,
        Path::new(""),
        HistoryPersistence::None,
    );
    type_settled(&mut composer, "Lasse. ").await;
    assert_eq!(
        composer.word_completion.predictor.predict("Ask Las"),
        Some("se".into())
    );
    type_settled(&mut composer, "Chaitanya").await;
    assert!(matches!(
        key(&mut composer, KeyCode::Enter),
        InputResult::Submitted { .. }
    ));
    assert_eq!(
        composer.word_completion.predictor.predict("Ask Chai"),
        Some("tanya".into())
    );

    composer.handle_paste("Qzorn".into());
    type_settled(&mut composer, "wind ").await;
    assert_eq!(composer.word_completion.predictor.predict("Ask Qzor"), None);
    set_draft(&mut composer, "", 0);
    for ch in "Qzornwind ".chars() {
        key(&mut composer, KeyCode::Char(ch));
    }
    tokio::time::advance(
        crate::bottom_pane::paste_burst::PasteBurst::recommended_active_flush_delay(),
    )
    .await;
    composer.flush_paste_burst_if_due();
    assert_eq!(composer.current_text(), "Qzornwind ");
    assert_eq!(composer.word_completion.predictor.predict("Ask Qzor"), None);

    let prompt = "Qzornwind is here. Ask ";
    set_draft(&mut composer, prompt, prompt.len());
    type_settled(&mut composer, "Qzor").await;
    let (buffer, caret) = render(&composer, /*width*/ 50);
    assert_eq!(buffer[caret].symbol(), "n");
    key(&mut composer, KeyCode::Right);
    type_settled(&mut composer, " ").await;
    assert_eq!(composer.current_text(), "Qzornwind is here. Ask Qzornwind ");
    assert_eq!(composer.word_completion.predictor.predict("Ask Qzor"), None);
}

#[tokio::test]
async fn word_completion_restores_vocabulary_only_with_history_enabled() {
    let home = tempfile::tempdir().expect("temporary Codex home");
    let (mut composer, _) = super::super::tests::new_test_composer();
    composer.configure_word_completion(
        /*enabled*/ true,
        home.path(),
        HistoryPersistence::SaveAll,
    );
    composer.set_disable_paste_burst(/*disabled*/ true);
    for ch in "Lasse ".chars() {
        key(&mut composer, KeyCode::Char(ch));
    }
    composer.flush_word_completion().await;

    let (mut relaunched, _) = super::super::tests::new_test_composer();
    relaunched.configure_word_completion(
        /*enabled*/ true,
        home.path(),
        HistoryPersistence::SaveAll,
    );
    assert_eq!(
        relaunched.word_completion.predictor.predict("Ask Las"),
        Some("se".into())
    );
    relaunched.configure_word_completion(
        /*enabled*/ true,
        home.path(),
        HistoryPersistence::None,
    );
    assert_ne!(
        relaunched.word_completion.predictor.predict("Ask Las"),
        Some("se".into())
    );
    relaunched.set_disable_paste_burst(/*disabled*/ true);
    for ch in "Chaitanya ".chars() {
        key(&mut relaunched, KeyCode::Char(ch));
    }
    assert_eq!(
        relaunched.word_completion.predictor.predict("Ask Chai"),
        Some("tanya".into())
    );
    relaunched.flush_word_completion().await;
    relaunched.configure_word_completion(
        /*enabled*/ true,
        home.path(),
        HistoryPersistence::SaveAll,
    );
    assert_ne!(
        relaunched.word_completion.predictor.predict("Ask Chai"),
        Some("tanya".into())
    );
}
