//! Keeps local word completions out of the editable draft until a displayed suffix is accepted.

use super::super::textarea::TextAreaState;
use super::super::word_completion::WordCompleter;
use super::super::word_completion::finished_prose_word;
use super::super::word_completion::is_closing_punctuation;
use super::super::word_completion::is_word_character;
use super::super::word_completion::prose_word;
use super::*;
use codex_config::types::HistoryPersistence;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use std::cell::RefCell;
use std::path::Path;

const MAX_TRACKED_WORD_BYTES: usize = 64;

#[derive(Default)]
pub(super) struct WordCompletion {
    pub(super) enabled: bool,
    predictor: WordCompleter,
    preview: RefCell<Option<WordCompletionPreview>>,
    typing: Option<TypedWord>,
}

struct TypedWord {
    start: usize,
    text: String,
}

pub(super) struct TypedEdit {
    cursor: usize,
    len: usize,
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

    pub(super) fn clear_typing(&mut self) {
        self.typing = None;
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
    pub(in crate::bottom_pane) fn configure_word_completion(
        &mut self,
        enabled: bool,
        codex_home: &Path,
        persistence: HistoryPersistence,
    ) {
        self.word_completion.enabled = enabled;
        self.word_completion.clear_preview();
        self.word_completion.clear_typing();
        self.word_completion.predictor.configure(
            codex_home,
            if enabled {
                persistence
            } else {
                HistoryPersistence::None
            },
        );
    }

    pub(in crate::bottom_pane) fn inherit_word_completion(&mut self, previous: &mut Self) {
        self.word_completion
            .predictor
            .inherit(&mut previous.word_completion.predictor);
    }

    pub(in crate::bottom_pane) async fn flush_word_completion(&mut self) {
        self.word_completion.predictor.flush().await;
    }

    pub(super) fn before_word_completion_typing(&self) -> Option<TypedEdit> {
        if !self.word_completion.enabled
            || !self.has_focus
            || !self.draft.input_enabled
            || self.blocks_direct_input
            || self.draft.is_bash_mode
            || self.popups.restricted_input_mode.is_some()
            || self.popup_active()
            || self.draft.textarea.is_vim_normal_mode()
            || self.draft.textarea.is_vim_replace_mode()
            || self.draft.textarea.mouse_selection_range().is_some()
        {
            return None;
        }
        Some(TypedEdit {
            cursor: self.draft.textarea.cursor(),
            len: self.draft.textarea.text().len(),
        })
    }

    pub(super) fn after_word_completion_typing(&mut self, edit: Option<TypedEdit>, ch: char) {
        let previous = self.word_completion.typing.take();
        let Some(edit) = edit else { return };
        let end = edit.cursor + ch.len_utf8();
        let text = self.draft.textarea.text();
        if self.draft.textarea.cursor() != end
            || text.len() != edit.len + ch.len_utf8()
            || !text
                .get(edit.cursor..end)
                .is_some_and(|s| s.starts_with(ch))
        {
            return;
        }
        self.word_completion.clear_preview();
        let before = &text[..edit.cursor];
        let previous =
            previous.filter(|typed| before.get(typed.start..) == Some(typed.text.as_str()));
        if ch.is_whitespace() {
            if let Some(word) = fully_typed_word(previous.as_ref(), before, &text[end..]) {
                self.word_completion.predictor.observe_word(word);
            }
        } else if is_word_character(ch) || is_closing_punctuation(ch) {
            let mut typed = previous.unwrap_or_else(|| TypedWord {
                start: edit.cursor,
                text: String::new(),
            });
            if typed.text.len() + ch.len_utf8() <= MAX_TRACKED_WORD_BYTES {
                typed.text.push(ch);
                self.word_completion.typing = Some(typed);
            }
        }
    }

    pub(super) fn input_with_word_completion_typing(&mut self, key: KeyEvent) {
        let ch = match key.code {
            KeyCode::Char(ch) if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                Some(ch)
            }
            _ if self.keymap.editor.insert_newline.is_pressed(key) => Some('\n'),
            _ => None,
        };
        let edit = ch.and_then(|_| self.before_word_completion_typing());
        self.draft.textarea.input(key);
        if let Some(ch) = ch {
            self.after_word_completion_typing(edit, ch);
        } else {
            self.word_completion.clear_typing();
        }
    }

