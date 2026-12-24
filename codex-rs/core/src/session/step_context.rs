//! Request-scoped settings and capabilities, with live grants bound to the originating turn.

use std::sync::Arc;
use std::sync::OnceLock;

use crate::agents_md::LoadedAgentsMd;
use crate::config::TokenBudgetConfig;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::realtime_conversation::RealtimeConversationSnapshot;
use crate::session::step_settings::ResolvedStepSettings;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::router::ToolRouter;
use codex_extension_api::ExtensionData;
use codex_features::Feature;
use codex_file_system::EnvironmentAccess;
use codex_file_system::FileSystemEnvironmentAccessor;
use codex_mcp::McpBinding;
use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_PROVIDER_ID;
use codex_model_provider_info::GCP_PROVIDER_ID;
use codex_otel::SessionTelemetry;
use codex_plugin::ExecutorPluginHookSource;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::config_types::ModeKind;
use codex_protocol::items::ModelInvocationContext;
use codex_protocol::openai_models::PersistentTurnBudget;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::TurnContextItem;
use codex_tools::LocalNavigationAccess;
use tokio_util::sync::CancellationToken;

/// Scoped to one sampling attempt so a yielded cell cannot stop a later batch.
#[derive(Default)]
pub(crate) struct WorkerSelfStop {
    pub(crate) requested: OnceLock<()>,
    /// The worker must see a failed send regardless of which tool finishes first.
    pub(crate) send_failed: OnceLock<()>,
}

/// Request-scoped state that may change between model sampling requests.
#[derive(Clone)]
pub(crate) struct StepContext {
    /// Response that dispatched this step's tools, pinned for deferred invocations.
    pub(crate) source_response_id: OnceLock<String>,
    /// Input prefix captured for this normal inference attempt, acknowledged with its output.
    pub(crate) sampled_through_sequence: Option<u64>,
    /// Input origin frozen when sampling begins; unrelated steers cannot retarget an issued tool.
    pub(crate) native_realtime_origin: codex_extension_api::NativeRealtimeOrigin,
    /// Only tools from this V3 sampling attempt can stop its automatic follow-up.
    pub(crate) worker_self_stop: Option<Arc<WorkerSelfStop>>,
    /// Final serving value for this invocation; retained by its code cell across waits.
    pub(crate) serving_assessment: Option<Arc<crate::guardian::ServingAssessment>>,
    /// Existing serving review flag, retained only for shadow logging.
    pub(crate) guardian_probe: Option<bool>,
    pub(crate) hook_rewrote_input: bool,
    pub(crate) turn: Arc<TurnContext>,
    /// Cancels work owned by this turn, independently of steers or session shutdown.
    pub(crate) turn_cancellation: CancellationToken,
    /// Preempts this request and yields its code-mode observations when user input arrives.
    pub(crate) preempt: Option<CancellationToken>,
    /// Realtime call activity and instructions captured for this sampling request.
    pub(crate) realtime: RealtimeConversationSnapshot,
    /// One immutable settings version captured before request preparation.
    pub(crate) settings: Arc<ResolvedStepSettings>,
    /// None until the first Plan turn. Carried into replacement context during compaction.
    pub(crate) active_collaboration_mode: Option<ModeKind>,
    /// Frozen turn preferences resolved against this step's captured model.
    pub(crate) token_budget: Option<TokenBudgetConfig>,
    /// Telemetry context tagged with this sampling request's model.
    pub(crate) session_telemetry: SessionTelemetry,
    pub(crate) environments: TurnEnvironmentSnapshot,
    /// Child bindings captured with this step; configured-only when opted in.
    pub(crate) inherited_environments: TurnEnvironmentSnapshot,
    /// Admitted executor hooks bound to this step's discovery, plugin policy, and MCP routing.
    pub(crate) executor_hook_sources: Vec<ExecutorPluginHookSource>,
    /// Keeps the extension inputs used to build this step's tools for its World State as well.
    pub(crate) extension_data: Arc<ExtensionData>,
    /// The exact MCP connections, configuration, and catalog captured for this step.
    pub(crate) mcp: Arc<McpBinding>,
    /// The finalized tool plan advertised and executed for this exact sampling request.
    pub(crate) tool_router: Arc<ToolRouter>,
    /// The canonical AGENTS.md value observed with this environment snapshot.
    pub(crate) loaded_agents_md: Option<Arc<LoadedAgentsMd>>,
}

