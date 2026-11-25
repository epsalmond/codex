//! Keeps local word completions out of the editable draft until a displayed suffix is accepted.

use super::super::textarea::TextAreaState;
use super::super::word_completion::WordCompleter;
use super::super::word_completion::is_word_character;
use super::*;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use std::cell::RefCell;

#[derive(Default)]
pub(super) struct WordCompletion {
    predictor: Option<WordCompleter>,
    preview: RefCell<Option<WordCompletionPreview>>,
}

pub(super) struct WordCompletionPreview {
    cursor: usize,
    suffix: String,
    area: Rect,
}

impl WordCompletion {
    pub(super) fn clear_preview(&self) {
        self.preview.replace(None);
    }

    pub(super) fn take_preview(&mut self) -> Option<WordCompletionPreview> {
        self.preview.get_mut().take()
    }

    pub(super) fn observe_prompt(&mut self, text: &str) {
        if let Some(predictor) = &mut self.predictor {
            predictor.observe_prompt(text);
        }
    }

    pub(super) fn unproject_mouse(&mut self, mut event: MouseEvent) -> MouseEvent {
        if event.kind == MouseEventKind::Down(MouseButton::Left)
            && event.modifiers.is_empty()
            && let Some(preview) = self.take_preview()
            && event.row == preview.area.y
            && event.column > preview.area.x
        {
            // Clicking the ghost addresses the real insertion point. Text shifted by the
            // preview is still selected at its original editable position.
            event.column = preview
                .area
                .x
                .max(event.column.saturating_sub(preview.area.width));
        }
        event
    }
}

impl ChatComposer {
    pub(in crate::bottom_pane) fn set_word_completion_enabled(&mut self, enabled: bool) {
        if enabled {
            self.word_completion
                .predictor
                .get_or_insert_with(WordCompleter::default);
        } else {
            self.word_completion = WordCompletion::default();
        }
    }

    fn word_completion_suffix(&self) -> Option<String> {
        let predictor = self.word_completion.predictor.as_ref()?;
        if !self.has_focus
            || !self.draft.input_enabled
            || self.blocks_direct_input
            || self.is_task_running
            || self.queue_submissions
            || self.draft.is_bash_mode
            || self.popups.restricted_input_mode.is_some()
            || self.popup_active()
            || self.shortcut_overlay_visible()
            || self.is_in_paste_burst()
            || self.history.is_navigating()
            || self.draft.textarea.is_vim_normal_mode()
            || self.draft.textarea.is_vim_replace_mode()
            || self.draft.textarea.is_mouse_dragging()
            || self.draft.textarea.mouse_selection_range().is_some()
            || self.attachments.selected_remote_image_index.is_some()
        {
            return None;
        }
        let text = self.draft.textarea.text();
        let cursor = self.draft.textarea.cursor();
        let (before, after) = text.split_at(cursor);
        if after.chars().next().is_some_and(|ch| {
            is_word_character(ch) || ch.is_alphanumeric() || matches!(ch, '/' | '\\' | '_' | '`')
        }) || after
            .strip_prefix('.')
            .is_some_and(|after_dot| after_dot.chars().next().is_some_and(char::is_alphanumeric))
            || after.starts_with("::")
        {
            return None;
        }
        predictor.predict(before)
    }

    pub(super) fn render_word_completion(
        &self,
        area: Rect,
        buf: &mut Buffer,
        state: TextAreaState,
    ) {
        if let Some(suffix) = self.word_completion_suffix()
            && let Some(area) = self
                .draft
                .textarea
                .render_word_completion(area, buf, state, &suffix)
        {
            self.word_completion
                .preview
                .replace(Some(WordCompletionPreview {
                    cursor: self.draft.textarea.cursor(),
                    suffix,
                    area,
                }));
        }
    }

    pub(super) fn try_accept_word_completion(
        &mut self,
        key: KeyEvent,
        mut completion: WordCompletionPreview,
    ) -> bool {
        let accepts = key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
            && match key.code {
                KeyCode::Tab => self.queue_keys.is_pressed(key),
                KeyCode::Right => {
                    self.editor_keymap.move_right.is_pressed(key)
                        && !self.submit_keys.is_pressed(key)
                        && !self.queue_keys.is_pressed(key)
                }
                _ => false,
            };
        if !accepts
            || self.draft.textarea.cursor() != completion.cursor
            || self.word_completion_suffix().as_deref() != Some(completion.suffix.as_str())
        {
            return false;
        }
        if key.code == KeyCode::Tab && completion.cursor == self.draft.textarea.text().len() {
            completion.suffix.push(' ');
        }
        self.insert_str(&completion.suffix);
        true
    }
}

#[cfg(test)]
#[path = "inline_word_completion_tests.rs"]
mod tests;
