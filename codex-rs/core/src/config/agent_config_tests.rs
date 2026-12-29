#![cfg(test)]

//! Agent role discovery, precedence and multi-agent runtime settings.

use super::*;
use crate::config::config_fixture::load_base_config;
use crate::config::config_fixture::load_base_toml;
use crate::context::ContextualUserFragment;
use crate::session::multi_agents::ChildReportMode;
use crate::session::multi_agents::resolve_usage_hints;
use crate::session::multi_agents::resolve_usage_hints_with_root_polling;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerSource;
use codex_config::config_toml::AgentRoleToml;
use codex_config::config_toml::AgentsToml;
use codex_config::config_toml::ConfigToml;
use codex_exec_server::LOCAL_FS;
use codex_features::AgentPolling;
use codex_features::Feature;
use codex_prompts::ResolvedMessage;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol_test_support::ContentItemTestExt;
use core_test_support::PathBufExt;
use core_test_support::TempDirExt;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use tempfile::TempDir;
use tempfile::tempdir;

async fn load_config_with_home_as_cwd(codex_home: &TempDir) -> std::io::Result<Config> {
    ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await
}

#[tokio::test]
async fn load_config_rejects_missing_agent_role_config_file() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let missing_path = codex_home.path().join("agents").join("researcher.toml");
    let cfg = ConfigToml {
        agents: Some(AgentsToml {
            enabled: None,
            max_concurrent_threads_per_session: None,
            max_depth: None,
            default_subagent_model: None,
            default_subagent_reasoning_effort: None,
            job_max_runtime_seconds: None,
            interrupt_message: None,
            roles: BTreeMap::from([(
                "researcher".to_string(),
                AgentRoleToml {
                    description: Some("Research role".to_string()),
                    config_file: Some(missing_path.abs()),
                    nickname_candidates: None,
                    lifetime: None,
                    cwd: None,
                },
            )]),
        }),
        ..Default::default()
    };

    let result = load_base_config(codex_home.abs(), cfg).await;
    let err = result.expect_err("missing role config file should be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    let message = err.to_string();
    assert!(message.contains("agents.researcher.config_file"));
    assert!(message.contains("must point to an existing file"));

    Ok(())
}

#[tokio::test]
async fn agent_role_relative_config_file_resolves_against_config_toml() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let role_config_path = codex_home.path().join("agents").join("researcher.toml");
    tokio::fs::create_dir_all(
        role_config_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &role_config_path,
        "developer_instructions = \"Research carefully\"\nmodel = \"gpt-5\"",
    )
    .await?;
    tokio::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[agents.researcher]
description = "Research role"
config_file = "./agents/researcher.toml"
nickname_candidates = ["Hypatia", "Noether"]
"#,
    )
    .await?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;
    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.config_file.as_ref()),
        Some(&role_config_path)
    );
    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.nickname_candidates.as_ref())
            .map(|candidates| candidates.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["Hypatia", "Noether"])
    );

    Ok(())
}

#[tokio::test]
async fn agent_role_relative_config_file_resolves_from_config_layer() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let role_config_path = codex_home.path().join("agents").join("researcher.toml");
    tokio::fs::create_dir_all(
        role_config_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &role_config_path,
        "developer_instructions = \"Research carefully\"\nmodel = \"gpt-5\"",
    )
    .await?;
    let layer_config = toml::from_str(
        r#"[agents.researcher]
description = "Research role"
config_file = "./agents/researcher.toml"
"#,
    )
    .expect("agent role layer config should parse");
    let config_layer_stack = codex_config::ConfigLayerStack::new(
        vec![codex_config::ConfigLayerEntry::new(
            ConfigLayerSource::User {
                file: codex_home.path().join(CONFIG_TOML_FILE).abs(),
                profile: None,
            },
            layer_config,
        )],
        Default::default(),
        codex_config::ConfigRequirementsToml::default(),
    )
    .map_err(std::io::Error::other)?;

    let config = Config::load_config_with_layer_stack(
        LOCAL_FS.as_ref(),
        ConfigToml::default(),
        ConfigOverrides {
            cwd: Some(codex_home.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
        config_layer_stack,
    )
    .await?;

    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.config_file.as_ref()),
        Some(&role_config_path)
    );

    Ok(())
}

#[tokio::test]
async fn agent_role_file_metadata_overrides_config_toml_metadata() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let role_config_path = codex_home.path().join("agents").join("researcher.toml");
    tokio::fs::create_dir_all(
        role_config_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &role_config_path,
        r#"
description = "Role metadata from file"
nickname_candidates = ["Hypatia"]
developer_instructions = "Research carefully"
model = "gpt-5.2"
"#,
    )
    .await?;
    tokio::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[agents.researcher]
description = "Research role from config"
config_file = "./agents/researcher.toml"
nickname_candidates = ["Noether"]
"#,
    )
    .await?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;
    assert_eq!(
        config.agent_roles["researcher"],
        AgentRoleConfig {
            description: Some("Role metadata from file".to_string()),
            config_file: Some(role_config_path),
            nickname_candidates: Some(vec!["Hypatia".to_string()]),
            lifetime: None,
            cwd: None,
        }
    );

    Ok(())
}

/// Write the project and its trust entry. Callers add role files before loading from packages/app.
fn setup_trusted_project(
    codex_home: &TempDir,
    repo_root: &TempDir,
    additional_config: &str,
) -> std::io::Result<ConfigBuilder> {
    let nested_cwd = repo_root.path().join("packages").join("app");
    std::fs::create_dir_all(repo_root.path().join(".git"))?;
    std::fs::write(repo_root.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
    std::fs::create_dir_all(&nested_cwd)?;

    let workspace_key = repo_root.path().to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        format!(
            r#"[projects."{workspace_key}"]
trust_level = "trusted"
{additional_config}"#
        ),
    )?;

    Ok(ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            cwd: Some(nested_cwd),
            ..Default::default()
        }))
}

#[test_case::test_case(
    r#"
