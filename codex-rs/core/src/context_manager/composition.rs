//! Bounded, side-effect-free on-demand context composition snapshots.
//!
//! Keeps three concepts separate:
//! 1. Current materialized history composition (`composition`),
//! 2. The immutable sealed prefix retained by Shake (`sealed_prefix`), and
//! 3. Optional prospective Shake savings (`prospective_shake`), computed only when explicitly
//!    requested via the copied `estimate_shake` estimator without mutating history, watermark,
//!    or recovery artifacts.
//!
//! Captured prepared-request / provider-usage metadata (`prepared_request`) is surfaced with
//! explicit scope, basis, staleness, and original timestamps without refreshing or fabricating
//! unavailable values.

use super::ContextManager;
use crate::agent::types::AgentContextUsage;
use crate::agent::types::ContextReductionRecord;
use crate::agent::types::ContextTokenBasis;
use crate::artifacts::ArtifactStore;
use crate::shake::MANUAL_PROTECT_TOKENS;
use crate::shake::preview::estimate_shake;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ShakeMode;
use codex_utils_output_truncation::approx_token_count;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;

/// Hard cap on aggregate composition categories returned in one snapshot.
pub(crate) const MAX_COMPOSITION_CATEGORIES: usize = 12;
/// Hard cap on serialized UTF-8 byte length of one inspection snapshot.
pub(crate) const MAX_COMPOSITION_SERIALIZED_BYTES: usize = 4096;
/// Hard cap on approximate model tokens for one serialized inspection snapshot.
pub(crate) const MAX_COMPOSITION_TOKENS: usize = 768;

const CATEGORY_SYSTEM_AND_DEVELOPER: &str = "system_and_developer";
const CATEGORY_USER_MESSAGES: &str = "user_messages";
const CATEGORY_ASSISTANT_MESSAGES: &str = "assistant_messages";
const CATEGORY_AGENT_MESSAGES: &str = "agent_messages";
const CATEGORY_TOOL_CALLS: &str = "tool_calls";
const CATEGORY_TOOL_OUTPUTS: &str = "tool_outputs";
const CATEGORY_REASONING: &str = "reasoning";
const CATEGORY_COMPACTION: &str = "compaction";
const CATEGORY_TOOL_DECLARATIONS: &str = "tool_declarations";
pub(crate) const CATEGORY_OTHER: &str = "other";

const MAX_AGENT_NAME_BYTES: usize = 256;
const MAX_SELECTED_MODEL_BYTES: usize = 128;
const MAX_UNAVAILABLE_REASON_BYTES: usize = 160;

/// Scope of a reported token measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextMeasurementScope {
    /// Current materialized conversation history items only (excludes request overhead).
    MaterializedHistory,
    /// Last prepared model request captured during turn admission or sampling.
    PreparedRequest,
}

/// Basis of a local composition or Shake estimate. Never claims exact provider token counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CompositionBasis {
    LocalEstimate,
}

/// Availability and freshness of provider-reported token usage relative to current history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProviderUsageStatus {
    /// Provider usage was reported and no newer history items have been appended since.
    Current,
    /// Provider usage was reported earlier, and newer history items were appended afterward.
    Stale,
    /// No provider token usage measurement is available; values are local estimates only.
    Unavailable,
}

/// Runtime state of the inspected target at capture time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TargetInspectionStatus {
    LoadedActive,
    LoadedIdle,
    Unloaded,
}

/// Aggregate count and coarse token estimate for one response-item category.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompositionCategory {
    pub(crate) category: String,
    pub(crate) item_count: usize,
    pub(crate) estimated_tokens: i64,
}

/// Aggregate breakdown of materialized conversation history by stable response-item category.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HistoryComposition {
    pub(crate) scope: ContextMeasurementScope,
    pub(crate) basis: CompositionBasis,
    pub(crate) total_items: usize,
    pub(crate) total_estimated_tokens: i64,
    pub(crate) categories: Vec<CompositionCategory>,
}

