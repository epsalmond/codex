use crate::agent::types::ResolvedMultiAgentV2UsageHints;
use crate::config::Config;
use crate::config::MultiAgentV2Config;
use crate::context::MultiAgentRoleInstructions;
use crate::session::context_window::auto_compact_scope_limit;
use crate::session::step_context::StepContext;
use codex_features::AgentPolling;
use codex_features::Feature;
use codex_models_manager::manager::SharedModelsManager;
use codex_prompts::ResolvedMessage;
use codex_prompts::ResolvedModelMessages;
use codex_prompts::ResolvedMultiAgentMessages;
use codex_protocol::config_types::MultiAgentMode;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

const SPAWN_AGENT_WAKE_ON_REPORT_TEXT: &str = "Delegation is asynchronous. Continue with independent work while children work. When no independent work remains, end your turn; a child report starts another turn and includes the result. Results may also arrive during your turn.";
const LIST_AGENTS_DESCRIPTION: &str = "List open agents in the current root thread tree, including idle agents whose runtime is unloaded (status \"unloaded\"). Optionally filter by task-path prefix.";
const LIST_AGENTS_WAKE_ON_REPORT_DESCRIPTION: &str = "Look up the names and task paths of open agents in the current root thread tree, to address them with `send_message` or `followup_task`. Idle agents whose runtime is unloaded are listed with status \"unloaded\". Optionally filter by task-path prefix.";

/// How a MultiAgentV2 thread learns that a child agent has reported back.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChildReportMode {
    /// The thread calls `wait_agent` to block until a child's mailbox update arrives.
    #[default]
    WaitAgent,
    /// The thread ends its turn while children work, and a child's final answer starts its
    /// next turn when a child reports back.
    WakeOnReport,
}

impl ChildReportMode {
    pub(crate) fn for_thread(
        config: &MultiAgentV2Config,
        session_source: &SessionSource,
        wake_mode_active: bool,
    ) -> Self {
        if config.agent_polling == AgentPolling::Enabled || !wake_mode_active {
            Self::WaitAgent
        } else {
            match session_source {
                SessionSource::Exec if config.exec_root_wakes_on_report => Self::WakeOnReport,
                SessionSource::Exec | SessionSource::Internal(_) => Self::WaitAgent,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
                | SessionSource::Cli
                | SessionSource::VSCode
                | SessionSource::Mcp
                | SessionSource::Custom(_)
                | SessionSource::Unknown => Self::WakeOnReport,
                SessionSource::SubAgent(
                    SubAgentSource::Review
                    | SubAgentSource::Compact
                    | SubAgentSource::MemoryConsolidation
                    | SubAgentSource::Other(_),
                ) => Self::WaitAgent,
            }
        }
    }

    pub(crate) fn for_spawned_thread(config: &MultiAgentV2Config, wake_mode_active: bool) -> Self {
        if config.agent_polling == AgentPolling::Disabled && wake_mode_active {
            Self::WakeOnReport
        } else {
            Self::WaitAgent
        }
    }

    pub(crate) fn spawn_agent_guidance(self) -> Option<&'static str> {
        match self {
            Self::WaitAgent => None,
            Self::WakeOnReport => Some(SPAWN_AGENT_WAKE_ON_REPORT_TEXT),
        }
    }

    pub(crate) fn list_agents_description(self) -> &'static str {
        match self {
            Self::WaitAgent => LIST_AGENTS_DESCRIPTION,
            Self::WakeOnReport => LIST_AGENTS_WAKE_ON_REPORT_DESCRIPTION,
        }
    }
}

/// The context budget a subagent's role text states: the token count at which its context
/// compacts, so the stated budget and the over-limit error quote the same number.
/// `model_info` must be the subagent's model with `config`'s overrides applied.
pub(crate) fn subagent_context_token_cap(config: &Config, model_info: &ModelInfo) -> Option<u64> {
    if !config.subagent_context_reduction.enabled {
        return None;
    }
    auto_compact_scope_limit(config, model_info).and_then(|limit| u64::try_from(limit).ok())
}

