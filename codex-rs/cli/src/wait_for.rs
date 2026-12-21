use std::ffi::OsString;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(bin_name = "codex-shake wait-for")]
pub(crate) struct WaitForCli {
    #[command(subcommand)]
    command: WaitForCommand,
}

#[derive(Debug, clap::Subcommand)]
enum WaitForCommand {
    /// Run a non-interactive command once and retain its combined output in a private log.
    Run {
        /// Executable and arguments. Place them after `--`.
        #[arg(last = true, required = true, num_args = 1.., value_name = "COMMAND")]
        command: Vec<OsString>,
    },
}

impl WaitForCli {
    pub(crate) fn run(self) -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            let WaitForCommand::Run { command } = self.command;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            std::process::exit(runtime.block_on(unix::run(&command)));
        }
        #[cfg(not(unix))]
        {
            let WaitForCommand::Run { command } = self.command;
            drop(command);
            anyhow::bail!("wait-for run currently requires Linux or macOS");
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsString;
    use std::fs;
    use std::fs::File;
    use std::fs::OpenOptions;
    use std::io;
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    use codex_utils_absolute_path::AbsolutePathBufGuard;
    use codex_utils_pty::process_group::detach_from_tty;
    use codex_utils_pty::process_group::interrupt_process_group;
    use codex_utils_pty::process_group::kill_process_group;
    use codex_utils_pty::process_group::terminate_process_group;
    use tokio::process::Command;
    use tokio::signal::unix::SignalKind;
    use tokio::signal::unix::signal;

    const RUNNER_ERROR: i32 = 125;
    // The outer Codex tool can escalate cancellation to KILL after its own
    // grace period. Finish signalling the nested process group before then.
    const CLEANUP_GRACE: Duration = Duration::from_millis(20);

    pub(super) async fn run(command: &[OsString]) -> i32 {
        let started_at = Instant::now();
        let (log, path) = match private_log() {
            Ok(log) => log,
            Err(error) => {
                eprintln!("wait-for: could not create private log: {error}");
                return RUNNER_ERROR;
            }
        };
        let (status, code) = match run_to_completion(command, &log).await {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("wait-for: {error}");
                ("runner_error", RUNNER_ERROR)
            }
        };
        let size = log.metadata().map_or(0, |metadata| metadata.len());
        // Keep output content in the user-only file. The completion event has its
        // own output cap and may be sent to the model or written to a transcript.
        let summary = format!(
            "wait-for: status={status} exit={code} elapsed={:.3}s output_bytes={size} log={}\n",
            started_at.elapsed().as_secs_f64(),
            serde_json::Value::String(path.to_string_lossy().into_owned()),
        );
        // Closed stdout must not replace the command's exit status.
        let _ = io::stdout().lock().write_all(summary.as_bytes());
        code
    }

    fn private_log() -> io::Result<(File, PathBuf)> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                AbsolutePathBufGuard::home_directory().map(|home| home.join(".local/state"))
            })
            .ok_or_else(|| io::Error::other("set XDG_STATE_HOME to an absolute state directory"))?;
        let root = state.join("codex-shake/wait-for");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&root)?;
        let directory = tempfile::Builder::new()
            .prefix("run-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let path = directory.path().join("command.log");
        let log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        // Keep the log after the waiter exits. The caller owns retention.
        let _ = directory.keep();
        Ok((log, path))
    }

    async fn run_to_completion(
        command: &[OsString],
        log: &File,
    ) -> io::Result<(&'static str, i32)> {
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut command_runner = Command::new(&command[0]);
        command_runner
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .kill_on_drop(true);
        // SAFETY: the helper only uses async-signal-safe process session syscalls.
        unsafe { command_runner.pre_exec(detach_from_tty) };
        let mut child = match command_runner.spawn() {
            Ok(child) => child,
            Err(error) => {
                let mut log = log;
                let _ = writeln!(log, "Could not launch command: {error}");
                let code = if error.kind() == io::ErrorKind::NotFound {
                    127
                } else {
                    126
                };
                return Ok(("launch_error", code));
            }
        };
        let group = child
            .id()
            .ok_or_else(|| io::Error::other("missing command process ID"))?;
        let number = tokio::select! {
            biased;
            _ = interrupt.recv() => libc::SIGINT,
            _ = terminate.recv() => libc::SIGTERM,
            result = child.wait() => {
                let status = result?;
                let code = status.code().or_else(|| status.signal().map(|number| 128 + number));
                return Ok((if status.success() { "success" } else { "failed" }, code.unwrap_or(RUNNER_ERROR)));
            }
        };
        let graceful_result = if number == libc::SIGINT {
            interrupt_process_group(group)
        } else {
            terminate_process_group(group).map(|_| ())
        };
        // Keep the leader unreaped until the final signal, so its original group
        // ID cannot be reused while descendants finish (or ignore) cleanup.
        tokio::time::sleep(CLEANUP_GRACE).await;
        let hard_result = kill_process_group(group);
        if hard_result.is_err() {
            // If group delivery failed, at least stop the direct child.
            child.start_kill()?;
        }
        child.wait().await?;
        if let Err(error) = graceful_result.and(hard_result) {
            eprintln!("wait-for: could not signal the entire command group: {error}");
        }
        Ok(("interrupted", 128 + number))
    }
}