/// Accounting for the immutable Shake sealed prefix, kept separate from total composition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SealedPrefixSummary {
    pub(crate) scope: ContextMeasurementScope,
    pub(crate) basis: CompositionBasis,
    pub(crate) valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sealed_item_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sealed_estimated_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unsealed_item_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unsealed_estimated_tokens: Option<i64>,
}

/// Last captured prepared-request / provider-usage observation, preserved without refreshing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreparedRequestSummary {
    pub(crate) scope: ContextMeasurementScope,
    pub(crate) basis: ContextTokenBasis,
    pub(crate) provider_status: ProviderUsageStatus,
    pub(crate) active_tokens: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prepared_request_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model_window_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selected_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) child_policy_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) child_active_cap_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) captured_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_usage_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_tokens_since_provider_usage: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_reduction: Option<ContextReductionRecord>,
}

/// Hypothetical Shake savings measured on a copied history snapshot without side effects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProspectiveShakeSummary {
    pub(crate) mode: ShakeMode,
    pub(crate) scope: ContextMeasurementScope,
    pub(crate) basis: CompositionBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) watermark: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_tokens_before: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_tokens_after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_removable_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool_outputs_elidable: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text_blocks_elidable: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) images_droppable: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) thinking_blocks_droppable: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unavailable_reason: Option<String>,
}

/// Bounded on-demand context inspection snapshot for self or an authorized descendant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextCompositionSnapshot {
    pub(crate) agent_name: String,
    pub(crate) target_status: TargetInspectionStatus,
    pub(crate) observed_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) composition: Option<HistoryComposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sealed_prefix: Option<SealedPrefixSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prepared_request: Option<PreparedRequestSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prospective_shake: Option<ProspectiveShakeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unavailable_reason: Option<String>,
}

/// Classify a [`ResponseItem`] into a small stable aggregate category name.
pub(crate) fn classify_response_item(item: &ResponseItem) -> &'static str {
    match item {
        ResponseItem::Message { role, .. } => match role.as_str() {
            "system" | "developer" => CATEGORY_SYSTEM_AND_DEVELOPER,
            "user" => CATEGORY_USER_MESSAGES,
            "assistant" => CATEGORY_ASSISTANT_MESSAGES,
            _ => CATEGORY_OTHER,
        },
        ResponseItem::AgentMessage { .. } => CATEGORY_AGENT_MESSAGES,
        ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. } => CATEGORY_TOOL_CALLS,
        ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. } => CATEGORY_TOOL_OUTPUTS,
        ResponseItem::Reasoning { .. } => CATEGORY_REASONING,
        ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. } => {
            CATEGORY_COMPACTION
        }
        ResponseItem::AdditionalTools { .. } => CATEGORY_TOOL_DECLARATIONS,
        ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::Other => CATEGORY_OTHER,
    }
}

/// Fold a category list so it contains at most `max_categories` entries, combining any excess
/// categories into `"other"` without leaking history contents.
pub(crate) fn fold_categories_to_limit(
    categories: Vec<CompositionCategory>,
    max_categories: usize,
) -> Vec<CompositionCategory> {
    if max_categories == 0 {
        return Vec::new();
    }

    let mut merged: BTreeMap<String, (usize, i64)> = BTreeMap::new();
    for entry in categories {
        if entry.item_count == 0 && entry.estimated_tokens == 0 {
            continue;
        }
        let slot = merged.entry(entry.category).or_insert((0, 0));
        slot.0 = slot.0.saturating_add(entry.item_count);
        slot.1 = slot.1.saturating_add(entry.estimated_tokens);
    }

    let mut other = merged.remove(CATEGORY_OTHER);
    let mut non_other = merged
        .into_iter()
        .map(
            |(category, (item_count, estimated_tokens))| CompositionCategory {
                category,
                item_count,
                estimated_tokens,
            },
        )
        .collect::<Vec<_>>();

    sort_categories(&mut non_other);

    let needs_other_slot = other.is_some() || non_other.len() > max_categories;
    let max_non_other = if needs_other_slot {
        max_categories.saturating_sub(1)
    } else {
        max_categories
    };

    if non_other.len() > max_non_other {
        let mut other_acc = other.take().unwrap_or((0, 0));
        for dropped in non_other.drain(max_non_other..) {
            other_acc.0 = other_acc.0.saturating_add(dropped.item_count);
            other_acc.1 = other_acc.1.saturating_add(dropped.estimated_tokens);
        }
        other = Some(other_acc);
    }

    if let Some((item_count, estimated_tokens)) = other {
        non_other.push(CompositionCategory {
            category: CATEGORY_OTHER.to_string(),
            item_count,
            estimated_tokens,
        });
    }
    sort_categories(&mut non_other);
    non_other
}