    /// Submitting a draft finishes a manually typed last word even without a trailing space.
    pub(super) fn word_completion_before_submission(&mut self) -> Option<String> {
        let typed = self.word_completion.typing.take()?;
        if !self.word_completion.enabled || self.draft.is_bash_mode {
            return None;
        }
        let text = self.draft.textarea.text();
        let (before, after) = text.split_at(self.draft.textarea.cursor());
        fully_typed_word(Some(&typed), before, after).map(str::to_owned)
    }

    pub(super) fn remember_completed_word(&mut self, word: &str) {
        self.word_completion.predictor.observe_word(word);
    }

    fn word_completion_suffix(&self) -> Option<String> {
        if !self.word_completion.enabled
            || !self.has_focus
            || !self.draft.input_enabled
            || self.blocks_direct_input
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
        self.word_completion.predictor.predict(before)
    }

    pub(super) fn render_word_completion(
        &self,
        area: Rect,
        buf: &mut Buffer,
        state: TextAreaState,
    ) {
        if (Self::word_completion_accepts_key(&self.keymap, KeyEvent::from(KeyCode::Tab))
            || Self::word_completion_accepts_key(&self.keymap, KeyEvent::from(KeyCode::Right)))
            && let Some(suffix) = self.word_completion_suffix()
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

    // The shortcut guide uses the same binding eligibility as rendering and input.
    pub(in crate::bottom_pane) fn word_completion_accepts_key(
        keymap: &RuntimeKeymap,
        key: KeyEvent,
    ) -> bool {
        key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
            && match key.code {
                KeyCode::Tab => {
                    keymap.composer.queue.is_pressed(key) && !keymap.composer.submit.is_pressed(key)
                }
                KeyCode::Right => {
                    keymap.editor.move_right.is_pressed(key)
                        && !keymap.composer.submit.is_pressed(key)
                        && !keymap.composer.queue.is_pressed(key)
                }
                _ => false,
            }
    }

    pub(super) fn suppresses_idle_tab_submission(&self, key: KeyEvent) -> bool {
        self.word_completion.enabled
            && !self.is_task_running
            && !self.queue_submissions
            && key.code == KeyCode::Tab
            && key.modifiers.is_empty()
            && self.keymap.composer.queue.is_pressed(key)
            && !self.keymap.composer.submit.is_pressed(key)
    }

    pub(super) fn try_accept_word_completion(&mut self, key: KeyEvent) -> bool {
        if !Self::word_completion_accepts_key(&self.keymap, key) {
            return false;
        }
        let valid = self
            .word_completion
            .preview
            .borrow()
            .as_ref()
            .is_some_and(|completion| {
                self.draft.textarea.cursor() == completion.cursor
                    && self.word_completion_suffix().as_deref() == Some(completion.suffix.as_str())
            });
        if !valid {
            return false;
        }
        let Some(mut completion) = self.word_completion.take_preview() else {
            return false;
        };
        if key.code == KeyCode::Tab && completion.cursor == self.draft.textarea.text().len() {
            completion.suffix.push(' ');
        }
        self.insert_str(&completion.suffix);
        true
    }
}

fn fully_typed_word<'a>(
    typed: Option<&TypedWord>,
    before: &'a str,
    after: &str,
) -> Option<&'a str> {
    let typed = typed?;
    if before.get(typed.start..) != Some(typed.text.as_str())
        || after.chars().next().is_some_and(|ch| !ch.is_whitespace())
    {
        return None;
    }
    let word = finished_prose_word(before)?;
    (prose_word(&typed.text) == Some(word)).then_some(word)
}

#[cfg(test)]
#[path = "inline_word_completion_tests.rs"]
mod tests;