/// [`subagent_context_token_cap`] for a session config whose model info is not at hand,
/// resolved the way the session resolves it at startup.
pub(crate) async fn resolve_subagent_context_token_cap(
    models_manager: &SharedModelsManager,
    config: &Config,
) -> Option<u64> {
    if !config.subagent_context_reduction.enabled {
        return None;
    }
    let model = config.model.as_deref()?;
    let model_info = models_manager
        .get_model_info(model, &config.to_models_manager_config())
        .await;
    subagent_context_token_cap(config, &model_info)
}
const HOSTED_MULTI_AGENT_SKILL_GUIDANCE: &str = "Before calling any multi-agent tool, read the full multi-agent skill using its listed package locator. Skip the read only if the full skill text is already in your current context. If the read fails, make note of the blocker.";

pub(super) fn usage_hint_text(
    step_context: &StepContext,
    subagent_limit: Option<usize>,
) -> Option<MultiAgentRoleInstructions> {
    let turn_context = step_context.turn.as_ref();
    if !turn_context.multi_agent_version.uses_v2_runtime() {
        return None;
    }

    let multi_agent_messages = ResolvedMultiAgentMessages::for_roles(
        turn_context.multi_agent_version,
        Some(&step_context.settings.model_info),
    );
    let root_polling_enabled = ChildReportMode::for_thread(
        &turn_context.config.multi_agent_v2,
        &turn_context.session_source,
        turn_context.wake_mode_active,
    ) == ChildReportMode::WaitAgent;
    let subagent_polling_enabled = ChildReportMode::for_spawned_thread(
        &turn_context.config.multi_agent_v2,
        turn_context.wake_mode_active,
    ) == ChildReportMode::WaitAgent;
    let snapshot = resolve_usage_hints_with_polling_modes(
        &turn_context.config.multi_agent_v2,
        multi_agent_messages,
        !turn_context.config.update_plan_enabled && turn_context.config.model_catalog.is_none(),
        root_polling_enabled,
        subagent_polling_enabled,
        subagent_context_token_cap(&turn_context.config, &step_context.settings.model_info),
        subagent_limit,
        turn_context.config.features.enabled(Feature::ConfigTools),
    );
    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) => snapshot.subagent,
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => snapshot.root,
        SessionSource::Internal(_) | SessionSource::SubAgent(_) => None,
    }
}

#[cfg(test)]
pub(crate) fn resolve_usage_hints(
    config: &MultiAgentV2Config,
    multi_agent_messages: ResolvedMultiAgentMessages<'_>,
    omit_update_plan_instructions: bool,
    subagent_context_token_cap: Option<u64>,
    subagent_limit: Option<usize>,
    config_tools_enabled: bool,
) -> ResolvedMultiAgentV2UsageHints {
    resolve_usage_hints_with_root_polling(
        config,
        multi_agent_messages,
        omit_update_plan_instructions,
        config.agent_polling == AgentPolling::Enabled,
        subagent_context_token_cap,
        subagent_limit,
        config_tools_enabled,
    )
}