name = "researcher"
description = "Role metadata from file"
model = "gpt-5.2"
"#,
    r#"
name = "reviewer"
description = "Review role"
developer_instructions = "Review carefully"
model = "gpt-5.2"
"#,
    "must define `developer_instructions`"; "missing_developer_instructions"
)]
#[test_case::test_case(
    r#"
description = "Role metadata from file"
developer_instructions = "Research carefully"
"#,
    r#"
name = "reviewer"
description = "Review role"
developer_instructions = "Review carefully"
"#,
    "must define a non-empty `name`"; "missing_name"
)]
#[tokio::test]
async fn discovered_role_missing_required_field_is_dropped_with_warning(
    researcher: &str,
    reviewer: &str,
    expected_warning: &str,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let repo_root = TempDir::new()?;
    let builder = setup_trusted_project(&codex_home, &repo_root, /*additional_config*/ "")?;

    let standalone_agents_dir = repo_root.path().join(".codex").join("agents");
    tokio::fs::create_dir_all(&standalone_agents_dir).await?;
    tokio::fs::write(standalone_agents_dir.join("researcher.toml"), researcher).await?;
    tokio::fs::write(standalone_agents_dir.join("reviewer.toml"), reviewer).await?;

    let config = builder.build().await?;
    assert!(!config.agent_roles.contains_key("researcher"));
    assert_eq!(
        config
            .agent_roles
            .get("reviewer")
            .and_then(|role| role.description.as_deref()),
        Some("Review role")
    );
    assert!(
        config
            .startup_warnings
            .iter()
            .any(|warning| warning.contains(expected_warning)),
        "{:?}",
        config.startup_warnings
    );

    Ok(())
}

#[tokio::test]
async fn legacy_agent_role_config_file_allows_missing_developer_instructions() -> std::io::Result<()>
{
    let codex_home = TempDir::new()?;
    let role_config_path = codex_home.path().join("agents").join("researcher.toml");
    tokio::fs::create_dir_all(
        role_config_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &role_config_path,
        r#"
model = "gpt-5.2"
model_reasoning_effort = "high"
"#,
    )
    .await?;
    tokio::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[agents.researcher]
description = "Research role from config"
config_file = "./agents/researcher.toml"
"#,
    )
    .await?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;
    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.description.as_deref()),
        Some("Research role from config")
    );
    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.config_file.as_ref()),
        Some(&role_config_path)
    );

    Ok(())
}

#[tokio::test]
async fn agent_role_without_description_after_merge_is_dropped_with_warning() -> std::io::Result<()>
{
    let codex_home = TempDir::new()?;
    let role_config_path = codex_home.path().join("agents").join("researcher.toml");
    tokio::fs::create_dir_all(
        role_config_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &role_config_path,
        r#"
developer_instructions = "Research carefully"
model = "gpt-5.2"
"#,
    )
    .await?;
    tokio::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[agents.researcher]
config_file = "./agents/researcher.toml"

[agents.reviewer]
description = "Review role"
"#,
    )
    .await?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;
    assert!(!config.agent_roles.contains_key("researcher"));
    assert_eq!(
        config
            .agent_roles
            .get("reviewer")
            .and_then(|role| role.description.as_deref()),
        Some("Review role")
    );
    assert!(
        config
            .startup_warnings
            .iter()
            .any(|warning| warning.contains("agent role `researcher` must define a description"))
    );

    Ok(())
}

#[tokio::test]
async fn agent_role_file_name_takes_precedence_over_config_key() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let role_config_path = codex_home.path().join("agents").join("researcher.toml");
    tokio::fs::create_dir_all(
        role_config_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &role_config_path,
        r#"
name = "archivist"
description = "Role metadata from file"
developer_instructions = "Research carefully"
model = "gpt-5.2"
"#,
    )
    .await?;
    tokio::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[agents.researcher]
description = "Research role from config"
config_file = "./agents/researcher.toml"
"#,
    )
    .await?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;
    assert_eq!(config.agent_roles.contains_key("researcher"), false);
    let role = config
        .agent_roles
        .get("archivist")
        .expect("role should use file-provided name");
    assert_eq!(role.description.as_deref(), Some("Role metadata from file"));
    assert_eq!(role.config_file.as_ref(), Some(&role_config_path));

    Ok(())
}

#[tokio::test]
async fn loads_legacy_split_agent_roles_from_config_toml() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let researcher_path = codex_home.path().join("agents").join("researcher.toml");
    let reviewer_path = codex_home.path().join("agents").join("reviewer.toml");
    tokio::fs::create_dir_all(
        researcher_path
            .parent()
            .expect("role config should have a parent directory"),
    )
    .await?;
    tokio::fs::write(
        &researcher_path,
        "developer_instructions = \"Research carefully\"\nmodel = \"gpt-5\"",
    )
    .await?;
    tokio::fs::write(
        &reviewer_path,
        "developer_instructions = \"Review carefully\"\nmodel = \"gpt-4.1\"",
    )
    .await?;
    tokio::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[agents.researcher]
description = "Research role"
config_file = "./agents/researcher.toml"
nickname_candidates = ["Hypatia", "Noether"]

[agents.reviewer]
description = "Review role"
config_file = "./agents/reviewer.toml"
nickname_candidates = ["Atlas"]
"#,
    )
    .await?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    assert_eq!(
        config.agent_roles["researcher"],
        AgentRoleConfig {
            description: Some("Research role".to_string()),
            config_file: Some(researcher_path),
            nickname_candidates: Some(vec!["Hypatia".to_string(), "Noether".to_string()]),
            lifetime: None,
            cwd: None,
        }
    );
    assert_eq!(
        config.agent_roles["reviewer"],
        AgentRoleConfig {
            description: Some("Review role".to_string()),
            config_file: Some(reviewer_path),
            nickname_candidates: Some(vec!["Atlas".to_string()]),
            lifetime: None,
            cwd: None,
        }
    );

    Ok(())
}