impl StepContext {
    pub(super) fn persistent_turn_budget(&self) -> Option<&PersistentTurnBudget> {
        if self.turn.root_capabilities_restricted
            || self.settings.effective_reasoning_effort() != Some(ReasoningEffort::Persistent)
        {
            return None;
        }
        ResolvedModelMessages::from_model(&self.settings.model_info).persistent_turn_budget()
    }

    /// A hook rewrite retains the call ID, so even later scores for that ID cover the old action.
    pub(crate) fn mark_hook_input_rewritten(&mut self) {
        self.serving_assessment = None;
        self.guardian_probe = None;
        self.hook_rewrote_input = true;
    }

    /// Feature that selects the tool layout of new windows on this route.
    pub(crate) fn incremental_tools_feature(&self) -> Option<Feature> {
        if self.settings.model_info.use_responses_lite {
            Some(Feature::IncrementalTools)
        } else {
            match self.turn.config.model_provider_id.as_str() {
                AMAZON_BEDROCK_PROVIDER_ID | AMAZON_BEDROCK_RUNTIME_PROVIDER_ID => {
                    Some(Feature::IncrementalToolsLegacy)
                }
                // Custom Vertex catalogs can still use regular Responses with tools in history.
                GCP_PROVIDER_ID => Some(Feature::IncrementalTools),
                _ => None,
            }
        }
    }

    /// Whether new context windows should record tool declarations in history.
    pub(crate) fn incremental_tools_enabled(&self) -> bool {
        self.incremental_tools_feature()
            .is_some_and(|feature| self.turn.config.features.enabled(feature))
    }

    /// Pairs the step's environments with access using current session and originating-turn grants.
    pub(crate) fn environments(&self) -> Vec<(&TurnEnvironment, impl EnvironmentAccess + '_)> {
        self.environments
            .turn_environments()
            .map(|environment| (environment, self.fs_accessor(environment)))
            .collect()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn extension_environments(
        &self,
    ) -> Vec<(
        &TurnEnvironment,
        impl EnvironmentAccess + '_,
        LocalNavigationAccess,
    )> {
        self.environments
            .turn_environments()
            .map(|environment| {
                let (fs, access) = self.extension_environment(environment);
                (environment, fs, access)
            })
            .collect()
    }

    /// Capture grants once so the accessor and navigation verdict have identical authority.
    pub(crate) fn extension_environment<'a>(
        &self,
        environment: &'a TurnEnvironment,
    ) -> (impl EnvironmentAccess + 'a + use<'a>, LocalNavigationAccess) {
        let grants = self
            .turn
            .granted_permissions(&environment.selection.environment_id);
        let sandbox = environment.sandbox_context(grants);
        // A pending/failed second selection must not authorize a broader local index.
        let access = local_navigation_access(
            environment.environment().is_remote(),
            sandbox.should_read_from_sandbox() || self.environments.environments.len() != 1,
        );
        let fs =
            FileSystemEnvironmentAccessor::new(environment.environment().filesystem_ref(), sandbox);
        (fs, access)
    }

    pub(crate) fn fs_accessor<'a>(
        &self,
        environment: &'a TurnEnvironment,
    ) -> impl EnvironmentAccess + 'a + use<'a> {
        let grants = self
            .turn
            .granted_permissions(&environment.selection.environment_id);
        environment.fs_accessor(grants)
    }

    /// Persist the context captured for this request, even after a live update.
    pub(crate) fn to_turn_context_item(&self) -> TurnContextItem {
        let mut item = self.turn.context_item_with_mode(
            self.active_collaboration_mode
                .map(|_| self.settings.effective_collaboration_mode()),
        );
        item.realtime_active = Some(self.realtime.active);
        item
    }

    pub(crate) fn model_context(&self) -> ModelInvocationContext {
        ModelInvocationContext {
            model_slug: self.settings.model_info.slug.clone(),
            reasoning_effort: self
                .settings
                .effective_reasoning_effort()
                .map(|effort| effort.to_string()),
        }
    }
}

