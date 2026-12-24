//! Extension crate for the `/goal` feature.

#![recursion_limit = "256"]

mod accounting;
mod analytics;
mod api;
mod events;
mod extension;
mod metrics;
mod runtime;
mod stall;
mod stall_guard;
mod stall_hooks;
mod stall_live;
mod stall_observation;
mod stall_settings;
mod steering;
mod tool;

pub use api::GoalObjectiveUpdate;
pub use api::GoalService;
pub use api::GoalServiceError;
pub use api::GoalSetOutcome;
pub use api::GoalSetRequest;
pub use api::GoalTokenBudgetUpdate;
pub use codex_tools::CREATE_GOAL_TOOL_NAME;
pub use codex_tools::GET_GOAL_TOOL_NAME;
pub use codex_tools::UPDATE_GOAL_TOOL_NAME;
pub use extension::GoalExtension;
pub use extension::GoalExtensionConfig;
pub use extension::install_with_backend;
pub use runtime::GoalRuntimeHandle;
pub use runtime::PreviousGoalSnapshot;
pub use tool::CreateGoalRequest;