#[tokio::test]
async fn discovers_multiple_standalone_agent_role_files() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let repo_root = TempDir::new()?;
    let builder = setup_trusted_project(&codex_home, &repo_root, /*additional_config*/ "")?;

    let root_agent = repo_root
        .path()
        .join(".codex")
        .join("agents")
        .join("root.toml");
    std::fs::create_dir_all(
        root_agent
            .parent()
            .expect("root agent should have a parent directory"),
    )?;
    std::fs::write(
        &root_agent,
        r#"
name = "researcher"
description = "from root"
developer_instructions = "Research carefully"
"#,
    )?;

    let nested_agent = repo_root
        .path()
        .join("packages")
        .join(".codex")
        .join("agents")
        .join("review")
        .join("nested.toml");
    std::fs::create_dir_all(
        nested_agent
            .parent()
            .expect("nested agent should have a parent directory"),
    )?;
    std::fs::write(
        &nested_agent,
        r#"
name = "reviewer"
description = "from nested"
nickname_candidates = ["Atlas"]
developer_instructions = "Review carefully"
"#,
    )?;

    let sibling_agent = repo_root
        .path()
        .join("packages")
        .join(".codex")
        .join("agents")
        .join("writer.toml");
    std::fs::create_dir_all(
        sibling_agent
            .parent()
            .expect("sibling agent should have a parent directory"),
    )?;
    std::fs::write(
        &sibling_agent,
        r#"
name = "writer"
description = "from sibling"
nickname_candidates = ["Sagan"]
developer_instructions = "Write carefully"
"#,
    )?;

    let config = builder.build().await?;

    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.description.as_deref()),
        Some("from root")
    );
    assert_eq!(
        config
            .agent_roles
            .get("reviewer")
            .and_then(|role| role.description.as_deref()),
        Some("from nested")
    );
    assert_eq!(
        config
            .agent_roles
            .get("reviewer")
            .and_then(|role| role.nickname_candidates.as_ref())
            .map(|candidates| candidates.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["Atlas"])
    );
    assert_eq!(
        config
            .agent_roles
            .get("writer")
            .and_then(|role| role.description.as_deref()),
        Some("from sibling")
    );
    assert_eq!(
        config
            .agent_roles
            .get("writer")
            .and_then(|role| role.nickname_candidates.as_ref())
            .map(|candidates| candidates.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["Sagan"])
    );

    Ok(())
}

#[tokio::test]
async fn mixed_legacy_and_standalone_agent_role_sources_merge_with_precedence()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let repo_root = TempDir::new()?;
    let builder = setup_trusted_project(
        &codex_home,
        &repo_root,
        r#"
[agents.researcher]
description = "Research role from config"
config_file = "./agents/researcher.toml"
nickname_candidates = ["Noether"]

[agents.critic]
description = "Critic role from config"
config_file = "./agents/critic.toml"
nickname_candidates = ["Ada"]
"#,
    )?;

    let home_agents_dir = codex_home.path().join("agents");
    tokio::fs::create_dir_all(&home_agents_dir).await?;
    tokio::fs::write(
        home_agents_dir.join("researcher.toml"),
        r#"
developer_instructions = "Research carefully"
model = "gpt-5.2"
"#,
    )
    .await?;
    tokio::fs::write(
        home_agents_dir.join("critic.toml"),
        r#"
developer_instructions = "Critique carefully"
model = "gpt-4.1"
"#,
    )
    .await?;

    let standalone_agents_dir = repo_root.path().join(".codex").join("agents");
    tokio::fs::create_dir_all(&standalone_agents_dir).await?;
    tokio::fs::write(
        standalone_agents_dir.join("researcher.toml"),
        r#"
name = "researcher"
description = "Research role from file"
nickname_candidates = ["Hypatia"]
developer_instructions = "Research from file"
model = "gpt-5-mini"
"#,
    )
    .await?;
    tokio::fs::write(
        standalone_agents_dir.join("writer.toml"),
        r#"
name = "writer"
description = "Writer role from file"
nickname_candidates = ["Sagan"]
developer_instructions = "Write carefully"
model = "gpt-5.2"
"#,
    )
    .await?;

    let config = builder.build().await?;

    assert_eq!(
        config.agent_roles["researcher"],
        AgentRoleConfig {
            description: Some("Research role from file".to_string()),
            config_file: Some(standalone_agents_dir.join("researcher.toml")),
            nickname_candidates: Some(vec!["Hypatia".to_string()]),
            lifetime: None,
            cwd: None,
        }
    );
    assert_eq!(
        config.agent_roles["critic"],
        AgentRoleConfig {
            description: Some("Critic role from config".to_string()),
            config_file: Some(home_agents_dir.join("critic.toml")),
            nickname_candidates: Some(vec!["Ada".to_string()]),
            lifetime: None,
            cwd: None,
        }
    );
    assert_eq!(
        config
            .agent_roles
            .get("writer")
            .and_then(|role| role.description.as_deref()),
        Some("Writer role from file")
    );
    assert_eq!(
        config
            .agent_roles
            .get("writer")
            .and_then(|role| role.nickname_candidates.as_ref())
            .map(|candidates| candidates.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["Sagan"])
    );

    Ok(())
}

#[tokio::test]
async fn higher_precedence_agent_role_can_inherit_description_from_lower_layer()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let repo_root = TempDir::new()?;
    let builder = setup_trusted_project(
        &codex_home,
        &repo_root,
        r#"
[agents.researcher]
description = "Research role from config"
config_file = "./agents/researcher.toml"
"#,
    )?;

    let home_agents_dir = codex_home.path().join("agents");
    tokio::fs::create_dir_all(&home_agents_dir).await?;
    tokio::fs::write(
        home_agents_dir.join("researcher.toml"),
        r#"
developer_instructions = "Research carefully"
model = "gpt-5.2"
"#,
    )
    .await?;

    let standalone_agents_dir = repo_root.path().join(".codex").join("agents");
    tokio::fs::create_dir_all(&standalone_agents_dir).await?;
    tokio::fs::write(
        standalone_agents_dir.join("researcher.toml"),
        r#"
name = "researcher"
nickname_candidates = ["Hypatia"]
developer_instructions = "Research from file"
model = "gpt-5-mini"
"#,
    )
    .await?;

    let config = builder.build().await?;

    assert_eq!(
        config.agent_roles["researcher"],
        AgentRoleConfig {
            description: Some("Research role from config".to_string()),
            config_file: Some(standalone_agents_dir.join("researcher.toml")),
            nickname_candidates: Some(vec!["Hypatia".to_string()]),
            lifetime: None,
            cwd: None,
        }
    );

    Ok(())
}

