//! Measure and paint native and extension status lines within the caller's content rectangle.

use super::status_line_setup::StatusLineItem;
use super::status_line_style::STATUS_LINE_SEPARATOR;
use super::status_line_style::push_status_line_span;
use super::status_line_style::status_line_span;
use crate::line_truncation::line_width;
use crate::line_truncation::span_width;
use crate::line_truncation::truncate_line_with_ellipsis;
use crate::render::highlight::with_syntax_theme;
use crate::render::line_utils::line_to_static;
use crate::style::secondary_text_style;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::project_hyperlink_columns;
use crate::ui_tree::PreparedUiTree;
use crate::ui_tree::UiTree;
use crate::width::display_width;
use crate::wrapping::adaptive_wrap_line_to_width;
use codex_protocol::ThreadId;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use std::borrow::Cow;
use std::cell::Ref;
use std::cell::RefCell;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusLineFocus {
    Focused,
    Unfocused,
}

/// A status line and the cached layout for its content.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StatusLine(StatusContent);

#[derive(Clone, Debug, PartialEq)]
enum StatusContent {
    Native(CachedLayout<Box<HyperlinkLine>, Option<Vec<HyperlinkLine>>>),
    Configured(CachedLayout<Box<ConfiguredStatusLine>, HyperlinkLine>),
    Extension(PreparedUiTree),
}

/// The selected text and its narrower forms before terminal styling is applied.
pub(crate) struct ConfiguredStatusField {
    pub(crate) item: StatusLineItem,
    pub(crate) text: String,
    pub(crate) compact: Option<String>,
    /// Essential fields use this form when only some fields fit.
    pub(crate) minimum: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct ConfiguredStatusLine {
    preferred: HyperlinkLine,
    fields: Vec<StyledStatusField>,
    suffix: Line<'static>,
}

#[derive(Clone, Debug, PartialEq)]
struct StyledStatusField {
    compact: Span<'static>,
    minimum: Option<Span<'static>>,
    url: Option<String>,
}

impl ConfiguredStatusLine {
    fn fit(&self, width: usize) -> HyperlinkLine {
        let mut compact = HyperlinkLine::default();
        for field in &self.fields {
            push_status_line_span(
                &mut compact,
                field.compact.clone(),
                " ",
                field.url.as_deref(),
            );
        }
        append_status_suffix(&mut compact.line, &self.suffix, STATUS_LINE_SEPARATOR);
        if compact.width() <= width {
            return compact;
        }

        let mut selected = vec![None; self.fields.len()];
        let mut remaining = width;
        let mut any_selected = false;
        let mut reserve = |field_width| {
            let needed = field_width + usize::from(any_selected);
            if field_width == 0 || needed > remaining {
                return false;
            }
            remaining -= needed;
            any_selected = true;
            true
        };
        // Reserve space by priority and paint the selected fields in their configured order.
        for (index, field) in self.fields.iter().enumerate() {
            if let Some(span) = &field.minimum
                && reserve(span_width(span))
            {
                selected[index] = Some(span);
            }
        }
        let suffix_width = line_width(&self.suffix);
        let show_suffix = reserve(suffix_width);
        for (index, field) in self.fields.iter().enumerate() {
            if field.minimum.is_none() && reserve(span_width(&field.compact)) {
                selected[index] = Some(&field.compact);
            }
        }
        // A configured row still conveys context when every field is too wide.
        if !any_selected && width > 0 {
            truncate_status_row(&mut compact, width);
            return compact;
        }
        let mut line = HyperlinkLine::default();
        for (field, span) in self.fields.iter().zip(selected) {
            if let Some(span) = span {
                push_status_line_span(&mut line, span.clone(), " ", field.url.as_deref());
            }
        }
        if show_suffix {
            append_status_suffix(&mut line.line, &self.suffix, " ");
        }
        line
    }
}

fn append_status_suffix(line: &mut Line<'static>, suffix: &Line<'static>, separator: &'static str) {
    if line_width(line) > 0 && line_width(suffix) > 0 {
        line.push_span(Span::styled(separator, secondary_text_style()));
    }
    line.spans.extend(suffix.spans.iter().cloned());
}

#[derive(Debug)]
struct CachedLayout<C, L> {
    content: C,
    layout: RefCell<Option<(Size, L)>>,
}

impl<C, L> CachedLayout<C, L> {
    fn new(content: C) -> Self {
        Self {
            content,
            layout: RefCell::default(),
        }
    }

    fn get(&self, bounds: Size, compute: impl FnOnce(&C) -> L) -> Ref<'_, L> {
        if self
            .layout
            .borrow()
            .as_ref()
            .is_none_or(|(previous, _)| *previous != bounds)
        {
            self.layout.replace(Some((bounds, compute(&self.content))));
        }
        Ref::map(self.layout.borrow(), |entry| {
            let Some((_, layout)) = entry else {
                unreachable!("layout cache was populated");
            };
            layout
        })
    }
}

