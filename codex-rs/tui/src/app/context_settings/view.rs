//! Pure rendering and picker builders for `/context`.
//!
//! All views derive directly from the backend's `ThreadContextSettingsReadResponse`
//! without caching a second policy store or mutating observation timestamps.

use super::ContextTarget;
use super::CustomInputField;
use super::EditableField;
use super::Event;
use super::LOADING_VIEW_ID;
use super::MAIN_VIEW_ID;
use super::SUBPICKER_VIEW_ID;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::ColumnWidthMode;
use crate::bottom_pane::PickerSurface;
use crate::bottom_pane::SelectionDescriptionLayout;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionRowDisplay;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::custom_prompt_view::CustomPromptView;
use crate::bottom_pane::popup_consts::picker_hint_line_for_keymap;
use crate::keymap::ListKeymap;
use crate::render::renderable::Renderable;
use crate::status::format_tokens_compact;
use crate::text_formatting::truncate_text;
use crate::wrapping::word_wrap_lines;
use codex_app_server_protocol::ThreadCompactionThreshold;
use codex_app_server_protocol::ThreadContextReductionOutcome;
use codex_app_server_protocol::ThreadContextSettingsOverrides;
use codex_app_server_protocol::ThreadContextSettingsReadResponse;
use codex_app_server_protocol::ThreadContextSettingsSnapshot;
use codex_app_server_protocol::ThreadContextSettingsUpdate;
use codex_app_server_protocol::ThreadContextSettingsView;
use codex_app_server_protocol::ThreadContextTokenBasis;
use codex_app_server_protocol::ThreadContextUsage;
use codex_app_server_protocol::ThreadShakeThreshold;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use tokio::sync::watch;

const MAX_CONTEXT_ROWS: usize = 10;

struct ContextSettingsHeader(Vec<Line<'static>>);

impl Renderable for ContextSettingsHeader {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        Renderable::render(
            &Paragraph::new(word_wrap_lines(&self.0, usize::from(area.width))),
            area,
            buf,
        );
    }

    fn desired_height(&self, width: u16) -> u16 {
        word_wrap_lines(&self.0, usize::from(width.max(1))).len() as u16
    }
}

fn title_for_target(target: &ContextTarget) -> String {
    match target
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(label) => format!(
            "Context settings · {}",
            truncate_text(label, /*max_graphemes*/ 48)
        ),
        None => "Context settings".to_string(),
    }
}

fn back_item() -> SelectionItem {
    SelectionItem {
        name: "Back".to_string(),
        dismiss_on_select: true,
        ..Default::default()
    }
}

pub(crate) fn loading_view(
    target_label: Option<&str>,
    keymap: &ListKeymap,
) -> (SelectionViewParams, watch::Receiver<()>) {
    let (dismiss, dismissed) = watch::channel(());
    let title = match target_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(label) => format!(
            "Loading context settings · {}…",
            truncate_text(label, /*max_graphemes*/ 48)
        ),
        None => "Loading context settings…".to_string(),
    };
    let view = SelectionViewParams {
        view_id: Some(LOADING_VIEW_ID),
        picker_surface: PickerSurface::Panel,
        title: Some(title),
        subtitle: Some("Reading captured policy and usage without starting a turn".to_string()),
        footer_hint: Some(picker_hint_line_for_keymap(keymap)),
        items: vec![back_item()],
        allow_input_when_disconnected: true,
        on_cancel: Some(Box::new(move |_| {
            dismiss.send_replace(());
        })),
        ..SelectionViewParams::picker()
    };
    (view, dismissed)
}

pub(crate) fn load_error_view(
    target: &ContextTarget,
    error: String,
    keymap: &ListKeymap,
) -> SelectionViewParams {
    let header_lines = vec![
        Line::from(title_for_target(target).bold()),
        Line::from(error.red()),
        Line::from("No model turn, reload, or context maintenance was triggered.".dim()),
    ];
    SelectionViewParams {
        view_id: Some(MAIN_VIEW_ID),
        picker_surface: PickerSurface::Panel,
        header: Box::new(ContextSettingsHeader(header_lines)),
        header_gap: 0,
        footer_hint: Some(picker_hint_line_for_keymap(keymap)),
        items: vec![back_item()],
        allow_input_when_disconnected: true,
        ..SelectionViewParams::picker()
    }
}

pub(crate) fn main_view(
    target: &ContextTarget,
    response: &ThreadContextSettingsReadResponse,
    keymap: &ListKeymap,
    notice: Option<String>,
    selected_idx: Option<usize>,
    now: i64,
) -> (SelectionViewParams, watch::Receiver<()>) {
    let (dismiss, dismissed) = watch::channel(());
    let header_lines = build_header_lines(target, response, notice.as_deref(), now);
    let items = build_setting_items(target, response, &dismissed);
    let clamped_idx = selected_idx.map(|idx| idx.min(items.len().saturating_sub(1)));

    let params = SelectionViewParams {
        view_id: Some(MAIN_VIEW_ID),
        picker_surface: PickerSurface::Panel,
        max_visible_rows: MAX_CONTEXT_ROWS,
        header: Box::new(ContextSettingsHeader(header_lines)),
        header_gap: 0,
        row_display: SelectionRowDisplay::SingleLine,
        col_width_mode: ColumnWidthMode::AutoAllRows,
        description_layout: SelectionDescriptionLayout::SelectedBelowWhenNarrow {
            min_description_width: 40,
        },
        footer_note: Some(Line::from(
            "Tunes future requests only; does not run /shake or /compact or rewrite config.toml."
                .dim(),
        )),
        footer_hint: Some(picker_hint_line_for_keymap(keymap)),
        initial_selected_idx: clamped_idx,
        items,
        on_cancel: Some(Box::new(move |_| {
            dismiss.send_replace(());
        })),
        ..SelectionViewParams::picker()
    };
    (params, dismissed)
}