#[tokio::test]
async fn legacy_multi_agent_opt_out_survives_a_session_override() -> std::io::Result<()> {
    let home = TempDir::new()?;
    std::fs::write(
        home.path().join(CONFIG_TOML_FILE),
        "[features]\nmulti_agent = false\n",
    )?;
    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(home.path().to_path_buf())
        .fallback_cwd(Some(home.path().to_path_buf()))
        .cli_overrides(vec![("features.multi_agent".to_string(), true.into())])
        .build()
        .await?;
    assert!(config.features.enabled(Feature::Collab));
    assert_eq!(
        legacy_multi_agent_disabled_sources(&config.config_layer_stack),
        ["user"]
    );
    Ok(())
}

#[tokio::test]
async fn load_config_resolves_agent_controls() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cfg = ConfigToml {
        agents: Some(AgentsToml {
            enabled: Some(false),
            max_depth: Some(2),
            default_subagent_model: Some("gpt-5.6-terra".to_string()),
            default_subagent_reasoning_effort: Some(ReasoningEffort::High),
            interrupt_message: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };

    let config = load_base_config(codex_home.abs(), cfg).await?;

    assert_eq!(
        (
            config.agents_enabled,
            config.agent_max_depth,
            config.agent_default_subagent_model.as_deref(),
            config.agent_default_subagent_reasoning_effort,
            config.agent_interrupt_message_enabled,
        ),
        (
            false,
            2,
            Some("gpt-5.6-terra"),
            Some(ReasoningEffort::High),
            false,
        )
    );

    Ok(())
}

fn config_with_nicknames(candidates: &[&str]) -> ConfigToml {
    ConfigToml {
        agents: Some(AgentsToml {
            roles: BTreeMap::from([(
                "researcher".to_string(),
                AgentRoleToml {
                    description: Some("Research role".to_string()),
                    nickname_candidates: Some(candidates.iter().map(ToString::to_string).collect()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn load_config_normalizes_agent_role_nickname_candidates() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cfg = config_with_nicknames(&["  Hypatia  ", "Noether"]);
    let config = load_base_config(codex_home.abs(), cfg).await?;

    assert_eq!(
        config.agent_roles["researcher"].nickname_candidates,
        Some(vec!["Hypatia".to_string(), "Noether".to_string()])
    );
    Ok(())
}

#[test_case::test_case(&[], "must contain at least one name"; "empty")]
#[test_case::test_case(&["Hypatia", " Hypatia "], "cannot contain duplicates"; "duplicate after trimming")]
#[test_case::test_case(
    &["Agent <One>"],
    "may only contain ASCII letters, digits, spaces, hyphens, and underscores";
    "unsafe characters"
)]
#[tokio::test]
async fn load_config_rejects_invalid_agent_role_nickname_candidates(
    candidates: &[&str],
    reason: &str,
) -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cfg = config_with_nicknames(candidates);
    let err = load_base_config(codex_home.abs(), cfg).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    let expected = format!("agents.researcher.nickname_candidates {reason}");
    assert!(err.to_string().contains(&expected), "{err}");
    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_config_from_feature_table() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = true
max_concurrent_threads_per_session = 5
min_wait_timeout_ms = 2500
max_wait_timeout_ms = 120000
default_wait_timeout_ms = 30000
usage_hint_text = "Custom delegation guidance."
root_agent_usage_hint_text = "Root guidance."
subagent_usage_hint_text = "Subagent guidance."
subagent_developer_instructions = "  Delegate carefully.  "
preserve_fork_prefix = false
multi_agent_mode_hint_text = "Custom mode guidance."
tool_namespace = "agents"
hide_spawn_agent_metadata = true
expose_spawn_agent_model_overrides = false
agent_polling = "enabled"
wait_agent_enabled = false
interrupt_at_item_boundary = true
disable_native_tools = true
disable_direct_message = true
message_board_in_memory = true
non_code_mode_only = true

[agents]
max_concurrent_threads_per_session = 9
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    assert!(config.features.enabled(Feature::MultiAgentV2));
    assert_eq!(config.multi_agent_v2.max_concurrent_threads_per_session, 5);
    assert_eq!(config.multi_agent_v2.min_wait_timeout_ms, 2500);
    assert_eq!(config.multi_agent_v2.max_wait_timeout_ms, 120000);
    assert_eq!(config.multi_agent_v2.default_wait_timeout_ms, 30000);
    assert_eq!(
        config.multi_agent_v2.noninteractive_default_wait_timeout_ms,
        30000
    );
    assert_eq!(
        (
            config.agent_max_threads,
            config.effective_agent_max_threads(MultiAgentVersion::V2)
        ),
        (Some(9), Some(4))
    );
    assert_eq!(
        config.multi_agent_v2.usage_hint_text.as_deref(),
        Some("Custom delegation guidance.")
    );
    assert_eq!(
        config.multi_agent_v2.root_agent_usage_hint_text.as_deref(),
        Some("Root guidance.")
    );
    assert_eq!(
        config.multi_agent_v2.subagent_usage_hint_text.as_deref(),
        Some("Subagent guidance.")
    );
    assert_eq!(
        config
            .multi_agent_v2
            .subagent_developer_instructions
            .as_deref(),
        Some("Delegate carefully.")
    );
    assert_eq!(
        config.multi_agent_v2.multi_agent_mode_hint_text.as_deref(),
        Some("Custom mode guidance.")
    );
    assert_eq!(
        config.multi_agent_v2.tool_namespace.as_deref(),
        Some("agents")
    );
    assert!(config.multi_agent_v2.hide_spawn_agent_metadata);
    assert!(!config.multi_agent_v2.preserve_fork_prefix);
    assert!(!config.multi_agent_v2.expose_spawn_agent_model_overrides);
    assert_eq!(config.multi_agent_v2.agent_polling, AgentPolling::Enabled);
    assert!(!config.multi_agent_v2.wait_agent_enabled);
    assert!(config.multi_agent_v2.interrupt_at_item_boundary);
    assert!(config.multi_agent_v2.disable_native_tools);
    assert!(config.multi_agent_v2.disable_direct_message);
    assert!(config.multi_agent_v2.message_board_in_memory);
    assert!(config.multi_agent_v2.non_code_mode_only);

    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_default_session_thread_cap_counts_root() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = true
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    assert_eq!(
        config.multi_agent_v2,
        resolve_multi_agent_v2_config(&ConfigToml::default())
    );
    assert_eq!(
        (
            config.agent_max_threads,
            config.effective_agent_max_threads(MultiAgentVersion::V2)
        ),
        (None, Some(3))
    );

    Ok(())
}

#[test]
fn multi_agent_v2_default_agent_polling_is_disabled() {
    let config = resolve_multi_agent_v2_config(&ConfigToml::default());

    assert_eq!(config.agent_polling, AgentPolling::Disabled);
}

#[test]
fn multi_agent_v2_default_wakes_interactive_and_exec_roots() {
    let config = resolve_multi_agent_v2_config(&ConfigToml::default());
    assert!(config.exec_root_wakes_on_report);
    let cli_mode = ChildReportMode::for_thread(&config, &SessionSource::Cli, true);
    let exec_mode = ChildReportMode::for_thread(&config, &SessionSource::Exec, true);

    assert_eq!(cli_mode, ChildReportMode::WakeOnReport);
    assert_eq!(exec_mode, ChildReportMode::WakeOnReport);
    let thread_spawn_mode = ChildReportMode::for_thread(
        &config,
        &SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: codex_protocol::ThreadId::new(),
            depth: 1,
            agent_path: None,
            agent_nickname: None,
            agent_role: None,
        }),
        true,
    );
    assert_eq!(thread_spawn_mode, ChildReportMode::WakeOnReport);
    assert_eq!(
        ChildReportMode::for_thread(
            &config,
            &SessionSource::Internal(InternalSessionSource::Guardian),
            true,
        ),
        ChildReportMode::WaitAgent
    );
    assert_eq!(
        ChildReportMode::for_thread(
            &config,
            &SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: codex_protocol::ThreadId::new(),
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
            false,
        ),
        ChildReportMode::WaitAgent
    );

    let messages = ResolvedModelMessages::bundled().multi_agent();
    for (mode, expect_polling_guidance) in [
        (cli_mode, false),
        (exec_mode, false),
        (ChildReportMode::WaitAgent, true),
    ] {
        let usage_hints = resolve_usage_hints_with_root_polling(
            &config,
            messages,
            /*omit_update_plan_instructions*/ false,
            mode == ChildReportMode::WaitAgent,
            /*subagent_context_token_cap*/ None,
            /*subagent_limit*/ None,
            /*config_tools_enabled*/ false,
        );
        let root = usage_hints
            .root
            .expect("root usage hint should be present")
            .body()
            .expect_text();
        assert_eq!(
            root.contains("When calling `wait_agent`, use long timeouts"),
            expect_polling_guidance
        );
    }
}

#[tokio::test]
async fn explicit_agents_disabled_overrides_default_multi_agent_v2() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        "[agents]\nenabled = false\n",
    )?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await?;

    assert!(!config.agents_enabled);
    assert!(config.features.enabled(Feature::MultiAgentV2));
    assert_eq!(
        config.multi_agent_version_override(/*selected*/ None),
        Some(MultiAgentVersion::Disabled)
    );
    assert_eq!(
        config.multi_agent_version_for_model(Some(MultiAgentVersion::V2)),
        MultiAgentVersion::Disabled
    );

    Ok(())
}

#[test]
fn multi_agent_v2_default_usage_hints_use_configured_thread_cap() {
    let config_toml = toml::from_str(
        r#"[features.multi_agent_v2]
enabled = true
max_concurrent_threads_per_session = 17
"#,
    )
    .expect("multi-agent v2 config should parse");

    let config = resolve_multi_agent_v2_config(&config_toml);
    let concurrency_guidance = "There are 17 available concurrency slots, meaning that up to 17 agents can be active at once, including you.";
    let messages = ResolvedModelMessages::bundled().multi_agent();
    assert_eq!(config.agent_polling, AgentPolling::Disabled);
    for agent_polling in [AgentPolling::Enabled, AgentPolling::Disabled] {
        let mut config = config.clone();
        config.agent_polling = agent_polling;
        let usage_hints = resolve_usage_hints(
            &config, messages, /*omit_update_plan_instructions*/ false,
            /*subagent_context_token_cap*/ None, /*subagent_limit*/ None,
            /*config_tools_enabled*/ false,
        );
        let [root, subagent] = [usage_hints.root, usage_hints.subagent].map(|hint| {
            hint.expect("default usage hints should be present")
                .body()
                .expect_text()
        });
        assert!(root.contains(concurrency_guidance));
        assert!(subagent.contains(concurrency_guidance));
        // Wake mode removes `wait_agent` for the root only; subagents keep it.
        assert_eq!(
            (
                root.contains("wait_agent"),
                subagent.contains("When calling `wait_agent`, use long timeouts"),
                subagent
                    .contains("Use `report_to_parent(kind=\"blocked\")` when something unexpected"),
            ),
            (agent_polling == AgentPolling::Enabled, true, true,)
        );
    }

    let mut empty_messages = messages;
    empty_messages.root = ResolvedMessage::Catalog("");
    empty_messages.subagent = ResolvedMessage::Catalog("");
    let usage_hints = resolve_usage_hints(
        &config,
        empty_messages,
        /*omit_update_plan_instructions*/ false,
        /*subagent_context_token_cap*/ None,
        /*subagent_limit*/ None,
        /*config_tools_enabled*/ false,
    );
    assert!(usage_hints.root.is_none() && usage_hints.subagent.is_none());
}

#[test_case::test_case(false; "native_tools")]
#[test_case::test_case(true; "native_tools_disabled")]
fn multi_agent_v2_model_override_exposure_preserves_configured_usage_hints(
    disable_native_tools: bool,
) {
    let config_toml = toml::from_str(
        r###"[features.multi_agent_v2]
enabled = true
root_agent_usage_hint_text = "## Plan tool\nRoot guidance."
subagent_usage_hint_text = "## `update_plan`\nSubagent guidance."
expose_spawn_agent_model_overrides = true
"###,
    )
    .expect("multi-agent v2 config should parse");

    let mut config = resolve_multi_agent_v2_config(&config_toml);
    config.agent_polling = AgentPolling::Enabled;
    config.disable_native_tools = disable_native_tools;
    assert!(config.expose_spawn_agent_model_overrides);
    assert_eq!(
        config.root_agent_usage_hint_text.as_deref(),
        Some("## Plan tool\nRoot guidance.")
    );
    assert_eq!(
        config.subagent_usage_hint_text.as_deref(),
        Some("## `update_plan`\nSubagent guidance.")
    );
    let mut messages = ResolvedModelMessages::bundled().multi_agent();
    messages.root = ResolvedMessage::Catalog("Catalog root base.");
    messages.subagent = ResolvedMessage::Catalog("Catalog subagent base.");
    let usage_hints = resolve_usage_hints(
        &config, messages, /*omit_update_plan_instructions*/ true,
        /*subagent_context_token_cap*/ None, /*subagent_limit*/ None,
        /*config_tools_enabled*/ false,
    );
    assert_eq!(
        (
            usage_hints.root.map(|hint| hint.body().expect_text()),
            usage_hints.subagent.map(|hint| hint.body().expect_text()),
        ),
        (
            Some("## Plan tool\nRoot guidance.".to_string()),
            Some("## `update_plan`\nSubagent guidance.".to_string()),
        )
    );
}

#[test]
fn multi_agent_v2_disabled_native_tools_keep_only_concurrency() {
    let mut config = resolve_multi_agent_v2_config(&ConfigToml::default());
    config.disable_native_tools = true;
    config.max_concurrent_threads_per_session = 17;
    let mut messages = ResolvedModelMessages::bundled().multi_agent();
    for catalog_override in [false, true] {
        if catalog_override {
            messages.root = ResolvedMessage::Catalog("Catalog root base.");
            messages.subagent = ResolvedMessage::Catalog("Catalog subagent base.");
        }
        let usage_hints = resolve_usage_hints(
            &config, messages, /*omit_update_plan_instructions*/ false,
            /*subagent_context_token_cap*/ None, /*subagent_limit*/ None,
            /*config_tools_enabled*/ false,
        );
        let expected = Some(
            crate::context::MultiAgentRoleInstructions::concurrency_only(
                /*max_concurrency*/ 17, /*config_tools_enabled*/ false,
            ),
        );
        assert_eq!(usage_hints.root, expected);
        assert_eq!(usage_hints.subagent, expected);
    }
}

#[test]
fn multi_agent_v2_exposes_model_overrides_by_default() {
    let config_toml =
        toml::from_str(r#"[features.multi_agent_v2]"#).expect("multi-agent v2 config should parse");

    let mut config = resolve_multi_agent_v2_config(&config_toml);
    assert!(config.expose_spawn_agent_model_overrides);
    let messages = ResolvedModelMessages::bundled().multi_agent();
    let usage_hints = resolve_usage_hints(
        &config, messages, /*omit_update_plan_instructions*/ false,
        /*subagent_context_token_cap*/ None, /*subagent_limit*/ None,
        /*config_tools_enabled*/ false,
    );
    config.expose_spawn_agent_model_overrides = false;
    let usage_hints_without_model_overrides = resolve_usage_hints(
        &config, messages, /*omit_update_plan_instructions*/ false,
        /*subagent_context_token_cap*/ None, /*subagent_limit*/ None,
        /*config_tools_enabled*/ false,
    );

    for (hint, hint_without_model_overrides) in [
        (usage_hints.root, usage_hints_without_model_overrides.root),
        (
            usage_hints.subagent,
            usage_hints_without_model_overrides.subagent,
        ),
    ] {
        let hint = hint
            .expect("default usage hints should be present")
            .body()
            .expect_text();
        let hint_without_model_overrides = hint_without_model_overrides
            .expect("default usage hints should be present without model overrides")
            .body()
            .expect_text();

        let model_override_guidance = hint
            .strip_prefix(hint_without_model_overrides.as_str())
            .expect("model-override guidance should extend the base usage hint");
        for required_fragment in [
            "Full-history forks",
            "`fork_turns`",
            "`model`",
            "`reasoning_effort`",
        ] {
            assert!(
                model_override_guidance.contains(required_fragment),
                "model-override guidance should contain {required_fragment}"
            );
        }
    }
}

#[tokio::test]
async fn multi_agent_v2_allows_disabled_agent_polling_without_sleep_tool() -> std::io::Result<()> {
    for config_toml in [
        r#"
[features.multi_agent_v2]
enabled = true
agent_polling = "disabled"
"#,
        r#"
[features.multi_agent_v2]
enabled = true
agent_polling = "disabled"

[features.current_time_reminder]
enabled = true
sleep_tool = false
"#,
        r#"
[features.multi_agent_v2]
enabled = true
agent_polling = "disabled"

[features.current_time_reminder]
enabled = false
sleep_tool = true
"#,
    ] {
        let codex_home = tempdir()?;
        let config = load_base_toml(codex_home.abs(), config_toml).await?;

        assert_eq!(config.multi_agent_v2.agent_polling, AgentPolling::Disabled);
    }

    Ok(())
}

#[test]
fn multi_agent_v2_preserves_empty_mode_hint_override() {
    let config_toml = toml::from_str(
        r#"[features.multi_agent_v2]
multi_agent_mode_hint_text = ""
subagent_developer_instructions = "  \t  "
"#,
    )
    .expect("multi-agent v2 config should parse");

    let expected = MultiAgentV2Config {
        subagent_developer_instructions: Some(String::new()),
        multi_agent_mode_hint_text: Some(String::new()),
        ..resolve_multi_agent_v2_config(&ConfigToml::default())
    };
    assert_eq!(resolve_multi_agent_v2_config(&config_toml), expected);
}

#[test]
fn multi_agent_v2_sibling_wake_defaults_off_and_can_be_enabled() {
    assert!(!resolve_multi_agent_v2_config(&ConfigToml::default()).sibling_wake);
    let config_toml: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
sibling_wake = true
"#,
    )
    .expect("multi-agent v2 config should parse");
    assert!(resolve_multi_agent_v2_config(&config_toml).sibling_wake);

    // The bundled subagent text states the ancestor-only rule only while it applies.
    for sibling_wake in [false, true] {
        let mut config = resolve_multi_agent_v2_config(&ConfigToml::default());
        config.sibling_wake = sibling_wake;
        let subagent = resolve_usage_hints(
            &config,
            ResolvedModelMessages::bundled().multi_agent(),
            /*omit_update_plan_instructions*/ false,
            /*subagent_context_token_cap*/ None,
            /*subagent_limit*/ None,
            /*config_tools_enabled*/ false,
        )
        .subagent
        .expect("bundled subagent hint")
        .body()
        .expect_text();
        assert_eq!(
            subagent.contains("Only an ancestor can start a turn"),
            !sibling_wake
        );
        assert!(subagent.contains("Child agents can also spawn their own sub-agents."));
    }
}

#[test]
fn multi_agent_v2_close_agents_tool_defaults_on_with_opt_out() {
    assert!(resolve_multi_agent_v2_config(&ConfigToml::default()).close_agents_tool);
    let config_toml: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
close_agents_tool = false
"#,
    )
    .expect("multi-agent v2 config should parse");
    assert!(!resolve_multi_agent_v2_config(&config_toml).close_agents_tool);
}

#[test]
fn multi_agent_v2_typed_reports_default_on_with_documented_opt_outs() {
    let defaults = resolve_multi_agent_v2_config(&ConfigToml::default());
    assert!(defaults.typed_reports);
    assert_eq!(defaults.wrap_up_after_model_calls, 150);
    let config_toml: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
typed_reports = false
wrap_up_after_model_calls = 0
"#,
    )
    .expect("multi-agent v2 config should parse");
    let config = resolve_multi_agent_v2_config(&config_toml);
    assert!(!config.typed_reports);
    assert_eq!(config.wrap_up_after_model_calls, 0);

    // The opt-out restores the earlier subagent and orchestrator guidance; hosts that hide the
    // native tools keep only concurrency guidance (neither typed-report nor native blocked text).
    for (typed_reports, disable_native_tools) in [(true, false), (false, false), (true, true)] {
        let mut config = defaults.clone();
        config.typed_reports = typed_reports;
        config.disable_native_tools = disable_native_tools;
        let typed_reports = typed_reports && !disable_native_tools;
        let hints = resolve_usage_hints(
            &config,
            ResolvedModelMessages::bundled().multi_agent(),
            /*omit_update_plan_instructions*/ false,
            /*subagent_context_token_cap*/ None,
            /*subagent_limit*/ None,
            /*config_tools_enabled*/ false,
        );
        let [root, subagent] = [hints.root, hints.subagent]
            .map(|hint| hint.expect("bundled usage hint").body().expect_text());
        assert_eq!(
            subagent.contains("If you are blocked, end your turn with your question"),
            !typed_reports && !disable_native_tools
        );
        assert_eq!(
            subagent.contains("never send progress reports"),
            typed_reports
        );
        for hint in [&root, &subagent] {
            assert_eq!(
                hint.contains("spawn a fresh agent with a self-contained brief"),
                typed_reports
            );
        }
    }
}