fn sort_categories(categories: &mut [CompositionCategory]) {
    categories.sort_by(|left, right| {
        right
            .estimated_tokens
            .cmp(&left.estimated_tokens)
            .then_with(|| left.category.cmp(&right.category))
    });
}

/// Build a bounded snapshot for a known unloaded open descendant without reloading it.
pub(crate) fn build_unloaded_snapshot(
    agent_name: String,
    observed_at: i64,
) -> ContextCompositionSnapshot {
    let mut snapshot = ContextCompositionSnapshot {
        agent_name,
        target_status: TargetInspectionStatus::Unloaded,
        observed_at,
        composition: None,
        sealed_prefix: None,
        prepared_request: None,
        prospective_shake: None,
        unavailable_reason: Some(
            "Agent runtime is currently unloaded; materialized history is not loaded in memory."
                .to_string(),
        ),
    };
    enforce_snapshot_bounds(&mut snapshot);
    snapshot
}

/// Build a bounded snapshot from an already-copied [`ContextManager`] and optional captured
/// [`AgentContextUsage`], without performing any writes, turns, or model calls.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_loaded_snapshot(
    agent_name: String,
    target_status: TargetInspectionStatus,
    observed_at: i64,
    history: &ContextManager,
    last_context_snapshot: Option<&AgentContextUsage>,
    persistent_thread: bool,
    artifact_store: &ArtifactStore,
    prospective_shake_mode: Option<ShakeMode>,
) -> ContextCompositionSnapshot {
    let items = history.annotated_items();
    let mut category_totals: BTreeMap<&'static str, (usize, i64)> = BTreeMap::new();
    let mut total_estimated_tokens = 0i64;
    let mut per_item_tokens = Vec::with_capacity(items.len());

    for envelope in items {
        let tokens = history.estimate_envelope_token_count(envelope);
        per_item_tokens.push(tokens);
        total_estimated_tokens = total_estimated_tokens.saturating_add(tokens);
        let category = classify_response_item(&envelope.item);
        let slot = category_totals.entry(category).or_insert((0, 0));
        slot.0 = slot.0.saturating_add(1);
        slot.1 = slot.1.saturating_add(tokens);
    }

    let raw_categories = category_totals
        .into_iter()
        .map(
            |(category, (item_count, estimated_tokens))| CompositionCategory {
                category: category.to_string(),
                item_count,
                estimated_tokens,
            },
        )
        .collect::<Vec<_>>();
    let categories = fold_categories_to_limit(raw_categories, MAX_COMPOSITION_CATEGORIES);

    let composition = HistoryComposition {
        scope: ContextMeasurementScope::MaterializedHistory,
        basis: CompositionBasis::LocalEstimate,
        total_items: items.len(),
        total_estimated_tokens,
        categories,
    };

    let valid_watermark = history
        .shake_history_state_is_valid()
        .then(|| history.shake_history_state().watermark)
        .and_then(|watermark| {
            usize::try_from(watermark)
                .ok()
                .filter(|&index| index <= items.len())
                .map(|index| (watermark, index))
        });

    let sealed_prefix = match valid_watermark {
        Some((watermark, index)) => {
            let sealed_tokens = per_item_tokens[..index]
                .iter()
                .copied()
                .fold(0i64, i64::saturating_add);
            let unsealed_tokens = per_item_tokens[index..]
                .iter()
                .copied()
                .fold(0i64, i64::saturating_add);
            SealedPrefixSummary {
                scope: ContextMeasurementScope::MaterializedHistory,
                basis: CompositionBasis::LocalEstimate,
                valid: true,
                sealed_item_count: Some(watermark),
                sealed_estimated_tokens: Some(sealed_tokens),
                unsealed_item_count: u64::try_from(items.len().saturating_sub(index)).ok(),
                unsealed_estimated_tokens: Some(unsealed_tokens),
            }
        }
        None => SealedPrefixSummary {
            scope: ContextMeasurementScope::MaterializedHistory,
            basis: CompositionBasis::LocalEstimate,
            valid: false,
            sealed_item_count: None,
            sealed_estimated_tokens: None,
            unsealed_item_count: None,
            unsealed_estimated_tokens: None,
        },
    };

    let prepared_request = last_context_snapshot.map(|captured| {
        let has_provider_usage =
            captured.basis == ContextTokenBasis::Usage && captured.provider_usage_at.is_some();
        let (provider_status, estimated_tokens_since_provider_usage) = if has_provider_usage {
            let new_items = history.items_since_last_usage().count();
            let delta = history.estimated_tokens_since_last_usage();
            if new_items == 0 {
                (ProviderUsageStatus::Current, Some(delta))
            } else {
                (ProviderUsageStatus::Stale, Some(delta))
            }
        } else {
            (ProviderUsageStatus::Unavailable, None)
        };
        PreparedRequestSummary {
            scope: ContextMeasurementScope::PreparedRequest,
            basis: captured.basis,
            provider_status,
            active_tokens: captured.active_tokens,
            prepared_request_tokens: captured.prepared_request_tokens,
            model_window_tokens: captured.model_window_tokens,
            selected_model: captured.selected_model.clone(),
            child_policy_enabled: captured.child_policy_enabled,
            child_active_cap_tokens: captured.child_active_cap_tokens,
            captured_at: captured.observed_at,
            provider_usage_at: captured.provider_usage_at,
            estimated_tokens_since_provider_usage,
            last_reduction: captured.last_reduction.clone(),
        }
    });

    let prospective_shake = prospective_shake_mode.map(|mode| {
        build_prospective_shake(
            items,
            valid_watermark,
            mode,
            persistent_thread,
            artifact_store,
        )
    });

    let mut snapshot = ContextCompositionSnapshot {
        agent_name,
        target_status,
        observed_at,
        composition: Some(composition),
        sealed_prefix: Some(sealed_prefix),
        prepared_request,
        prospective_shake,
        unavailable_reason: None,
    };
    enforce_snapshot_bounds(&mut snapshot);
    snapshot
}