fn local_navigation_access(remote: bool, restricted_reads: bool) -> LocalNavigationAccess {
    match (remote, restricted_reads) {
        (true, _) => LocalNavigationAccess::Remote,
        (false, true) => LocalNavigationAccess::Restricted,
        (false, false) => LocalNavigationAccess::Allowed,
    }
}

#[cfg(all(test, unix))]
mod navigation_authority_tests {
    use super::*;
    use crate::environment_selection::TurnEnvironmentState;
    use codex_exec_server::Environment;
    use codex_protocol::models::AdditionalPermissionProfile;
    use codex_protocol::models::FileSystemPermissions;
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::models::PermissionProfileSnapshot;
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSpecialPath;
    use codex_utils_path_uri::PathUri;

    #[tokio::test]
    async fn extension_authority_captures_real_locality_and_effective_grants_together() {
        let (_session, turn) = crate::session::tests::make_session_and_context().await;
        let turn = Arc::new(turn);
        let mut step = StepContext::for_test(turn.clone());
        let step = Arc::get_mut(&mut step).expect("unshared step");
        let mut environment = step
            .environments
            .turn_environments()
            .next()
            .expect("local environment")
            .clone();
        let environment_id = environment.selection.environment_id.clone();
        environment.config_mut().permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::default());
        step.environments.environments = vec![TurnEnvironmentState::Ready(environment.clone())];
        let before = step.extension_environments();
        assert_eq!(before[0].2, LocalNavigationAccess::Restricted);
        turn.record_granted_permissions(
            &environment_id,
            AdditionalPermissionProfile {
                file_system: Some(FileSystemPermissions::from_read_write_path_uris(
                    Some(vec![PathUri::from_host_native_path("/").expect("root")]),
                    None,
                )),
                ..Default::default()
            },
            false,
        );
        let after = step.extension_environments();
        // A literal path grant does not imply unrestricted read authority.
        assert_eq!(after[0].2, LocalNavigationAccess::Restricted);
        assert_ne!(before[0].1.cache_key(), after[0].1.cache_key());
        turn.record_granted_permissions(
            &environment_id,
            AdditionalPermissionProfile {
                file_system: Some(FileSystemPermissions {
                    entries: vec![FileSystemSandboxEntry::new(
                        FileSystemPath::Special {
                            value: FileSystemSpecialPath::Root,
                        },
                        FileSystemAccessMode::Read,
                    )],
                    ..Default::default()
                }),
                ..Default::default()
            },
            false,
        );
        let unrestricted = step.extension_environments();
        assert_eq!(unrestricted[0].2, LocalNavigationAccess::Allowed);
        assert_ne!(after[0].1.cache_key(), unrestricted[0].1.cache_key());
        // A callback already holding the old accessor retains the old verdict and grants.
        assert_eq!(before[0].2, LocalNavigationAccess::Restricted);
        assert_eq!(after[0].2, LocalNavigationAccess::Restricted);
        drop(before);
        drop(after);
        drop(unrestricted);
        step.environments
            .environments
            .push(TurnEnvironmentState::Ready(environment.clone()));
        assert!(
            step.extension_environments()
                .iter()
                .all(|(_, _, access)| *access == LocalNavigationAccess::Restricted)
        );
        // Same id and local-looking cwd, but the actual executor is remote.
        environment = crate::session::turn_context::TurnEnvironment::new(
            environment.selection.clone(),
            environment.config_origin,
            Arc::new(
                Environment::create_for_tests(Some("ws://127.0.0.1:8765".to_owned()))
                    .expect("remote environment"),
            ),
            environment.shell.clone(),
        );
        step.environments.environments = vec![TurnEnvironmentState::Ready(environment)];
        assert_eq!(
            step.extension_environments()[0].2,
            LocalNavigationAccess::Remote
        );
    }
}
