//! Explicit v2 projection of per-thread automatic context settings and readback.

use super::ThreadContextUsage;
use crate::JsonSchema;
use crate::TS;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::context_settings as core;
use serde::Deserialize;
use serde::Serialize;

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
#[ts(tag = "type", rename_all = "camelCase", export_to = "v2/")]
pub enum ThreadShakeThreshold {
    Off,
    Percent {
        #[ts(type = "number")]
        percent: i64,
    },
    Tokens {
        #[ts(type = "number")]
        tokens: i64,
    },
}

impl<'de> Deserialize<'de> for ThreadShakeThreshold {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Serde ignores extra fields on unit variants of internally tagged enums;
        // empty struct variants enforce `deny_unknown_fields` on every variant.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
        enum Wire {
            Off {},
            Percent { percent: i64 },
            Tokens { tokens: i64 },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Off {} => Self::Off,
            Wire::Percent { percent } => Self::Percent { percent },
            Wire::Tokens { tokens } => Self::Tokens { tokens },
        })
    }
}

impl From<ThreadShakeThreshold> for core::ShakeThreshold {
    fn from(value: ThreadShakeThreshold) -> Self {
        match value {
            ThreadShakeThreshold::Off => Self::Off,
            ThreadShakeThreshold::Percent { percent } => Self::Percent { percent },
            ThreadShakeThreshold::Tokens { tokens } => Self::Tokens { tokens },
        }
    }
}

impl From<core::ShakeThreshold> for ThreadShakeThreshold {
    fn from(value: core::ShakeThreshold) -> Self {
        match value {
            core::ShakeThreshold::Off => Self::Off,
            core::ShakeThreshold::Percent { percent } => Self::Percent { percent },
            core::ShakeThreshold::Tokens { tokens } => Self::Tokens { tokens },
        }
    }
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
#[ts(tag = "type", rename_all = "camelCase", export_to = "v2/")]
pub enum ThreadCompactionThreshold {
    ModelDefault,
    Tokens {
        #[ts(type = "number")]
        tokens: i64,
    },
}

impl<'de> Deserialize<'de> for ThreadCompactionThreshold {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Serde ignores extra fields on unit variants of internally tagged enums;
        // empty struct variants enforce `deny_unknown_fields` on every variant.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
        enum Wire {
            ModelDefault {},
            Tokens { tokens: i64 },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::ModelDefault {} => Self::ModelDefault,
            Wire::Tokens { tokens } => Self::Tokens { tokens },
        })
    }
}

impl From<ThreadCompactionThreshold> for core::CompactionThreshold {
    fn from(value: ThreadCompactionThreshold) -> Self {
        match value {
            ThreadCompactionThreshold::ModelDefault => Self::ModelDefault,
            ThreadCompactionThreshold::Tokens { tokens } => Self::Tokens { tokens },
        }
    }
}

impl From<core::CompactionThreshold> for ThreadCompactionThreshold {
    fn from(value: core::CompactionThreshold) -> Self {
        match value {
            core::CompactionThreshold::ModelDefault => Self::ModelDefault,
            core::CompactionThreshold::Tokens { tokens } => Self::Tokens { tokens },
        }
    }
}

/// Sparse automatic context settings patch for `thread/settings/update`.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct ThreadContextSettingsOverrides {
    #[ts(optional = nullable)]
    pub shake_threshold: Option<ThreadShakeThreshold>,
    #[ts(optional = nullable)]
    pub shake_cold_resume: Option<bool>,
    #[ts(optional = nullable, type = "number | null")]
    pub shake_min_elidable_percent: Option<i64>,
    #[ts(optional = nullable, type = "number | null")]
    pub shake_min_savings_tokens: Option<i64>,
    #[ts(optional = nullable)]
    pub compaction_threshold: Option<ThreadCompactionThreshold>,
    #[ts(optional = nullable)]
    pub compaction_scope: Option<AutoCompactTokenLimitScope>,
    #[ts(optional = nullable, type = "number | null")]
    pub post_turn_compaction_percent: Option<u8>,
    #[ts(optional = nullable)]
    pub child_reduction_enabled: Option<bool>,
    #[ts(optional = nullable, type = "number | null")]
    pub child_reduction_threshold_tokens: Option<i64>,
}