fn build_prospective_shake(
    items: &[codex_history::ResponseItemEnvelope],
    valid_watermark: Option<(u64, usize)>,
    mode: ShakeMode,
    persistent_thread: bool,
    artifact_store: &ArtifactStore,
) -> ProspectiveShakeSummary {
    let Some((watermark, start)) = valid_watermark else {
        return ProspectiveShakeSummary {
            mode,
            scope: ContextMeasurementScope::MaterializedHistory,
            basis: CompositionBasis::LocalEstimate,
            watermark: None,
            estimated_tokens_before: None,
            estimated_tokens_after: None,
            estimated_removable_tokens: None,
            tool_outputs_elidable: None,
            text_blocks_elidable: None,
            images_droppable: None,
            thinking_blocks_droppable: None,
            unavailable_reason: Some("Stored Shake history seal is invalid.".to_string()),
        };
    };

    let estimate = estimate_shake(
        items,
        start,
        mode,
        MANUAL_PROTECT_TOKENS,
        persistent_thread,
        artifact_store,
    );
    if let Some(reason) = estimate.unavailable_reason {
        return ProspectiveShakeSummary {
            mode,
            scope: ContextMeasurementScope::MaterializedHistory,
            basis: CompositionBasis::LocalEstimate,
            watermark: Some(watermark),
            estimated_tokens_before: None,
            estimated_tokens_after: None,
            estimated_removable_tokens: None,
            tool_outputs_elidable: None,
            text_blocks_elidable: None,
            images_droppable: None,
            thinking_blocks_droppable: None,
            unavailable_reason: Some(reason),
        };
    }

    let removable = estimate
        .tokens_before
        .saturating_sub(estimate.tokens_after)
        .max(0);
    ProspectiveShakeSummary {
        mode,
        scope: ContextMeasurementScope::MaterializedHistory,
        basis: CompositionBasis::LocalEstimate,
        watermark: Some(watermark),
        estimated_tokens_before: Some(estimate.tokens_before),
        estimated_tokens_after: Some(estimate.tokens_after),
        estimated_removable_tokens: Some(removable),
        tool_outputs_elidable: u32::try_from(estimate.result.tool_outputs_elided).ok(),
        text_blocks_elidable: u32::try_from(estimate.result.blocks_elided).ok(),
        images_droppable: u32::try_from(estimate.result.images_dropped).ok(),
        thinking_blocks_droppable: u32::try_from(estimate.result.thinking_dropped).ok(),
        unavailable_reason: None,
    }
}

