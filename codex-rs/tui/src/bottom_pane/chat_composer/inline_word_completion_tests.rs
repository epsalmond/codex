use super::*;
use pretty_assertions::assert_eq;

fn composer_with_vocabulary() -> ChatComposer {
    let (mut composer, _) = super::super::tests::new_test_composer();
    composer.set_word_completion_enabled(/*enabled*/ true);
    let prompt = "Use qzornwind and 例示確認語彙";
    set_draft(&mut composer, prompt, prompt.len());
    assert!(matches!(
        key(&mut composer, KeyCode::Enter),
        InputResult::Submitted { text, .. } if text == prompt
    ));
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

#[tokio::test(start_paused = true)]
async fn word_completion_tracks_settled_typing_and_tab_only_edits() {
    let mut composer = composer_with_vocabulary();
    for ch in "Check qzor".chars() {
        assert!(matches!(
            key(&mut composer, KeyCode::Char(ch)),
            InputResult::None
        ));
        tokio::time::advance(ChatComposer::recommended_paste_flush_delay()).await;
        composer.flush_paste_burst_if_due();
    }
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
fn word_completion_keeps_existing_queue_and_opt_out_behavior() {
    let mut composer = composer_with_vocabulary();
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    composer.set_task_running(/*running*/ true);
    assert!(matches!(
        key(&mut composer, KeyCode::Tab),
        InputResult::Queued { text, .. } if text == "Check qzor"
    ));

    composer.set_task_running(/*running*/ false);
    set_draft(&mut composer, "Check qzor", "Check qzor".len());
    render(&composer, /*width*/ 50);
    composer.set_word_completion_enabled(/*enabled*/ false);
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