#[test]
fn multi_agent_v2_exec_root_wake_follows_agent_polling() {
    let config_toml: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
agent_polling = "disabled"
"#,
    )
    .expect("multi-agent v2 config should parse");
    let config = resolve_multi_agent_v2_config(&config_toml);
    assert!(config.exec_root_wakes_on_report);

    assert_eq!(
        [true, false].map(|wake_mode_active| ChildReportMode::for_thread(
            &config,
            &SessionSource::Exec,
            wake_mode_active,
        )),
        [ChildReportMode::WakeOnReport, ChildReportMode::WaitAgent],
    );
    let enabled: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
agent_polling = "enabled"
"#,
    )
    .expect("multi-agent v2 config should parse");
    let enabled = resolve_multi_agent_v2_config(&enabled);
    assert!(!enabled.exec_root_wakes_on_report);
    assert_eq!(
        ChildReportMode::for_thread(&enabled, &SessionSource::Exec, true),
        ChildReportMode::WaitAgent
    );
}

#[test]
fn multi_agent_v2_exec_session_without_agent_polling_resolves_to_drain() {
    let config_toml: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
enabled = true
"#,
    )
    .expect("multi-agent v2 config should parse");
    let config = resolve_multi_agent_v2_config(&config_toml);

    assert_eq!(
        (
            config.agent_polling,
            config.exec_root_wakes_on_report,
            ChildReportMode::for_thread(&config, &SessionSource::Exec, true),
        ),
        (AgentPolling::Disabled, true, ChildReportMode::WakeOnReport),
    );
}