impl From<ThreadContextSettingsOverrides> for core::ContextSettingsOverrides {
    fn from(value: ThreadContextSettingsOverrides) -> Self {
        Self {
            shake_threshold: value.shake_threshold.map(Into::into),
            shake_cold_resume: value.shake_cold_resume,
            shake_min_elidable_percent: value.shake_min_elidable_percent,
            shake_min_savings_tokens: value.shake_min_savings_tokens,
            compaction_threshold: value.compaction_threshold.map(Into::into),
            compaction_scope: value.compaction_scope,
            post_turn_compaction_percent: value.post_turn_compaction_percent,
            child_reduction_enabled: value.child_reduction_enabled,
            child_reduction_threshold_tokens: value.child_reduction_threshold_tokens,
        }
    }
}

impl From<core::ContextSettingsOverrides> for ThreadContextSettingsOverrides {
    fn from(value: core::ContextSettingsOverrides) -> Self {
        Self {
            shake_threshold: value.shake_threshold.map(Into::into),
            shake_cold_resume: value.shake_cold_resume,
            shake_min_elidable_percent: value.shake_min_elidable_percent,
            shake_min_savings_tokens: value.shake_min_savings_tokens,
            compaction_threshold: value.compaction_threshold.map(Into::into),
            compaction_scope: value.compaction_scope,
            post_turn_compaction_percent: value.post_turn_compaction_percent,
            child_reduction_enabled: value.child_reduction_enabled,
            child_reduction_threshold_tokens: value.child_reduction_threshold_tokens,
        }
    }
}

/// Sparse patch or named reset applied to automatic context settings for future requests.
#[derive(Serialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
#[ts(tag = "type", rename_all = "camelCase", export_to = "v2/")]
pub enum ThreadContextSettingsUpdate {
    Patch {
        overrides: ThreadContextSettingsOverrides,
    },
    Reset,
}

impl<'de> Deserialize<'de> for ThreadContextSettingsUpdate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Serde ignores extra fields on unit variants of internally tagged enums;
        // empty struct variants enforce `deny_unknown_fields` on every variant.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
        enum Wire {
            Patch {
                overrides: ThreadContextSettingsOverrides,
            },
            Reset {},
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Patch { overrides } => Self::Patch { overrides },
            Wire::Reset {} => Self::Reset,
        })
    }
}