pub(crate) fn resolve_usage_hints_with_root_polling(
    config: &MultiAgentV2Config,
    multi_agent_messages: ResolvedMultiAgentMessages<'_>,
    omit_update_plan_instructions: bool,
    root_polling_enabled: bool,
    subagent_context_token_cap: Option<u64>,
    subagent_limit: Option<usize>,
    config_tools_enabled: bool,
) -> ResolvedMultiAgentV2UsageHints {
    resolve_usage_hints_with_polling_modes(
        config,
        multi_agent_messages,
        omit_update_plan_instructions,
        root_polling_enabled,
        /*subagent_polling_enabled*/ true,
        subagent_context_token_cap,
        subagent_limit,
        config_tools_enabled,
    )
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn resolve_usage_hints_with_polling_modes(
    config: &MultiAgentV2Config,
    multi_agent_messages: ResolvedMultiAgentMessages<'_>,
    omit_update_plan_instructions: bool,
    root_polling_enabled: bool,
    subagent_polling_enabled: bool,
    subagent_context_token_cap: Option<u64>,
    subagent_limit: Option<usize>,
    config_tools_enabled: bool,
) -> ResolvedMultiAgentV2UsageHints {
    // The role describes all slots, including the root.
    let max_concurrency = subagent_limit
        .map_or(config.max_concurrent_threads_per_session, |limit| {
            limit.saturating_add(1)
        });
    let resolve_role = |configured: Option<&str>,
                        message: ResolvedMessage<'_>,
                        agent_polling_enabled: bool,
                        is_root: bool| {
        // Configured roles take precedence; empty configured or catalog roles suppress fallback.
        if let Some(configured) = configured {
            return (!configured.is_empty()).then(|| {
                let text = if agent_polling_enabled {
                    configured.to_owned()
                } else if is_root {
                    format!("{configured}\n\n{SPAWN_AGENT_WAKE_ON_REPORT_TEXT}")
                } else {
                    format!(
                        "{configured}\n\n{}",
                        codex_prompts::SUBAGENT_WAKE_ON_REPORT_USAGE_HINT_TEXT
                    )
                };
                MultiAgentRoleInstructions::Configured(text)
            });
        }

        let base = message.text();
        if base.is_empty() {
            return None;
        }
        if config.disable_native_tools {
            return Some(MultiAgentRoleInstructions::concurrency_only(
                max_concurrency,
                config_tools_enabled,
            ));
        }
        // `sibling_wake` lifts the ancestor-only wake rule the bundled subagent text states.
        let base = if config.sibling_wake && !is_root {
            base.replace(
                codex_prompts::SUBAGENT_ANCESTOR_ONLY_WAKE_USAGE_HINT_LINE,
                "",
            )
        } else {
            base.to_owned()
        };
        Some(MultiAgentRoleInstructions::Composed {
            version: multi_agent_messages.role_version,
            base,
            omit_update_plan_instructions,
            max_concurrency,
            agent_polling_enabled,
            config_tools_enabled,
            wait_agent_enabled: config.wait_agent_enabled,
            expose_model_overrides: config.expose_spawn_agent_model_overrides,
            is_root,
            subagent_context_token_cap,
            // Hosts that hide the native tools keep the earlier reporting behavior.
            typed_reports: config.typed_reports && !config.disable_native_tools,
        })
    };

    ResolvedMultiAgentV2UsageHints {
        root: resolve_role(
            config.root_agent_usage_hint_text.as_deref(),
            multi_agent_messages.root,
            root_polling_enabled,
            /*is_root*/ true,
        ),
        subagent: resolve_role(
            config.subagent_usage_hint_text.as_deref(),
            multi_agent_messages.subagent,
            subagent_polling_enabled,
            /*is_root*/ false,
        ),
    }
}

pub(crate) fn effective_multi_agent_mode(step_context: &StepContext) -> Option<MultiAgentMode> {
    let turn_context = step_context.turn.as_ref();
    let settings = &step_context.settings;
    if !turn_context.multi_agent_version.uses_v2_runtime() {
        return None;
    }

    let config = &turn_context.config.multi_agent_v2;
    let model_messages = if config.disable_native_tools {
        ResolvedModelMessages::bundled()
    } else {
        ResolvedModelMessages::from_model(&settings.model_info)
    };
    let multi_agent_messages = model_messages.multi_agent();
    let hint = config
        .multi_agent_mode_hint_text
        .as_deref()
        .or(multi_agent_messages.hint);
    let mut multi_agent_mode = match hint {
        Some(text) => MultiAgentMode::Custom(text.to_owned()),
        None => {
            let (message, builtin) =
                if settings.effective_reasoning_effort() == Some(ReasoningEffort::Ultra) {
                    (multi_agent_messages.proactive, MultiAgentMode::Proactive)
                } else {
                    (
                        multi_agent_messages.explicit,
                        MultiAgentMode::ExplicitRequestOnly,
                    )
                };
            if config.disable_native_tools {
                let policy = message
                    .text()
                    .replace("collaboration tools", "multi-agent tools");
                MultiAgentMode::Custom(format!("\n{policy}"))
            } else {
                match message {
                    ResolvedMessage::Catalog(text) => MultiAgentMode::Custom(text.to_owned()),
                    ResolvedMessage::Bundled(_) => builtin,
                }
            }
        }
    };

    if config.disable_native_tools
        && let MultiAgentMode::Custom(text) = &mut multi_agent_mode
        && !text.contains(HOSTED_MULTI_AGENT_SKILL_GUIDANCE)
    {
        text.push_str(if text.is_empty() { "\n" } else { "\n\n" });
        text.push_str(HOSTED_MULTI_AGENT_SKILL_GUIDANCE);
        text.push('\n');
    }

    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        | SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => Some(multi_agent_mode),
        SessionSource::Internal(_) | SessionSource::SubAgent(_) => None,
    }
}