// Cached geometry belongs to the current surface. Clones and comparisons use only the content.
impl<C: Clone, L> Clone for CachedLayout<C, L> {
    fn clone(&self) -> Self {
        Self::new(self.content.clone())
    }
}

impl<C: PartialEq, L> PartialEq for CachedLayout<C, L> {
    fn eq(&self, other: &Self) -> bool {
        self.content == other.content
    }
}

impl From<UiTree> for StatusLine {
    fn from(tree: UiTree) -> Self {
        Self(StatusContent::Extension(tree.prepare()))
    }
}

impl From<HyperlinkLine> for StatusLine {
    fn from(line: HyperlinkLine) -> Self {
        Self(StatusContent::Native(CachedLayout::new(Box::new(line))))
    }
}

impl From<Line<'static>> for StatusLine {
    fn from(line: Line<'static>) -> Self {
        Self::from(HyperlinkLine::from(line))
    }
}

impl From<&'static str> for StatusLine {
    fn from(text: &'static str) -> Self {
        Self::from(Line::from(text))
    }
}

impl StatusLine {
    pub(crate) fn configured(
        fields: Vec<ConfiguredStatusField>,
        use_theme_colors: bool,
        compact: bool,
        thread_id: Option<ThreadId>,
        pull_request_url: Option<&str>,
    ) -> Option<Self> {
        if fields.is_empty() {
            return None;
        }
        let mut preferred = HyperlinkLine::default();
        let separator = if compact { " " } else { STATUS_LINE_SEPARATOR };
        let fields = fields
            .into_iter()
            .map(|field| {
                let span = status_line_span(field.item, field.text, use_theme_colors, thread_id);
                let url =
                    pull_request_url.filter(|_| field.item == StatusLineItem::PullRequestNumber);
                let with_text = |mut text: String| {
                    text.retain(|ch| !ch.is_control());
                    Span::styled(text, span.style)
                };
                let compact_span = field.compact.map(with_text).unwrap_or_else(|| span.clone());
                let minimum = field.minimum.map(with_text);
                let preferred_span = if compact { compact_span.clone() } else { span };
                push_status_line_span(&mut preferred, preferred_span, separator, url);
                StyledStatusField {
                    compact: compact_span,
                    minimum,
                    url: url.map(str::to_owned),
                }
            })
            .collect();
        Some(Self(StatusContent::Configured(CachedLayout::new(
            Box::new(ConfiguredStatusLine {
                preferred,
                fields,
                suffix: Line::default(),
            }),
        ))))
    }

    pub(super) fn with_suffix(mut self, suffix: Line<'static>) -> Self {
        match &mut self.0 {
            StatusContent::Native(native) => {
                append_status_suffix(&mut native.content.line, &suffix, STATUS_LINE_SEPARATOR);
                *native.layout.get_mut() = None;
            }
            StatusContent::Configured(configured) => {
                append_status_suffix(
                    &mut configured.content.preferred.line,
                    &suffix,
                    STATUS_LINE_SEPARATOR,
                );
                append_status_suffix(
                    &mut configured.content.suffix,
                    &suffix,
                    STATUS_LINE_SEPARATOR,
                );
                *configured.layout.get_mut() = None;
            }
            StatusContent::Extension(_) => {}
        }
        self
    }

    pub(super) fn with_native_line<T>(
        &self,
        width: u16,
        use_line: impl FnOnce(&HyperlinkLine) -> T,
    ) -> Option<T> {
        match &self.0 {
            StatusContent::Native(native) => Some(use_line(&native.content)),
            StatusContent::Configured(configured) => {
                if configured.content.preferred.width() <= usize::from(width) {
                    return Some(use_line(&configured.content.preferred));
                }
                let line = configured.get(Size { width, height: 1 }, |status| {
                    status.fit(usize::from(width))
                });
                Some(use_line(&line))
            }
            StatusContent::Extension(_) => None,
        }
    }

    pub(crate) fn as_native(&self) -> Option<&HyperlinkLine> {
        match &self.0 {
            StatusContent::Native(native) => Some(&native.content),
            StatusContent::Configured(configured) => Some(&configured.content.preferred),
            StatusContent::Extension(_) => None,
        }
    }

    /// Measure within the space available for content after the caller applies padding.
    pub(crate) fn height(&self, bounds: Size) -> u16 {
        if bounds.width == 0 || bounds.height == 0 {
            return 0;
        }
        match &self.0 {
            StatusContent::Native(native) => wrapped_rows(native, bounds).map_or_else(
                || u16::from(native.content.width() > 0),
                |rows| rows.len().max(1).min(usize::from(bounds.height)) as u16,
            ),
            StatusContent::Configured(_) => self
                .with_native_line(bounds.width, |line| u16::from(line.width() > 0))
                .unwrap_or(0),
            StatusContent::Extension(extension) => extension.measure(bounds).height,
        }
    }