#[test]
fn multi_agent_v2_noninteractive_wait_default_is_longer_and_bounded() {
    let default = resolve_multi_agent_v2_config(&ConfigToml::default());
    assert_eq!(
        [
            SessionSource::Cli,
            SessionSource::Exec,
            SessionSource::SubAgent(SubAgentSource::Review),
        ]
        .map(|source| default.default_wait_timeout_ms_for(&source)),
        [30_000, 300_000, 300_000],
    );

    let bounded: ConfigToml = toml::from_str(
        r#"[features.multi_agent_v2]
max_wait_timeout_ms = 60000
"#,
    )
    .expect("multi-agent v2 config should parse");
    assert_eq!(
        resolve_multi_agent_v2_config(&bounded).default_wait_timeout_ms_for(&SessionSource::Exec),
        60_000,
    );
}

#[tokio::test]
async fn multi_agent_v2_empty_usage_hint_overrides_are_preserved() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = true
root_agent_usage_hint_text = ""
subagent_usage_hint_text = ""
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    let mut messages = ResolvedModelMessages::bundled().multi_agent();
    messages.root = ResolvedMessage::Catalog("catalog root");
    messages.subagent = ResolvedMessage::Catalog("catalog subagent");
    let usage_hints = resolve_usage_hints(
        &config.multi_agent_v2,
        messages,
        /*omit_update_plan_instructions*/ false,
        /*subagent_context_token_cap*/ None,
        /*subagent_limit*/ None,
        /*config_tools_enabled*/ false,
    );
    assert_eq!(
        (
            config.multi_agent_v2.root_agent_usage_hint_text.as_deref(),
            config.multi_agent_v2.subagent_usage_hint_text.as_deref(),
            usage_hints.root,
            usage_hints.subagent,
        ),
        (Some(""), Some(""), None, None)
    );

    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_uses_agents_max_concurrent_threads_per_session() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = true

