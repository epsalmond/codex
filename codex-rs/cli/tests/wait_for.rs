#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use codex_features::Feature;
use codex_utils_cargo_bin::cargo_bin;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::timeout;

#[test]
fn logs_literal_arguments_without_loading_codex_environment() -> Result<()> {
    let fixture = TempDir::new()?;
    let codex_home = fixture.path().join("codex");
    fs::create_dir(&codex_home)?;
    fs::write(codex_home.join(".env"), "SHAKE_WAIT_FOR_CANARY=dotenv\n")?;

    let output = Command::new(cargo_bin("codex")?)
        .args(["wait-for", "run", "--", "/bin/sh", "-c"])
        .arg(
            r#"printf '%s\n' "$1" "${SHAKE_WAIT_FOR_CANARY-unset}" "${OSC7577_TOKEN-unset}"
if read -r unexpected; then exit 44; fi
printf 'stderr\n' >&2"#,
        )
        .args(["child", "$() ; *"])
        .env("CODEX_HOME", &codex_home)
        .env("XDG_STATE_HOME", fixture.path())
        .env("OSC7577_TOKEN", "test-secret")
        .env_remove("SHAKE_WAIT_FOR_CANARY")
        .output()?;

    let stdout = String::from_utf8(output.stdout)?;
    assert!(output.status.success(), "{stdout}\n{:?}", output.stderr);
    assert!(stdout.contains("status=success exit=0"), "{stdout}");
    assert!(!stdout.contains("stderr"), "{stdout}");
    let path = stdout
        .lines()
        .next()
        .and_then(|line| line.split_once(" log="))
        .map(|(_, path)| path)
        .context("missing log path")?;
    let path: std::path::PathBuf = serde_json::from_str(path)?;
    assert_eq!(
        fs::read_to_string(&path)?,
        "$() ; *\nunset\nunset\nstderr\n"
    );
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    let parent = path.parent().context("log path has no parent")?;
    assert_eq!(fs::metadata(parent)?.permissions().mode() & 0o777, 0o700);
    assert!(!codex_home.join("tmp").exists());
    Ok(())
}

#[test]
fn propagates_exit_and_rejects_remote_options() -> Result<()> {
    let fixture = TempDir::new()?;
    let executable = cargo_bin("codex")?;
    let output = Command::new(&executable)
        .args(["wait-for", "run", "--", "/bin/sh", "-c", "exit 42"])
        .env("CODEX_HOME", fixture.path().join("nonexistent"))
        .env("XDG_STATE_HOME", fixture.path())
        .output()?;
    assert_eq!(output.status.code(), Some(42));
    assert!(String::from_utf8(output.stdout)?.contains("status=failed exit=42"));

    let output = Command::new(executable)
        .args([
            "--remote",
            "ws://127.0.0.1:1",
            "wait-for",
            "run",
            "--",
            "/bin/true",
        ])
        .env("CODEX_HOME", fixture.path().join("nonexistent"))
        .env("XDG_STATE_HOME", fixture.path())
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(!fixture.path().join("nonexistent").exists());
    Ok(())
}

#[test]
fn distinguishes_launch_failure_from_a_command_killed_by_a_signal() -> Result<()> {
    let fixture = TempDir::new()?;
    let executable = cargo_bin("codex")?;
    let output = Command::new(&executable)
        .args(["wait-for", "run", "--"])
        .arg(fixture.path().join("missing-executable"))
        .env("XDG_STATE_HOME", fixture.path())
        .output()?;
    assert_eq!(output.status.code(), Some(127));
    assert!(String::from_utf8(output.stdout)?.contains("status=launch_error exit=127"));

    let output = Command::new(executable)
        .args(["wait-for", "run", "--", "/bin/sh", "-c", "kill -TERM $$"])
        .env("XDG_STATE_HOME", fixture.path())
        .output()?;
    assert_eq!(output.status.code(), Some(143));
    assert!(String::from_utf8(output.stdout)?.contains("status=failed exit=143"));
    Ok(())
}