/// Enforce the hard category, UTF-8 byte, and model-token caps on a snapshot.
pub(crate) fn enforce_snapshot_bounds(snapshot: &mut ContextCompositionSnapshot) {
    truncate_utf8_in_place(&mut snapshot.agent_name, MAX_AGENT_NAME_BYTES);
    if let Some(reason) = &mut snapshot.unavailable_reason {
        truncate_utf8_in_place(reason, MAX_UNAVAILABLE_REASON_BYTES);
    }
    if let Some(prepared) = &mut snapshot.prepared_request
        && let Some(model) = &mut prepared.selected_model
    {
        truncate_utf8_in_place(model, MAX_SELECTED_MODEL_BYTES);
    }
    if let Some(prospective) = &mut snapshot.prospective_shake
        && let Some(reason) = &mut prospective.unavailable_reason
    {
        truncate_utf8_in_place(reason, MAX_UNAVAILABLE_REASON_BYTES);
    }
    if let Some(composition) = &mut snapshot.composition {
        composition.categories = fold_categories_to_limit(
            std::mem::take(&mut composition.categories),
            MAX_COMPOSITION_CATEGORIES,
        );
    }

    if within_serialization_caps(snapshot) {
        return;
    }

    // Progressively fold the smallest categories into "other" until within caps.
    let mut limit = snapshot
        .composition
        .as_ref()
        .map_or(0, |composition| composition.categories.len());
    while limit > 1 && !within_serialization_caps(snapshot) {
        limit -= 1;
        if let Some(composition) = &mut snapshot.composition {
            composition.categories =
                fold_categories_to_limit(std::mem::take(&mut composition.categories), limit);
        }
    }

    if !within_serialization_caps(snapshot) {
        if let Some(prepared) = &mut snapshot.prepared_request {
            prepared.last_reduction = None;
        }
        if !within_serialization_caps(snapshot)
            && let Some(prepared) = &mut snapshot.prepared_request
        {
            prepared.selected_model = None;
        }
    }

    if !within_serialization_caps(snapshot) {
        truncate_utf8_in_place(&mut snapshot.agent_name, 64);
        if let Some(reason) = &mut snapshot.unavailable_reason {
            truncate_utf8_in_place(reason, 80);
        }
        if let Some(prospective) = &mut snapshot.prospective_shake
            && let Some(reason) = &mut prospective.unavailable_reason
        {
            truncate_utf8_in_place(reason, 80);
        }
    }
}

pub(crate) fn within_serialization_caps(snapshot: &ContextCompositionSnapshot) -> bool {
    let Ok(serialized) = serde_json::to_string(snapshot) else {
        return false;
    };
    serialized.len() <= MAX_COMPOSITION_SERIALIZED_BYTES
        && approx_token_count(&serialized) <= MAX_COMPOSITION_TOKENS
}

fn truncate_utf8_in_place(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

#[cfg(test)]
#[path = "composition_tests.rs"]
mod tests;