[agents]
max_concurrent_threads_per_session = 7
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;
    assert_eq!(
        (
            config.multi_agent_v2.max_concurrent_threads_per_session,
            config.effective_agent_max_threads(MultiAgentVersion::V2),
        ),
        (8, Some(7))
    );

    Ok(())
}

#[tokio::test]
async fn catalog_v2_allows_agents_thread_limit_when_feature_disabled() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = false

[agents]
max_concurrent_threads_per_session = 3
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    assert_eq!(
        (
            config.multi_agent_v2.max_concurrent_threads_per_session,
            config.effective_agent_max_threads(MultiAgentVersion::V2),
        ),
        (4, Some(3))
    );

    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_rejects_invalid_wait_timeouts() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = true
min_wait_timeout_ms = 0
max_wait_timeout_ms = 0
default_wait_timeout_ms = 0
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    assert_eq!(config.multi_agent_v2.min_wait_timeout_ms, 0);
    assert_eq!(config.multi_agent_v2.max_wait_timeout_ms, 0);
    assert_eq!(config.multi_agent_v2.default_wait_timeout_ms, 0);

    for (settings, expected_error) in [
        (
            "min_wait_timeout_ms = -1",
            "features.multi_agent_v2.min_wait_timeout_ms must be at least 0",
        ),
        (
            "min_wait_timeout_ms = 3600001",
            "features.multi_agent_v2.min_wait_timeout_ms must be at most 3600000",
        ),
        (
            "max_wait_timeout_ms = -1",
            "features.multi_agent_v2.max_wait_timeout_ms must be at least 0",
        ),
        (
            "max_wait_timeout_ms = 3600001",
            "features.multi_agent_v2.max_wait_timeout_ms must be at most 3600000",
        ),
        (
            "default_wait_timeout_ms = -1",
            "features.multi_agent_v2.default_wait_timeout_ms must be at least 0",
        ),
        (
            "min_wait_timeout_ms = 1000\nmax_wait_timeout_ms = 500",
            "features.multi_agent_v2.min_wait_timeout_ms must be at most features.multi_agent_v2.max_wait_timeout_ms",
        ),
        (
            "min_wait_timeout_ms = 1000\nmax_wait_timeout_ms = 2000\ndefault_wait_timeout_ms = 500",
            "features.multi_agent_v2.default_wait_timeout_ms must be at least features.multi_agent_v2.min_wait_timeout_ms",
        ),
        (
            "min_wait_timeout_ms = 1000\nmax_wait_timeout_ms = 2000\ndefault_wait_timeout_ms = 2500",
            "features.multi_agent_v2.default_wait_timeout_ms must be at most features.multi_agent_v2.max_wait_timeout_ms",
        ),
    ] {
        std::fs::write(
            codex_home.path().join(CONFIG_TOML_FILE),
            format!("[features.multi_agent_v2]\nenabled = true\n{settings}\n"),
        )?;
        let err = load_config_with_home_as_cwd(&codex_home)
            .await
            .expect_err(settings);
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{settings}");
        assert_eq!(err.to_string(), expected_error, "{settings}");
    }

    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_rejects_invalid_tool_namespace() -> std::io::Result<()> {
    for (namespace, expected_message) in [
        (
            "bad namespace",
            "features.multi_agent_v2.tool_namespace must match ^[a-zA-Z0-9_-]+$",
        ),
        (
            "functions",
            "features.multi_agent_v2.tool_namespace uses a reserved namespace: functions",
        ),
    ] {
        let codex_home = TempDir::new()?;
        std::fs::write(
            codex_home.path().join(CONFIG_TOML_FILE),
            format!(
                r#"[features.multi_agent_v2]
enabled = true
tool_namespace = "{namespace}"
"#
            ),
        )?;

        let err = load_config_with_home_as_cwd(&codex_home)
            .await
            .expect_err("invalid multi_agent_v2 tool namespace should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), expected_message);
    }

    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_session_thread_cap_one_disallows_subagents() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features.multi_agent_v2]
enabled = true
max_concurrent_threads_per_session = 1
"#,
    )?;

    let config = load_config_with_home_as_cwd(&codex_home).await?;

    assert_eq!(config.multi_agent_v2.max_concurrent_threads_per_session, 1);
    assert_eq!(
        (
            config.agent_max_threads,
            config.effective_agent_max_threads(MultiAgentVersion::V2)
        ),
        (None, Some(0))
    );

    Ok(())
}