#[tokio::test]
async fn interrupts_the_group_even_when_a_descendant_ignores_the_signal() -> Result<()> {
    for (signal, exit_code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let fixture = TempDir::new()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let waiter = tokio::process::Command::new(cargo_bin("codex")?)
            .args(["wait-for", "run", "--", "/bin/bash", "-c"])
            .arg(
                r#"(trap '' INT TERM
exec 3<>"/dev/tcp/127.0.0.1/$1"
printf ready >&3
read -r line <&3) &
wait"#,
            )
            .arg("leader")
            .arg(listener.local_addr()?.port().to_string())
            .env("XDG_STATE_HOME", fixture.path())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let deadline = Duration::from_secs(10);
        let (mut connection, _) = timeout(deadline, listener.accept()).await??;
        let mut ready = [0; 5];
        timeout(deadline, connection.read_exact(&mut ready)).await??;
        assert_eq!(&ready, b"ready");
        let pid = waiter.id().context("waiter has no process ID")?;
        // SAFETY: target only the child this test spawned and still owns.
        let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
        assert_eq!(result, 0, "could not signal waiter");
        let output = timeout(deadline, waiter.wait_with_output()).await??;
        assert_eq!(output.status.code(), Some(exit_code));
        let stdout = String::from_utf8(output.stdout)?;
        assert!(
            stdout.contains(&format!("status=interrupted exit={exit_code}")),
            "{stdout}"
        );
        assert_eq!(timeout(deadline, connection.read(&mut ready)).await??, 0);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_tty_watcher_delivers_status_with_and_without_automatic_completion() -> Result<()> {
    let executable = cargo_bin("codex")?;
    let quoted_executable = format!("'{}'", executable.to_string_lossy().replace('\'', "'\\''"));
    for automatic in [true, false] {
        let fixture = TempDir::new()?;
        let server = responses::start_mock_server().await;
        let config = MockResponsesConfig::new(&server.uri())
            .with_sandbox_mode("danger-full-access")
            .enable_feature(Feature::UnifiedExec)
            .disable_feature(Feature::CodeMode);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let (config, command, yield_ms) = if automatic {
            (
                config.enable_feature(Feature::AsyncProcessCompletion),
                format!(
                    r#"{quoted_executable} wait-for run -- /bin/bash -c 'exec 3<>"/dev/tcp/127.0.0.1/{port}"; read -r line <&3; exit 7'"#,
                    port = listener.local_addr()?.port(),
                ),
                5,
            )
        } else {
            (
                config.disable_feature(Feature::AsyncProcessCompletion),
                format!("{quoted_executable} wait-for run -- /bin/sh -c 'exit 7'"),
                5000,
            )
        };
        config.write(fixture.path())?;
        let arguments = json!({ "cmd": command, "tty": false, "yield_time_ms": yield_ms });
        let mut replies = vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call(
                    "wait-for-test",
                    "exec_command",
                    &arguments.to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message("msg-2", "watcher submitted"),
                responses::ev_completed("resp-2"),
            ]),
        ];
        if automatic {
            replies.push(responses::sse(vec![
                responses::ev_response_created("resp-3"),
                responses::ev_assistant_message("msg-3", "watcher finished"),
                responses::ev_completed("resp-3"),
            ]));
        }
        let mock = responses::mount_sse_sequence(&server, replies).await;
        let process = tokio::process::Command::new(&executable)
            .current_dir(fixture.path())
            .env("CODEX_HOME", fixture.path())
            .env("CODEX_SQLITE_HOME", fixture.path())
            .env("XDG_STATE_HOME", fixture.path())
            .env("CODEX_API_KEY", "dummy")
            .env_remove("CODEX_ACCESS_TOKEN")
            .args([
                "exec",
                "--ephemeral",
                "--skip-git-repo-check",
                "wait for fixture",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let deadline = Duration::from_secs(20);
        if automatic {
            let (mut gate, _) = timeout(deadline, listener.accept()).await??;
            timeout(deadline, mock.wait_for_request(1)).await?;
            gate.write_all(b"continue\n").await?;
        }
        let output = timeout(deadline, process.wait_with_output()).await??;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let last_request = mock.last_request().context("missing model request")?;
        if automatic {
            let messages = last_request.message_input_texts("user");
            assert!(
                messages
                    .iter()
                    .any(|text| text.starts_with("<async_tool_completion>")
                        && text.contains("status=exited(7)")
                        && text.contains("status=failed exit=7"))
            );
        } else {
            let text = last_request
                .function_call_output_text("wait-for-test")
                .context("missing tool result")?;
            assert!(text.contains("status=failed exit=7"), "{text}");
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn uses_a_private_temp_log_when_state_is_read_only() -> Result<()> {
    let fixture = TempDir::new()?;
    let output = Command::new(cargo_bin("codex")?)
        .args(["wait-for", "run", "--", "/bin/sh", "-c", "printf fallback"])
        .env("XDG_STATE_HOME", "/sys")
        .env("TMPDIR", fixture.path())
        .output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(output.status.success(), "{stdout}\n{:?}", output.stderr);
    let path = stdout
        .trim_end()
        .split_once(" log=")
        .context("missing log")?
        .1;
    let path: std::path::PathBuf = serde_json::from_str(path)?;
    let parent = path.parent().context("missing log directory")?;
    assert_eq!(parent.parent(), Some(fixture.path()));
    assert_eq!(fs::metadata(parent)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(path)?, "fallback");
    Ok(())
}

#[test]
fn records_guidance_outside_codex_home_and_requires_the_bundle_to_enable_it() -> Result<()> {
    let fixture = TempDir::new()?;
    let executable = cargo_bin("codex")?;
    let codex_home = fixture.path().join("codex");
    let preference = fixture.path().join("codex-shake/wait-for-guidance-v1");
    for choice in ["existing", "skip", "bundled"] {
        let output = Command::new(&executable)
            .args(["wait-for", "guidance", choice])
            .env("CODEX_HOME", &codex_home)
            .env("XDG_STATE_HOME", fixture.path())
            .output()?;
        assert_eq!(output.status.success(), choice != "bundled", "{output:?}");
        let expected = if choice == "existing" {
            "existing\n"
        } else {
            "skip\n"
        };
        assert_eq!(fs::read_to_string(&preference)?, expected);
        assert!(!codex_home.exists());
    }
    Ok(())
}