    /// Paint within the final content rectangle after the caller applies padding.
    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, focus: StatusLineFocus) {
        if area.is_empty() {
            return;
        }
        match &self.0 {
            StatusContent::Native(native) => {
                let wrapped = wrapped_rows(native, area.as_size());
                let rows = wrapped
                    .as_deref()
                    .unwrap_or_else(|| std::slice::from_ref(native.content.as_ref()));
                let more_rows = rows.len() > usize::from(area.height);
                for (row, line) in area.rows().zip(rows) {
                    render_status_row(
                        line,
                        row,
                        buf,
                        focus,
                        more_rows && row.bottom() == area.bottom(),
                    );
                }
            }
            StatusContent::Configured(_) => {
                let _ = self.with_native_line(area.width, |line| {
                    let row = Rect { height: 1, ..area };
                    render_status_row(line, row, buf, focus, /*more_rows*/ false);
                });
            }
            StatusContent::Extension(extension) => {
                let plain_style =
                    (focus == StatusLineFocus::Unfocused).then(|| Style::reset().dim());
                with_syntax_theme(|theme| extension.render(area, theme, buf, plain_style));
            }
        }
    }
}

fn wrapped_rows(
    native: &CachedLayout<Box<HyperlinkLine>, Option<Vec<HyperlinkLine>>>,
    bounds: Size,
) -> Option<Ref<'_, [HyperlinkLine]>> {
    if bounds.height <= 1 {
        return None;
    }
    // Reuse the same wrapped prefix across small height changes.
    let bounds = Size {
        height: bounds.height.max(4),
        ..bounds
    };
    let cached = native.get(bounds, |line| {
        (line.width() > usize::from(bounds.width)).then(|| wrap_rows(line, bounds))
    });
    Ref::filter_map(cached, Option::as_deref).ok()
}

fn render_status_row(
    line: &HyperlinkLine,
    area: Rect,
    buf: &mut Buffer,
    focus: StatusLineFocus,
    more_rows: bool,
) {
    let mut line = Cow::Borrowed(line);
    let width = usize::from(area.width);
    if more_rows || line.width() > width {
        truncate_status_row(line.to_mut(), width);
    }
    if focus == StatusLineFocus::Unfocused {
        let line = line.to_mut();
        line.hyperlinks.clear();
        line.line.style = Style::reset().dim();
        for span in &mut line.line.spans {
            span.style = Style::default();
        }
    }
    line.render_fitted(area, buf);
}

fn truncate_status_row(line: &mut HyperlinkLine, width: usize) {
    line.line = truncate_line_with_ellipsis(std::mem::take(&mut line.line), width);
    line.clip_hyperlinks_to_width(line.width().saturating_sub(1));
}

fn wrap_rows(status: &HyperlinkLine, bounds: Size) -> Vec<HyperlinkLine> {
    let line = &status.line;
    let width = usize::from(bounds.width);
    // One row of lookahead settles the last visible break. Whitespace discarded by
    // wrapping cannot count toward that budget or it could hide a later word.
    let limit = usize::from(bounds.height) + 1;
    let mut remaining = width * limit;
    let mut prefix = Line::default().style(line.style);
    for span in &line.spans {
        let mut end = 0;
        for grapheme in span.content.graphemes(true) {
            end += grapheme.len();
            if !grapheme.chars().all(char::is_whitespace) {
                remaining = remaining.saturating_sub(display_width(grapheme).min(width));
                if remaining == 0 {
                    break;
                }
            }
        }
        prefix.push_span(Span::styled(&span.content[..end], span.style));
        if remaining == 0 {
            break;
        }
    }
    // Native link columns are counted per grapheme within each painted span.
    let mut graphemes = prefix
        .spans
        .iter()
        .flat_map(|span| span.content.graphemes(true));
    let (mut byte, mut column) = (0, 0);
    let mut column_at = |target| {
        while byte < target
            && let Some(grapheme) = graphemes.next()
        {
            byte += grapheme.len();
            column += display_width(grapheme);
        }
        column
    };
    adaptive_wrap_line_to_width(&prefix, width.into())
        .into_iter()
        .take(limit)
        .map(|row| {
            let source = column_at(row.range.start)..column_at(row.range.end);
            HyperlinkLine {
                line: line_to_static(&row.line),
                hyperlinks: project_hyperlink_columns(
                    &status.hyperlinks,
                    source,
                    /*prefix*/ 0,
                ),
                source: None,
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "status_line_tests.rs"]
mod tests;