impl From<ThreadContextSettingsUpdate> for core::ContextSettingsUpdate {
    fn from(value: ThreadContextSettingsUpdate) -> Self {
        match value {
            ThreadContextSettingsUpdate::Patch { overrides } => Self::Patch {
                overrides: overrides.into(),
            },
            ThreadContextSettingsUpdate::Reset => Self::Reset,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct ThreadContextSettingsValues {
    pub shake_threshold: ThreadShakeThreshold,
    pub shake_cold_resume: bool,
    #[ts(type = "number")]
    pub shake_min_elidable_percent: i64,
    #[ts(type = "number")]
    pub shake_min_savings_tokens: i64,
    pub compaction_threshold: ThreadCompactionThreshold,
    pub compaction_scope: AutoCompactTokenLimitScope,
    #[ts(type = "number")]
    pub post_turn_compaction_percent: u8,
    pub child_reduction_enabled: bool,
    #[ts(type = "number")]
    pub child_reduction_threshold_tokens: i64,
}

impl From<core::ContextSettingsValues> for ThreadContextSettingsValues {
    fn from(value: core::ContextSettingsValues) -> Self {
        Self {
            shake_threshold: value.shake_threshold.into(),
            shake_cold_resume: value.shake_cold_resume,
            shake_min_elidable_percent: value.shake_min_elidable_percent,
            shake_min_savings_tokens: value.shake_min_savings_tokens,
            compaction_threshold: value.compaction_threshold.into(),
            compaction_scope: value.compaction_scope,
            post_turn_compaction_percent: value.post_turn_compaction_percent,
            child_reduction_enabled: value.child_reduction_enabled,
            child_reduction_threshold_tokens: value.child_reduction_threshold_tokens,
        }
    }
}

/// Bounded policy readback for one thread's automatic context controls.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct ThreadContextSettingsView {
    pub requested: ThreadContextSettingsOverrides,
    pub baseline: ThreadContextSettingsValues,
    pub effective: ThreadContextSettingsValues,
    pub model: String,
    pub model_provider_id: String,
    #[ts(type = "number | null")]
    pub resolved_context_window: Option<i64>,
    #[ts(type = "number | null")]
    pub usable_context_window: Option<i64>,
    #[ts(type = "number | null")]
    pub shake_threshold_tokens: Option<i64>,
    #[ts(type = "number | null")]
    pub compaction_scope_token_limit: Option<i64>,
    #[ts(type = "number | null")]
    pub inherited_child_default_tokens: Option<i64>,
    #[ts(type = "number | null")]
    pub inherited_child_active_cap: Option<i64>,
}

impl From<core::ContextSettingsView> for ThreadContextSettingsView {
    fn from(value: core::ContextSettingsView) -> Self {
        Self {
            requested: value.requested.into(),
            baseline: value.baseline.into(),
            effective: value.effective.into(),
            model: value.model,
            model_provider_id: value.model_provider_id,
            resolved_context_window: value.resolved_context_window,
            usable_context_window: value.usable_context_window,
            shake_threshold_tokens: value.shake_threshold_tokens,
            compaction_scope_token_limit: value.compaction_scope_token_limit,
            inherited_child_default_tokens: value.inherited_child_default_tokens,
            inherited_child_active_cap: value.inherited_child_active_cap,
        }
    }
}

/// Policy and application-state snapshot distinguishing publication from capture.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct ThreadContextSettingsSnapshot {
    #[ts(type = "number")]
    pub published_revision: u64,
    #[ts(type = "number | null")]
    pub captured_revision: Option<u64>,
    pub pending_next_request: bool,
    pub policy: ThreadContextSettingsView,
}

impl From<core::ContextSettingsSnapshot> for ThreadContextSettingsSnapshot {
    fn from(value: core::ContextSettingsSnapshot) -> Self {
        Self {
            published_revision: value.published_revision,
            captured_revision: value.captured_revision,
            pending_next_request: value.pending_next_request,
            policy: value.policy.into(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct ThreadContextSettingsReadParams {
    pub thread_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct ThreadContextSettingsReadResponse {
    pub applies_at: String,
    pub snapshot: ThreadContextSettingsSnapshot,
    pub usage: Option<ThreadContextUsage>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tagged_context_settings_inputs_reject_unknown_fields() {
        assert!(
            serde_json::from_value::<ThreadShakeThreshold>(json!({
                "type": "off",
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ThreadShakeThreshold>(json!({
                "type": "percent",
                "percent": 50,
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ThreadCompactionThreshold>(json!({
                "type": "modelDefault",
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ThreadCompactionThreshold>(json!({
                "type": "tokens",
                "tokens": 50_000,
                "extra": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ThreadContextSettingsUpdate>(json!({
                "type": "reset",
                "overrides": { "shakeColdResume": false }
            }))
            .is_err()
        );
        assert_eq!(
            serde_json::from_value::<ThreadShakeThreshold>(json!({ "type": "off" }))
                .expect("valid off threshold"),
            ThreadShakeThreshold::Off
        );
        assert_eq!(
            serde_json::from_value::<ThreadCompactionThreshold>(json!({ "type": "modelDefault" }))
                .expect("valid modelDefault threshold"),
            ThreadCompactionThreshold::ModelDefault
        );
        assert_eq!(
            serde_json::from_value::<ThreadContextSettingsUpdate>(json!({ "type": "reset" }))
                .expect("valid reset update"),
            ThreadContextSettingsUpdate::Reset
        );
        assert!(
            serde_json::from_value::<ThreadContextSettingsUpdate>(json!({
                "type": "patch",
                "overrides": { "shakeThreshold": { "type": "off", "extra": 1 } }
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ThreadContextSettingsUpdate>(json!({
                "type": "patch",
                "overrides": {},
                "extra": 1
            }))
            .is_err()
        );
    }
}
