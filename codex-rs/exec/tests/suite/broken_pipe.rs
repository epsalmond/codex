#![cfg(unix)]

use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex_exec::test_codex_exec;
use pretty_assertions::assert_eq;
use std::io::BufRead;
use std::io::BufReader;
use std::process::Command;
use std::process::Stdio;
use wiremock::MockServer;

fn exec_sse_response() -> String {
    responses::sse(vec![
        responses::ev_response_created("resp-broken-pipe"),
        responses::ev_assistant_message("msg-broken-pipe", "final answer"),
        responses::ev_completed("resp-broken-pipe"),
    ])
}

fn std_command_with_server(
    test: &core_test_support::test_codex_exec::TestCodexExecBuilder,
    server: &MockServer,
) -> Command {
    let assert_cmd = test.cmd_with_server(server);
    let mut cmd = Command::new(assert_cmd.get_program());
    cmd.args(assert_cmd.get_args())
        .envs(assert_cmd.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .current_dir(test.cwd_path())
        .env("RUST_LOG", "off");
    cmd
}

fn broken_pipe_stdio() -> std::io::Result<Stdio> {
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    Ok(Stdio::from(writer))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_mode_exits_zero_when_stdout_pipe_is_closed() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;

    let output = std_command_with_server(&test, &server)
        .args(["--skip-git-repo-check", "reply"])
        .stdin(Stdio::null())
        .stdout(broken_pipe_stdio()?)
        .stderr(Stdio::piped())
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(
        !stderr.contains("Failed to write final output"),
        "stderr: {stderr}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_mode_exits_zero_when_stderr_pipe_is_closed() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;

    let output = std_command_with_server(&test, &server)
        .args(["--skip-git-repo-check", "reply"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(broken_pipe_stdio()?)
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    assert_eq!(stdout, "final answer\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_mode_exits_zero_when_stdout_pipe_is_closed() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;

    let output = std_command_with_server(&test, &server)
        .args(["--skip-git-repo-check", "--json", "reply"])
        .stdin(Stdio::null())
        .stdout(broken_pipe_stdio()?)
        .stderr(Stdio::piped())
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(
        !stderr.contains("Failed to write final output"),
        "stderr: {stderr}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_mode_exits_zero_when_stdout_pipe_closes_after_first_line() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;

    let mut child = std_command_with_server(&test, &server)
        .args(["--skip-git-repo-check", "--json", "reply"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut reader = BufReader::new(child.stdout.take().expect("stdout piped"));
    let mut first_line = String::new();
    let bytes = reader.read_line(&mut first_line)?;
    assert!(bytes > 0, "expected at least one JSONL event");
    // Simulate `| head -n 1`: close the read end immediately after the first line.
    drop(reader);

    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&first_line)?;
    assert_eq!(parsed["type"], "thread.started");
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_mode_with_stdin_exits_zero_when_stderr_pipe_is_closed() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;

    let mut child = std_command_with_server(&test, &server)
        .args(["--skip-git-repo-check", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(broken_pipe_stdio()?)
        .spawn()?;

    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin.write_all(b"reply from stdin\n")?;
    }

    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    assert!(stdout.contains("final answer"), "stdout: {stdout}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_last_message_broken_pipe_exits_one_without_panicking() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;

    for json_flag in [None, Some("--json")] {
        let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;
        let output = std_command_with_server(&test, &server)
            .arg("--skip-git-repo-check")
            .args(json_flag)
            .args(["--output-last-message", "/dev/stderr", "reply"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(broken_pipe_stdio()?)
            .output()?;

        assert_eq!(
            output.status.code(),
            Some(1),
            "json_flag={json_flag:?} status={:?}",
            output.status
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_last_message_file_succeeds_when_stdout_and_stderr_pipes_are_closed()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;

    for (name, json_flag) in [("human", None), ("json", Some("--json"))] {
        let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;
        let output_path = test.cwd_path().join(format!("last-message-{name}.txt"));
        let output = std_command_with_server(&test, &server)
            .arg("--skip-git-repo-check")
            .args(json_flag)
            .arg("--output-last-message")
            .arg(&output_path)
            .arg("reply")
            .stdin(Stdio::null())
            .stdout(broken_pipe_stdio()?)
            .stderr(broken_pipe_stdio()?)
            .output()?;

        assert_eq!(
            output.status.code(),
            Some(0),
            "mode={name} status={:?}",
            output.status
        );
        assert_eq!(std::fs::read_to_string(&output_path)?, "final answer");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_broken_pipe_output_errors_still_exit_one() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let dev_full = std::path::Path::new("/dev/full");
    if !dev_full.exists() {
        return Ok(());
    }

    let test = test_codex_exec();
    let server = responses::start_mock_server().await;

    // Non-BrokenPipe stdout error (ENOSPC) in both human and JSON modes must exit 1 without panicking.
    for (name, json_flag) in [("human", None), ("json", Some("--json"))] {
        let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;
        let full = std::fs::OpenOptions::new().write(true).open(dev_full)?;
        let output = std_command_with_server(&test, &server)
            .arg("--skip-git-repo-check")
            .args(json_flag)
            .arg("reply")
            .stdin(Stdio::null())
            .stdout(Stdio::from(full))
            .stderr(Stdio::piped())
            .output()?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "mode={name} stdout=/dev/full stderr={stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "mode={name} stdout=/dev/full stderr={stderr}"
        );
        assert!(
            stderr.contains("Failed to write final output"),
            "mode={name} stdout=/dev/full stderr={stderr}"
        );
    }

    // Non-BrokenPipe stderr error (ENOSPC) in human mode must also exit 1 without panicking.
    let _mock = responses::mount_sse_once(&server, exec_sse_response()).await;
    let full = std::fs::OpenOptions::new().write(true).open(dev_full)?;
    let output = std_command_with_server(&test, &server)
        .args(["--skip-git-repo-check", "reply"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(full))
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(1),
        "human stderr=/dev/full status={:?}",
        output.status
    );
    Ok(())
}