pub(crate) fn subpicker_view(
    target: &ContextTarget,
    response: &ThreadContextSettingsReadResponse,
    field: EditableField,
    keymap: &ListKeymap,
    dismissed: watch::Receiver<()>,
    selected_idx: usize,
) -> SelectionViewParams {
    let policy = &response.snapshot.policy;
    let effective = &policy.effective;
    let target_title = title_for_target(target);
    let (title, subtitle, items, initial_selected_idx) = match field {
        EditableField::ShakeThreshold => {
            let current = effective.shake_threshold;
            let presets: Vec<(&str, &str, ThreadShakeThreshold)> = vec![
                (
                    "Off",
                    "Disable automatic Shake and cold-resume Shake for this thread",
                    ThreadShakeThreshold::Off,
                ),
                (
                    "30% of raw window",
                    "Shake early at 30% of resolved raw context window",
                    ThreadShakeThreshold::Percent { percent: 30 },
                ),
                (
                    "40% of raw window",
                    "Shake at 40% of resolved raw context window",
                    ThreadShakeThreshold::Percent { percent: 40 },
                ),
                (
                    "50% of raw window",
                    "Shake at 50% of resolved raw context window",
                    ThreadShakeThreshold::Percent { percent: 50 },
                ),
                (
                    "60% of raw window",
                    "Shake at 60% of resolved raw context window",
                    ThreadShakeThreshold::Percent { percent: 60 },
                ),
                (
                    "75% of raw window",
                    "Shake at 75% of resolved raw context window",
                    ThreadShakeThreshold::Percent { percent: 75 },
                ),
                (
                    "120K tokens",
                    "Absolute raw-context token trigger at 120,000 tokens",
                    ThreadShakeThreshold::Tokens { tokens: 120_000 },
                ),
                (
                    "160K tokens",
                    "Absolute raw-context token trigger at 160,000 tokens",
                    ThreadShakeThreshold::Tokens { tokens: 160_000 },
                ),
                (
                    "200K tokens",
                    "Absolute raw-context token trigger at 200,000 tokens",
                    ThreadShakeThreshold::Tokens { tokens: 200_000 },
                ),
                (
                    "250K tokens",
                    "Absolute raw-context token trigger at 250,000 tokens",
                    ThreadShakeThreshold::Tokens { tokens: 250_000 },
                ),
            ];
            let initial = presets.iter().position(|(_, _, value)| *value == current);
            let mut items: Vec<SelectionItem> = presets
                .into_iter()
                .map(|(name, desc, value)| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let summary = format!(
                        "Set auto-shake threshold to {}",
                        format_shake_threshold(value)
                    );
                    SelectionItem {
                        name: name.to_string(),
                        description: Some(desc.to_string()),
                        is_current: value == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        shake_threshold: Some(value),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            items.push(custom_input_item(
                "Custom percent or tokens…",
                "Enter `off`, `1%`–`100%`, or a positive token count such as `180k`",
                target,
                response,
                CustomInputField::ShakeThreshold,
                dismissed,
                selected_idx,
            ));
            (
                format!("{target_title} · Auto-shake threshold"),
                format!(
                    "Current: {} (baseline: {}) · evaluated against raw model window before compaction",
                    format_shake_threshold(current),
                    format_shake_threshold(policy.baseline.shake_threshold),
                ),
                items,
                initial,
            )
        }
        EditableField::ShakeMinElidablePercent => {
            let current = effective.shake_min_elidable_percent;
            let presets = [10_i64, 20, 30, 40, 50];
            let initial = presets.iter().position(|value| *value == current);
            let mut items: Vec<SelectionItem> = presets
                .into_iter()
                .map(|value| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let summary = format!("Set auto-shake min elidable share to {value}%");
                    SelectionItem {
                        name: format!("{value}%"),
                        description: Some(format!(
                            "Skip auto-shake when preview frees less than {value}% of context"
                        )),
                        is_current: value == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        shake_min_elidable_percent: Some(value),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            items.push(custom_input_item(
                "Custom percent (0–100%)…",
                "Enter an integer from 0 to 100",
                target,
                response,
                CustomInputField::ShakeMinElidablePercent,
                dismissed,
                selected_idx,
            ));
            (
                format!("{target_title} · Auto-shake min elidable %"),
                format!(
                    "Current: {current}% (baseline: {}%) · anti-thrash floor on removable share",
                    policy.baseline.shake_min_elidable_percent
                ),
                items,
                initial,
            )
        }
        EditableField::ShakeMinSavingsTokens => {
            let current = effective.shake_min_savings_tokens;
            let presets = [0_i64, 2_000, 4_000, 8_000, 16_000];
            let initial = presets.iter().position(|value| *value == current);
            let mut items: Vec<SelectionItem> = presets
                .into_iter()
                .map(|value| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let label = format_tokens_compact(value);
                    let summary = format!("Set auto-shake min savings to {label}");
                    SelectionItem {
                        name: if value == 0 {
                            "0 tokens".to_string()
                        } else {
                            format!("{label} tokens")
                        },
                        description: Some(format!(
                            "Skip auto-shake when preview frees fewer than {label} tokens"
                        )),
                        is_current: value == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        shake_min_savings_tokens: Some(value),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            items.push(custom_input_item(
                "Custom tokens (≥ 0)…",
                "Enter 0 or a token count such as `4k` or `12000`",
                target,
                response,
                CustomInputField::ShakeMinSavingsTokens,
                dismissed,
                selected_idx,
            ));
            (
                format!("{target_title} · Auto-shake min savings"),
                format!(
                    "Current: {} (baseline: {}) · minimum freed tokens required to auto-shake",
                    format_tokens_compact(current),
                    format_tokens_compact(policy.baseline.shake_min_savings_tokens),
                ),
                items,
                initial,
            )
        }
        EditableField::CompactionThreshold => {
            let current = effective.compaction_threshold;
            let presets: Vec<(&str, &str, ThreadCompactionThreshold)> = vec![
                (
                    "Model default",
                    "Use the captured model's catalog default (bypasses configured token limits)",
                    ThreadCompactionThreshold::ModelDefault,
                ),
                (
                    "120K tokens",
                    "Trigger automatic compaction at 120,000 tokens (bounded by 90% in Total scope)",
                    ThreadCompactionThreshold::Tokens { tokens: 120_000 },
                ),
                (
                    "160K tokens",
                    "Trigger automatic compaction at 160,000 tokens (bounded by 90% in Total scope)",
                    ThreadCompactionThreshold::Tokens { tokens: 160_000 },
                ),
                (
                    "200K tokens",
                    "Trigger automatic compaction at 200,000 tokens (bounded by 90% in Total scope)",
                    ThreadCompactionThreshold::Tokens { tokens: 200_000 },
                ),
                (
                    "240K tokens",
                    "Trigger automatic compaction at 240,000 tokens (bounded by 90% in Total scope)",
                    ThreadCompactionThreshold::Tokens { tokens: 240_000 },
                ),
                (
                    "300K tokens",
                    "Trigger automatic compaction at 300,000 tokens (bounded by 90% in Total scope)",
                    ThreadCompactionThreshold::Tokens { tokens: 300_000 },
                ),
            ];
            let initial = presets.iter().position(|(_, _, value)| *value == current);
            let mut items: Vec<SelectionItem> = presets
                .into_iter()
                .map(|(name, desc, value)| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let summary = format!(
                        "Set compaction threshold to {}",
                        format_compaction_threshold(value)
                    );
                    SelectionItem {
                        name: name.to_string(),
                        description: Some(desc.to_string()),
                        is_current: value == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        compaction_threshold: Some(value),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            items.push(custom_input_item(
                "Custom tokens…",
                "Enter `default` or a positive token count such as `180k` (no Off option)",
                target,
                response,
                CustomInputField::CompactionThreshold,
                dismissed,
                selected_idx,
            ));
            (
                format!("{target_title} · Compaction threshold"),
                format!(
                    "Current: {} (baseline: {}) · automatic compaction has no Off setting",
                    format_compaction_threshold(current),
                    format_compaction_threshold(policy.baseline.compaction_threshold),
                ),
                items,
                initial,
            )
        }
        EditableField::CompactionScope => {
            let current = effective.compaction_scope;
            let scopes = [
                (
                    "Total",
                    "Count full prompt tokens against the compaction threshold (90% model-window upper bound)",
                    AutoCompactTokenLimitScope::Total,
                ),
                (
                    "Body after prefix",
                    "Count only conversation body tokens after system/tool prefix; usable-window and child active-cap admission remain full-request",
                    AutoCompactTokenLimitScope::BodyAfterPrefix,
                ),
            ];
            let initial = scopes.iter().position(|(_, _, scope)| *scope == current);
            let items = scopes
                .into_iter()
                .map(|(name, desc, scope)| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let summary = format!("Set compaction scope to {}", format_scope(scope));
                    SelectionItem {
                        name: name.to_string(),
                        description: Some(desc.to_string()),
                        is_current: scope == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        compaction_scope: Some(scope),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            (
                format!("{target_title} · Compaction scope"),
                format!(
                    "Current: {} (baseline: {}) · separate from full usable-window admission",
                    format_scope(current),
                    format_scope(policy.baseline.compaction_scope),
                ),
                items,
                initial,
            )
        }
        EditableField::PostTurnCompactionPercent => {
            let current = effective.post_turn_compaction_percent;
            let presets = [0_u8, 60, 70, 75, 80, 85, 90];
            let initial = presets.iter().position(|value| *value == current);
            let mut items: Vec<SelectionItem> = presets
                .into_iter()
                .map(|value| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let label = format_post_turn_percent(value);
                    let summary = format!("Set post-turn compaction to {label}");
                    SelectionItem {
                        name: label,
                        description: Some(if value == 0 {
                            "Disable automatic compaction after turn completion".to_string()
                        } else {
                            format!(
                                "Compact after turn completion when context reaches {value}% of usable model window"
                            )
                        }),
                        is_current: value == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        post_turn_compaction_percent: Some(value),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            items.push(custom_input_item(
                "Custom percent (0–100%)…",
                "Enter `off` or 0–100 (% of usable full model window)",
                target,
                response,
                CustomInputField::PostTurnCompactionPercent,
                dismissed,
                selected_idx,
            ));
            (
                format!("{target_title} · Post-turn compaction %"),
                format!(
                    "Current: {} (baseline: {}) · % of usable model window after turn completion",
                    format_post_turn_percent(current),
                    format_post_turn_percent(policy.baseline.post_turn_compaction_percent),
                ),
                items,
                initial,
            )
        }
        EditableField::ChildReductionThresholdTokens => {
            let current = effective.child_reduction_threshold_tokens;
            let presets = [120_000_i64, 160_000, 200_000, 272_000, 400_000];
            let initial = presets.iter().position(|value| *value == current);
            let is_child = is_child_view(target, policy);
            let mut items: Vec<SelectionItem> = presets
                .into_iter()
                .map(|value| {
                    let target = target.clone();
                    let dismissed = dismissed.clone();
                    let label = format_tokens_compact(value);
                    let summary = format!("Set child reduction threshold to {label}");
                    SelectionItem {
                        name: format!("{label} tokens"),
                        description: Some(if is_child {
                            format!(
                                "Cap this child's complete prepared request and inherited limits at {label} (bounded by usable window)"
                            )
                        } else {
                            format!(
                                "Default token cap inherited by spawned descendants ({label}; does not cap root)"
                            )
                        }),
                        is_current: value == current,
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::ContextSettings(Event::Update {
                                target: target.clone(),
                                update: ThreadContextSettingsUpdate::Patch {
                                    overrides: ThreadContextSettingsOverrides {
                                        child_reduction_threshold_tokens: Some(value),
                                        ..Default::default()
                                    },
                                },
                                summary: summary.clone(),
                                dismissed: dismissed.clone(),
                                selected_idx,
                            }));
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
            items.push(custom_input_item(
                "Custom tokens (> 0)…",
                "Enter a positive token count such as `150k` or `272000`",
                target,
                response,
                CustomInputField::ChildReductionThresholdTokens,
                dismissed,
                selected_idx,
            ));
            (
                format!("{target_title} · Child reduction threshold"),
                format!(
                    "Current: {} (baseline: {}) · {}",
                    format_tokens_compact(current),
                    format_tokens_compact(policy.baseline.child_reduction_threshold_tokens),
                    if is_child {
                        "caps this child's full prepared request (separate from compaction body scope)"
                    } else {
                        "descendant default inherited by new subagents (does not cap root)"
                    }
                ),
                items,
                initial,
            )
        }
    };

    SelectionViewParams {
        view_id: Some(SUBPICKER_VIEW_ID),
        picker_surface: PickerSurface::Panel,
        title: Some(title),
        subtitle: Some(subtitle),
        footer_hint: Some(picker_hint_line_for_keymap(keymap)),
        initial_selected_idx,
        items,
        ..SelectionViewParams::picker()
    }
}

pub(crate) fn custom_prompt_view(
    target: ContextTarget,
    response: Box<ThreadContextSettingsReadResponse>,
    field: CustomInputField,
    dismissed: watch::Receiver<()>,
    selected_idx: usize,
    app_event_tx: AppEventSender,
) -> CustomPromptView {
    let effective = &response.snapshot.policy.effective;
    let (title, placeholder, initial_text) = match field {
        CustomInputField::ShakeThreshold => (
            "Auto-shake threshold".to_string(),
            "Enter `off`, `1%`–`100%`, or tokens such as `160k`".to_string(),
            match effective.shake_threshold {
                ThreadShakeThreshold::Off => "off".to_string(),
                ThreadShakeThreshold::Percent { percent } => format!("{percent}%"),
                ThreadShakeThreshold::Tokens { tokens } => tokens.to_string(),
            },
        ),
        CustomInputField::ShakeMinElidablePercent => (
            "Auto-shake min elidable percent".to_string(),
            "Enter an integer from 0 to 100 (for example `30%`)".to_string(),
            effective.shake_min_elidable_percent.to_string(),
        ),
        CustomInputField::ShakeMinSavingsTokens => (
            "Auto-shake min savings tokens".to_string(),
            "Enter 0 or a token count such as `4k` or `4000`".to_string(),
            effective.shake_min_savings_tokens.to_string(),
        ),
        CustomInputField::CompactionThreshold => (
            "Compaction threshold".to_string(),
            "Enter `default` or a positive token count such as `200k`".to_string(),
            match effective.compaction_threshold {
                ThreadCompactionThreshold::ModelDefault => "default".to_string(),
                ThreadCompactionThreshold::Tokens { tokens } => tokens.to_string(),
            },
        ),
        CustomInputField::PostTurnCompactionPercent => (
            "Post-turn compaction percent".to_string(),
            "Enter `off` or 0–100 (% of usable model window)".to_string(),
            effective.post_turn_compaction_percent.to_string(),
        ),
        CustomInputField::ChildReductionThresholdTokens => (
            "Child reduction threshold tokens".to_string(),
            "Enter a positive token count such as `120k` or `272000`".to_string(),
            effective.child_reduction_threshold_tokens.to_string(),
        ),
    };
    let context_label = Some(title_for_target(&target));
    CustomPromptView::new(
        title,
        placeholder,
        initial_text,
        context_label,
        Box::new(move |raw_input| {
            app_event_tx.send(AppEvent::ContextSettings(Event::ApplyCustom {
                target: target.clone(),
                response: response.clone(),
                field,
                raw_input,
                dismissed: dismissed.clone(),
                selected_idx,
            }));
        }),
    )
}

fn custom_input_item(
    name: &str,
    description: &str,
    target: &ContextTarget,
    response: &ThreadContextSettingsReadResponse,
    field: CustomInputField,
    dismissed: watch::Receiver<()>,
    selected_idx: usize,
) -> SelectionItem {
    let target = target.clone();
    let response = Box::new(response.clone());
    SelectionItem {
        name: name.to_string(),
        description: Some(description.to_string()),
        actions: vec![Box::new(move |tx| {
            tx.send(AppEvent::ContextSettings(Event::PromptCustom {
                target: target.clone(),
                response: response.clone(),
                field,
                dismissed: dismissed.clone(),
                selected_idx,
            }));
        })],
        dismiss_on_select: true,
        ..Default::default()
    }
}

fn build_header_lines(
    target: &ContextTarget,
    response: &ThreadContextSettingsReadResponse,
    notice: Option<&str>,
    now: i64,
) -> Vec<Line<'static>> {
    let snapshot = &response.snapshot;
    let policy = &snapshot.policy;
    let mut lines = vec![Line::from(title_for_target(target).bold())];

    if let Some(notice) = notice.filter(|text| !text.trim().is_empty()) {
        lines.push(Line::from(
            notice.to_string().fg(crate::style::accent_color()),
        ));
    }

    lines.push(revision_line(snapshot, &response.applies_at));
    lines.push(model_and_window_line(policy));
    lines.push(effective_limits_line(policy));
    lines.push(child_policy_line(target, policy));
    lines.push(captured_usage_line(response.usage.as_ref(), policy, now));
    lines
}

fn revision_line(snapshot: &ThreadContextSettingsSnapshot, applies_at: &str) -> Line<'static> {
    let timing = format_applies_at(applies_at);
    if snapshot.pending_next_request {
        let detail = match snapshot.captured_revision {
            Some(captured) => format!(
                "pending {timing} (published rev {}, in-flight rev {captured} keeps prior settings)",
                snapshot.published_revision
            ),
            None => format!(
                "pending {timing} (published rev {}, no request captured yet)",
                snapshot.published_revision
            ),
        };
        Line::from(vec![
            "Timing: ".dim(),
            Span::styled(detail, crate::style::warning_notice_style()).bold(),
        ])
    } else {
        let detail = match snapshot.captured_revision {
            Some(captured) => format!(
                "active on rev {captured} (published rev {}) · edits apply at {timing}",
                snapshot.published_revision
            ),
            None => format!(
                "rev {} (no request captured yet) · edits apply at {timing}",
                snapshot.published_revision
            ),
        };
        Line::from(vec!["Timing: ".dim(), Span::from(detail)])
    }
}

fn model_and_window_line(policy: &ThreadContextSettingsView) -> Line<'static> {
    let model = non_empty_or(&policy.model, "unknown");
    let provider = non_empty_or(&policy.model_provider_id, "unknown");
    let raw_window = positive_tokens(policy.resolved_context_window);
    let usable_window = positive_tokens(policy.usable_context_window);
    Line::from(vec![
        "Model: ".dim(),
        Span::from(format!(
            "{model} ({provider}) · window {raw_window} raw / {usable_window} usable"
        )),
    ])
}

fn effective_limits_line(policy: &ThreadContextSettingsView) -> Line<'static> {
    let shake = match (
        policy.effective.shake_threshold,
        policy.shake_threshold_tokens.filter(|tokens| *tokens > 0),
    ) {
        (ThreadShakeThreshold::Off, _) => "Shake off".to_string(),
        (ThreadShakeThreshold::Percent { percent }, Some(tokens)) => {
            format!("Shake {percent}% ({} raw)", format_tokens_compact(tokens))
        }
        (ThreadShakeThreshold::Percent { percent }, None) => {
            format!("Shake {percent}% (window unknown)")
        }
        (ThreadShakeThreshold::Tokens { tokens }, Some(effective)) if effective != tokens => {
            format!(
                "Shake {} (capped at {})",
                format_tokens_compact(tokens),
                format_tokens_compact(effective)
            )
        }
        (ThreadShakeThreshold::Tokens { tokens }, _) => {
            format!("Shake {} (raw)", format_tokens_compact(tokens))
        }
    };

    let scope = format_scope_short(policy.effective.compaction_scope);
    let compact = match policy
        .compaction_scope_token_limit
        .filter(|tokens| *tokens > 0)
    {
        Some(limit) => format!("Compact {} ({scope})", format_tokens_compact(limit)),
        None => format!(
            "Compact {} ({scope})",
            format_compaction_threshold(policy.effective.compaction_threshold)
        ),
    };

    let usable = positive_tokens(policy.usable_context_window);
    Line::from(vec![
        "Limits: ".dim(),
        Span::from(format!("{shake} · {compact} · Usable admission {usable}")),
    ])
}

fn child_policy_line(target: &ContextTarget, policy: &ThreadContextSettingsView) -> Line<'static> {
    if is_child_view(target, policy) {
        let usable = positive_tokens(policy.usable_context_window);
        let text = match (
            policy.effective.child_reduction_enabled,
            policy
                .inherited_child_active_cap
                .filter(|tokens| *tokens > 0),
            policy
                .inherited_child_default_tokens
                .filter(|tokens| *tokens > 0),
        ) {
            (true, Some(active_cap), Some(default_tokens)) if default_tokens != active_cap => {
                format!(
                    "active cap {} full request (inherited default {}; separate from compaction body scope)",
                    format_tokens_compact(active_cap),
                    format_tokens_compact(default_tokens)
                )
            }
            (true, Some(active_cap), _) => {
                format!(
                    "active cap {} full request (separate from compaction body scope)",
                    format_tokens_compact(active_cap)
                )
            }
            (false, _, Some(default_tokens)) => format!(
                "cap off (inherited default {}; usable window {usable} still applies)",
                format_tokens_compact(default_tokens)
            ),
            (false, _, None) => {
                format!("cap off (usable window {usable} still applies)")
            }
            (true, None, Some(default_tokens)) => format!(
                "inherited default {} (active cap unknown; usable window {usable} still applies)",
                format_tokens_compact(default_tokens)
            ),
            (true, None, None) => {
                format!("active cap unknown (usable window {usable} still applies)")
            }
        };
        Line::from(vec!["Child policy: ".dim(), Span::from(text)])
    } else {
        let text = if policy.effective.child_reduction_enabled {
            let effective_default =
                format_tokens_compact(policy.effective.child_reduction_threshold_tokens);
            match policy
                .inherited_child_default_tokens
                .filter(|tokens| *tokens > 0)
            {
                Some(inherited)
                    if inherited != policy.effective.child_reduction_threshold_tokens =>
                {
                    format!(
                        "{effective_default} for spawned descendants (inherited {}; does not cap root)",
                        format_tokens_compact(inherited)
                    )
                }
                _ => format!("{effective_default} for spawned descendants (does not cap root)"),
            }
        } else {
            "off for spawned descendants (usable model window still applies)".to_string()
        };
        Line::from(vec!["Child defaults: ".dim(), Span::from(text)])
    }
}

fn captured_usage_line(
    usage: Option<&ThreadContextUsage>,
    policy: &ThreadContextSettingsView,
    now: i64,
) -> Line<'static> {
    let Some(usage) = usage else {
        return Line::from(vec![
            "Captured usage: ".dim(),
            "none (no request captured yet; inspecting does not run a model)".dim(),
        ]);
    };

    let active = if usage.active_tokens < 0 {
        "unknown".to_string()
    } else {
        format_tokens_compact(usage.active_tokens)
    };
    let basis = match usage.basis {
        ThreadContextTokenBasis::Usage => "usage + estimate",
        ThreadContextTokenBasis::Estimate => "estimate only",
    };
    let captured_model = match usage
        .selected_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        Some(model) if !policy.model.is_empty() && model != policy.model => {
            format!(
                "{} (prior model)",
                truncate_text(model, /*max_graphemes*/ 48)
            )
        }
        Some(model) => truncate_text(model, /*max_graphemes*/ 48),
        None => "model unknown".to_string(),
    };
    let observed = format_age(usage.observed_at, now);
    let provider = format_age(usage.provider_usage_at, now);

    let mut parts = vec![
        active,
        basis.to_string(),
        captured_model,
        format!("observed {observed}"),
        format!("provider {provider}"),
    ];
    if let Some(window) = usage.model_window_tokens.filter(|tokens| *tokens > 0)
        && Some(window) != policy.resolved_context_window
        && Some(window) != policy.usable_context_window
    {
        parts.push(format!("captured window {}", format_tokens_compact(window)));
    }
    if let Some(watermark) = usage.shake_watermark {
        parts.push(format!("watermark {watermark} items sealed"));
    }
    if let Some(reduction) = &usage.last_reduction {
        let outcome = match reduction.outcome {
            ThreadContextReductionOutcome::Shaken => "shaken",
            ThreadContextReductionOutcome::Compacted => "compacted",
            ThreadContextReductionOutcome::Insufficient => "insufficient",
            ThreadContextReductionOutcome::Failed => "failed",
            ThreadContextReductionOutcome::Cancelled => "cancelled",
        };
        let before = if reduction.before_tokens < 0 {
            "unknown".to_string()
        } else {
            format_tokens_compact(reduction.before_tokens)
        };
        let after = reduction
            .after_tokens
            .filter(|tokens| *tokens >= 0)
            .map(format_tokens_compact)
            .unwrap_or_else(|| "unknown".to_string());
        let age = format_age(Some(reduction.completed_at), now);
        parts.push(format!("last {outcome} {before}→{after} ({age})"));
    }
    Line::from(vec![
        "Captured usage: ".dim(),
        Span::from(parts.join(" · ")),
    ])
}

fn build_setting_items(
    target: &ContextTarget,
    response: &ThreadContextSettingsReadResponse,
    dismissed: &watch::Receiver<()>,
) -> Vec<SelectionItem> {
    let policy = &response.snapshot.policy;
    let requested = &policy.requested;
    let baseline = &policy.baseline;
    let effective = &policy.effective;
    let is_child = is_child_view(target, policy);

    let mut items = Vec::with_capacity(MAX_CONTEXT_ROWS);

    // 0. Auto-shake threshold
    let shake_tag = format_value_tag(
        &format_shake_threshold(effective.shake_threshold),
        requested.shake_threshold.is_some(),
    );
    let shake_desc = describe_setting(
        requested.shake_threshold.is_some(),
        &format_shake_threshold(baseline.shake_threshold),
        "Raw-window auto-shake trigger before compaction",
    );
    items.push(subpicker_row(
        "Auto-shake threshold",
        shake_tag,
        shake_desc,
        target,
        response,
        EditableField::ShakeThreshold,
        dismissed,
        /*selected_idx*/ 0,
    ));

    // 1. Auto-shake cold resume
    let next_cold_resume = !effective.shake_cold_resume;
    let cold_tag = format_value_tag(
        format_bool(effective.shake_cold_resume),
        requested.shake_cold_resume.is_some(),
    );
    let cold_desc = describe_setting(
        requested.shake_cold_resume.is_some(),
        format_bool(baseline.shake_cold_resume),
        "Shake once after prompt-cache TTL expires (suppressed when threshold is Off)",
    );
    items.push(toggle_row(
        "Auto-shake cold resume",
        cold_tag,
        cold_desc,
        target,
        ThreadContextSettingsOverrides {
            shake_cold_resume: Some(next_cold_resume),
            ..Default::default()
        },
        format!(
            "Turned auto-shake cold resume {}",
            if next_cold_resume { "on" } else { "off" }
        ),
        dismissed,
        /*selected_idx*/ 1,
    ));

    // 2. Auto-shake min elidable %
    let min_elidable_tag = format_value_tag(
        &format!("{}%", effective.shake_min_elidable_percent),
        requested.shake_min_elidable_percent.is_some(),
    );
    let min_elidable_desc = describe_setting(
        requested.shake_min_elidable_percent.is_some(),
        &format!("{}%", baseline.shake_min_elidable_percent),
        "Minimum removable context share (0–100%) to auto-shake",
    );
    items.push(subpicker_row(
        "Auto-shake min elidable",
        min_elidable_tag,
        min_elidable_desc,
        target,
        response,
        EditableField::ShakeMinElidablePercent,
        dismissed,
        /*selected_idx*/ 2,
    ));

    // 3. Auto-shake min savings
    let min_savings_tag = format_value_tag(
        &format_tokens_compact(effective.shake_min_savings_tokens),
        requested.shake_min_savings_tokens.is_some(),
    );
    let min_savings_desc = describe_setting(
        requested.shake_min_savings_tokens.is_some(),
        &format_tokens_compact(baseline.shake_min_savings_tokens),
        "Minimum freed tokens (≥ 0) required to auto-shake",
    );
    items.push(subpicker_row(
        "Auto-shake min savings",
        min_savings_tag,
        min_savings_desc,
        target,
        response,
        EditableField::ShakeMinSavingsTokens,
        dismissed,
        /*selected_idx*/ 3,
    ));

    // 4. Compaction threshold
    let compact_tag = format_value_tag(
        &format_compaction_threshold(effective.compaction_threshold),
        requested.compaction_threshold.is_some(),
    );
    let compact_desc = describe_setting(
        requested.compaction_threshold.is_some(),
        &format_compaction_threshold(baseline.compaction_threshold),
        "Automatic compaction limit (no Off; 90% cap in Total scope)",
    );
    items.push(subpicker_row(
        "Compaction threshold",
        compact_tag,
        compact_desc,
        target,
        response,
        EditableField::CompactionThreshold,
        dismissed,
        /*selected_idx*/ 4,
    ));

    // 5. Compaction scope
    let scope_tag = format_value_tag(
        format_scope(effective.compaction_scope),
        requested.compaction_scope.is_some(),
    );
    let scope_desc = describe_setting(
        requested.compaction_scope.is_some(),
        format_scope(baseline.compaction_scope),
        "Count full prompt (Total) or body after prefix (distinct from usable-window admission)",
    );
    items.push(subpicker_row(
        "Compaction scope",
        scope_tag,
        scope_desc,
        target,
        response,
        EditableField::CompactionScope,
        dismissed,
        /*selected_idx*/ 5,
    ));

    // 6. Post-turn compaction %
    let post_turn_tag = format_value_tag(
        &format_post_turn_percent(effective.post_turn_compaction_percent),
        requested.post_turn_compaction_percent.is_some(),
    );
    let post_turn_desc = describe_setting(
        requested.post_turn_compaction_percent.is_some(),
        &format_post_turn_percent(baseline.post_turn_compaction_percent),
        "Compact after turn completion at % of usable model window (0 = off)",
    );
    items.push(subpicker_row(
        "Post-turn compaction",
        post_turn_tag,
        post_turn_desc,
        target,
        response,
        EditableField::PostTurnCompactionPercent,
        dismissed,
        /*selected_idx*/ 6,
    ));

    // 7. Child reduction cap
    let next_child_enabled = !effective.child_reduction_enabled;
    let child_enabled_tag = format_value_tag(
        format_bool(effective.child_reduction_enabled),
        requested.child_reduction_enabled.is_some(),
    );
    let child_enabled_desc = describe_setting(
        requested.child_reduction_enabled.is_some(),
        format_bool(baseline.child_reduction_enabled),
        if is_child {
            "Enforce child cap on this thread's complete prepared request"
        } else {
            "Default reduction cap for spawned descendants (does not cap root)"
        },
    );
    items.push(toggle_row(
        "Child reduction cap",
        child_enabled_tag,
        child_enabled_desc,
        target,
        ThreadContextSettingsOverrides {
            child_reduction_enabled: Some(next_child_enabled),
            ..Default::default()
        },
        format!(
            "Turned child reduction cap {}",
            if next_child_enabled { "on" } else { "off" }
        ),
        dismissed,
        /*selected_idx*/ 7,
    ));

    // 8. Child reduction threshold
    let child_threshold_tag = format_value_tag(
        &format_tokens_compact(effective.child_reduction_threshold_tokens),
        requested.child_reduction_threshold_tokens.is_some(),
    );
    let child_threshold_desc = describe_setting(
        requested.child_reduction_threshold_tokens.is_some(),
        &format_tokens_compact(baseline.child_reduction_threshold_tokens),
        if is_child {
            "Full-request token cap for this child (bounded by usable window)"
        } else {
            "Default token cap inherited by new descendants (does not cap root)"
        },
    );
    items.push(subpicker_row(
        "Child reduction threshold",
        child_threshold_tag,
        child_threshold_desc,
        target,
        response,
        EditableField::ChildReductionThresholdTokens,
        dismissed,
        /*selected_idx*/ 8,
    ));

    // 9. Reset to defaults
    let overrides_count = count_overrides(requested);
    let reset_target = target.clone();
    let reset_dismissed = dismissed.clone();
    let reset_item = if overrides_count > 0 {
        let noun = if overrides_count == 1 {
            "override"
        } else {
            "overrides"
        };
        SelectionItem {
            name: "Reset to defaults".to_string(),
            category_tag: Some(format!("{overrides_count} {noun}")),
            description: Some(
                "Clear this thread's overrides and restore configured or inherited baseline"
                    .to_string(),
            ),
            actions: vec![Box::new(move |tx| {
                tx.send(AppEvent::ContextSettings(Event::Update {
                    target: reset_target.clone(),
                    update: ThreadContextSettingsUpdate::Reset,
                    summary: "Reset thread context settings to baseline".to_string(),
                    dismissed: reset_dismissed.clone(),
                    selected_idx: 9,
                }));
            })],
            dismiss_on_select: false,
            ..Default::default()
        }
    } else {
        SelectionItem {
            name: "Reset to defaults".to_string(),
            category_tag: Some("At baseline".to_string()),
            description: Some(
                "No thread overrides active; already using configured or inherited baseline"
                    .to_string(),
            ),
            is_disabled: true,
            ..Default::default()
        }
    };
    items.push(reset_item);

    let pad_width = items
        .iter()
        .filter_map(|item| item.category_tag.as_deref())
        .map(str::len)
        .max()
        .unwrap_or(0)
        .min(22);
    for item in &mut items {
        if let Some(tag) = item.category_tag.as_mut() {
            *tag = format!("{tag:<pad_width$} ");
        }
    }

    items
}

#[allow(clippy::too_many_arguments)]
fn subpicker_row(
    name: &str,
    category_tag: String,
    description: String,
    target: &ContextTarget,
    response: &ThreadContextSettingsReadResponse,
    field: EditableField,
    dismissed: &watch::Receiver<()>,
    selected_idx: usize,
) -> SelectionItem {
    let target = target.clone();
    let response = Box::new(response.clone());
    let dismissed = dismissed.clone();
    SelectionItem {
        name: name.to_string(),
        category_tag: Some(category_tag),
        description: Some(description),
        actions: vec![Box::new(move |tx| {
            tx.send(AppEvent::ContextSettings(Event::Edit {
                target: target.clone(),
                response: response.clone(),
                field,
                dismissed: dismissed.clone(),
                selected_idx,
            }));
        })],
        dismiss_on_select: false,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn toggle_row(
    name: &str,
    category_tag: String,
    description: String,
    target: &ContextTarget,
    overrides: ThreadContextSettingsOverrides,
    summary: String,
    dismissed: &watch::Receiver<()>,
    selected_idx: usize,
) -> SelectionItem {
    let target = target.clone();
    let dismissed = dismissed.clone();
    SelectionItem {
        name: name.to_string(),
        category_tag: Some(category_tag),
        description: Some(description),
        actions: vec![Box::new(move |tx| {
            tx.send(AppEvent::ContextSettings(Event::Update {
                target: target.clone(),
                update: ThreadContextSettingsUpdate::Patch {
                    overrides: overrides.clone(),
                },
                summary: summary.clone(),
                dismissed: dismissed.clone(),
                selected_idx,
            }));
        })],
        dismiss_on_select: false,
        ..Default::default()
    }
}

pub(crate) fn is_child_view(target: &ContextTarget, policy: &ThreadContextSettingsView) -> bool {
    target.is_child || policy.inherited_child_active_cap.is_some()
}

pub(crate) fn format_shake_threshold(threshold: ThreadShakeThreshold) -> String {
    match threshold {
        ThreadShakeThreshold::Off => "Off".to_string(),
        ThreadShakeThreshold::Percent { percent } => format!("{percent}%"),
        ThreadShakeThreshold::Tokens { tokens } => format_tokens_compact(tokens),
    }
}

pub(crate) fn format_compaction_threshold(threshold: ThreadCompactionThreshold) -> String {
    match threshold {
        ThreadCompactionThreshold::ModelDefault => "Model default".to_string(),
        ThreadCompactionThreshold::Tokens { tokens } => format_tokens_compact(tokens),
    }
}

pub(crate) fn format_scope(scope: AutoCompactTokenLimitScope) -> &'static str {
    match scope {
        AutoCompactTokenLimitScope::Total => "Total",
        AutoCompactTokenLimitScope::BodyAfterPrefix => "Body after prefix",
    }
}

fn format_scope_short(scope: AutoCompactTokenLimitScope) -> &'static str {
    match scope {
        AutoCompactTokenLimitScope::Total => "total",
        AutoCompactTokenLimitScope::BodyAfterPrefix => "body after prefix",
    }
}

pub(crate) fn format_post_turn_percent(percent: u8) -> String {
    if percent == 0 {
        "Off (0%)".to_string()
    } else {
        format!("{percent}%")
    }
}

fn format_bool(enabled: bool) -> &'static str {
    if enabled { "On" } else { "Off" }
}

fn format_value_tag(value: &str, overridden: bool) -> String {
    if overridden {
        format!("{value} (override)")
    } else if value == "Model default" {
        value.to_string()
    } else {
        format!("{value} (default)")
    }
}

fn describe_setting(overridden: bool, baseline: &str, detail: &str) -> String {
    if overridden {
        format!("Override (baseline {baseline}) · {detail}")
    } else {
        detail.to_string()
    }
}

fn format_applies_at(applies_at: &str) -> String {
    match applies_at {
        "next_uncaptured_request" => "next uncaptured request".to_string(),
        other if other.trim().is_empty() => "next uncaptured request".to_string(),
        other => other.to_string(),
    }
}

fn non_empty_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    }
}

fn positive_tokens(tokens: Option<i64>) -> String {
    tokens
        .filter(|value| *value > 0)
        .map(format_tokens_compact)
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_age(at: Option<i64>, now: i64) -> String {
    let Some(seconds) = at
        .filter(|at| *at > 0 && *at <= now)
        .map(|at| now.saturating_sub(at))
    else {
        return "unknown".to_string();
    };
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86400)
    }
}

pub(crate) fn count_overrides(overrides: &ThreadContextSettingsOverrides) -> usize {
    usize::from(overrides.shake_threshold.is_some())
        + usize::from(overrides.shake_cold_resume.is_some())
        + usize::from(overrides.shake_min_elidable_percent.is_some())
        + usize::from(overrides.shake_min_savings_tokens.is_some())
        + usize::from(overrides.compaction_threshold.is_some())
        + usize::from(overrides.compaction_scope.is_some())
        + usize::from(overrides.post_turn_compaction_percent.is_some())
        + usize::from(overrides.child_reduction_enabled.is_some())
        + usize::from(overrides.child_reduction_threshold_tokens.is_some())
}
