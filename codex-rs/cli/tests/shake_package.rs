#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use codex_features::Feature;
use codex_utils_cargo_bin::cargo_bin;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use tempfile::TempDir;
use tokio::time::timeout;

struct Package {
    root: TempDir,
    fixture: TempDir,
}

impl Package {
    fn new() -> Result<Self> {
        let executable = cargo_bin("codex")?;
        let root = tempfile::tempdir_in(executable.parent().context("missing binary directory")?)?;
        let fixture = TempDir::new()?;
        fs::create_dir(root.path().join("bin"))?;
        fs::hard_link(executable, root.path().join("bin/codex"))?;
        fs::write(
            root.path().join("codex-package.json"),
            r#"{"layoutVersion":1,"version":"0.0.0","entrypoint":"bin/codex"}"#,
        )?;
        let skill = root
            .path()
            .join("codex-resources/shake-skills/codex-shake-wait-for");
        fs::create_dir_all(&skill)?;
        fs::write(
            skill.join("SKILL.md"),
            include_str!("../../../docs/shake-wait-for/SKILL.md"),
        )?;
        let estimate = root.path().join("codex-resources/shake-estimate");
        let contract = estimate.join("nenpi_contract");
        fs::create_dir_all(&contract)?;
        fs::write(
            estimate.join("estimate.py"),
            include_bytes!("../../../docs/shake-bench/estimate/estimate.py"),
        )?;
        fs::write(contract.join("__init__.py"), b"")?;
        fs::write(
            contract.join("activity_model.py"),
            include_bytes!("../../../docs/shake-bench/estimate/nenpi_contract/activity_model.py"),
        )?;
        fs::write(
            contract.join("command_classification.py"),
            include_bytes!(
                "../../../docs/shake-bench/estimate/nenpi_contract/command_classification.py"
            ),
        )?;
        Ok(Self { root, fixture })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.root.path().join("bin/codex"));
        command
            .current_dir(self.fixture.path())
            .env("CODEX_HOME", self.fixture.path())
            .env("CODEX_SQLITE_HOME", self.fixture.path())
            .env("XDG_STATE_HOME", self.fixture.path())
            .env("CODEX_API_KEY", "fixture")
            .env_remove("CODEX_ACCESS_TOKEN");
        command
    }
}

#[test]
fn estimate_runs_bundled_resources_outside_normal_startup() -> Result<()> {
    let package = Package::new()?;
    let directory = package.fixture.path();
    fs::write(
        directory.join("argparse.py"),
        "raise RuntimeError('cwd import')",
    )?;
    fs::write(
        directory.join(".env"),
        "CODEX_HOME=/nonexistent-dotenv-canary",
    )?;
    let python_path = std::env::var_os("PATH").context("missing PATH")?;
    let python_path = std::env::join_paths(
        std::iter::once(std::path::PathBuf::from(".")).chain(std::env::split_paths(&python_path)),
    )?;
    fs::write(directory.join("python3"), "#!/bin/sh\nexit 47\n")?;
    fs::set_permissions(directory.join("python3"), fs::Permissions::from_mode(0o755))?;

    let output = package
        .command()
        .args(["estimate", "--since", "7d", "--json"])
        .env("PYTHONPATH", directory)
        .env("PATH", python_path)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["coverage"]["profile_homes_missing_rollouts"], 1);
    assert!(!String::from_utf8(output.stdout)?.contains(&*directory.to_string_lossy()));
    assert!(!directory.join("tmp").exists());
    Ok(())
}

#[tokio::test]
async fn packaged_skill_is_visible_only_after_opt_in_and_respects_bundled_skill_config()
-> Result<()> {
    let package = Package::new()?;
    let server = responses::start_mock_server().await;
    MockResponsesConfig::new(&server.uri())
        .with_sandbox_mode("danger-full-access")
        .disable_feature(Feature::CodeMode)
        .write(package.fixture.path())?;
    let mock = responses::mount_sse_sequence(
        &server,
        (0..4)
            .map(|_| {
                responses::sse(vec![
                    responses::ev_response_created("resp"),
                    responses::ev_assistant_message("msg", "complete"),
                    responses::ev_completed("resp"),
                ])
            })
            .collect(),
    )
    .await;
    for (index, (choice, config, expected)) in [
        (None, None, false),
        (Some("bundled"), None, true),
        (None, Some("skills.bundled.enabled=false"), false),
        (Some("existing"), None, false),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(choice) = choice {
            let output = package
                .command()
                .args(["wait-for", "guidance", choice])
                .output()?;
            assert!(output.status.success(), "{output:?}");
        }
        let mut command: tokio::process::Command = package.command().into();
        if let Some(config) = config {
            command.args(["-c", config]);
        }
        let output = timeout(
            Duration::from_secs(20),
            command
                .args([
                    "exec",
                    "--ephemeral",
                    "--skip-git-repo-check",
                    "test packaged skill",
                ])
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let request = timeout(Duration::from_secs(10), mock.wait_for_request(index)).await?;
        let messages = request.message_input_texts("developer").join("\n");
        assert_eq!(
            messages.contains("codex-shake-wait-for"),
            expected,
            "{messages}"
        );
    }
    assert!(
        !package
            .fixture
            .path()
            .join("codex-shake/wait-for-guidance-v1-seen")
            .exists()
    );
    Ok(())
}
