use anyhow::Context;
use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsFd;
use std::path::Path;

use codex_app_server_protocol::ServerNotification;
use codex_core::config::Config;
use codex_exec_server::BoundOutput;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_utils_path_uri::PathUri;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexStatus {
    Running,
    InitiateShutdown,
}

pub(crate) trait EventProcessor {
    fn output(&mut self) -> &mut ExecOutput;

    /// Print summary of effective configuration and user prompt.
    fn print_config_summary(
        &mut self,
        config: &Config,
        prompt: &str,
        session_configured: &SessionConfiguredEvent,
        workspace_roots: &[PathUri],
    );

    fn print_thread_started(&mut self, thread_id: &str);

    /// Handle a single typed app-server notification emitted by the agent.
    fn process_server_notification(&mut self, notification: ServerNotification) -> CodexStatus;

    /// Handle a local exec warning that is not represented as an app-server notification.
    fn process_warning(&mut self, message: String) -> CodexStatus;

    fn print_final_output(&mut self, output: Option<BoundOutput>) -> anyhow::Result<()>;
}

/// Reports a failed final-output write. The default exec log filter hides `warn!`, so this goes
/// to stderr directly, through the interruptible writer when one is active.
pub(crate) fn report_final_output_error(
    event_processor: &mut dyn EventProcessor,
    err: &anyhow::Error,
) {
    let _ = event_processor
        .output()
        .try_stderr(format_args!("Failed to write final output: {err}"));
}

pub(crate) async fn print_final_output_before_cleanup<T>(
    event_processor: &mut dyn EventProcessor,
    output: Option<BoundOutput>,
    cleanup: impl Future<Output = T>,
) -> (anyhow::Result<()>, T) {
    let output_result = event_processor.print_final_output(output);
    let cleanup_result = cleanup.await;
    (output_result, cleanup_result)
}

/// Writes a line to stderr, treating a broken pipe as a benign early consumer exit.
pub(crate) fn write_stderr_line(args: std::fmt::Arguments<'_>) -> io::Result<()> {
    ignore_broken_pipe(writeln!(io::stderr().lock(), "{args}"))
}

/// Best-effort stderr write for fatal diagnostics before exiting non-zero, so writing to a
/// broken or unusable stderr never turns an error exit into a panic.
pub(crate) fn write_stderr_ignore_error(args: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{args}");
}

fn ignore_broken_pipe(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

#[derive(Default)]
enum OutputSink {
    #[default]
    Stdio,
    #[cfg(unix)]
    Interruptible(StreamWriter),
    #[cfg(test)]
    Custom {
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
    },
}

/// Unix runs keep blocking stream writes off the turn loop so cancellation
/// can interrupt the wait even when the reader stops draining output.
#[derive(Default)]
pub(crate) struct ExecOutput {
    sink: OutputSink,
    stdout_broken_pipe: bool,
    stderr_broken_pipe: bool,
    first_error: Option<io::Error>,
}

impl ExecOutput {
    #[cfg(test)]
    pub(crate) fn with_sinks(stdout: Box<dyn Write + Send>, stderr: Box<dyn Write + Send>) -> Self {
        Self {
            sink: OutputSink::Custom { stdout, stderr },
            stdout_broken_pipe: false,
            stderr_broken_pipe: false,
            first_error: None,
        }
    }

    pub(crate) fn handle_last_message(
        &mut self,
        last_agent_message: Option<&str>,
        path: &Path,
        file: BoundOutput,
    ) -> anyhow::Result<()> {
        let message = last_agent_message.unwrap_or_default();
        let result = match &mut self.sink {
            #[cfg(unix)]
            OutputSink::Interruptible(writer) => {
                writer.write(OutputWrite::LastMessage(file, message.to_owned()))
            }
            OutputSink::Stdio => file.write(message.as_bytes()),
            #[cfg(test)]
            OutputSink::Custom { .. } => file.write(message.as_bytes()),
        };
        result.with_context(|| format!("Failed to write last message file {path:?}"))?;
        if last_agent_message.is_none() {
            self.try_stderr(format_args!(
                "Warning: no last agent message; wrote empty content to {}",
                path.display()
            ))?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn enable_interrupts(
        &mut self,
    ) -> std::io::Result<std::sync::mpsc::Sender<WriteStatus>> {
        use std::sync::mpsc::channel;

        // A full pipe can stay blocked until process exit. Avoid Tokio's
        // blocking pool (which shutdown joins) and the global stdio locks.
        let stdout = std::io::stdout().as_fd().try_clone_to_owned()?;
        let stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
        let (writes, rx) = channel::<OutputWrite>();
        let (wake, status) = channel();
        let written = wake.clone();
        std::thread::Builder::new()
            .name("exec-output".to_string())
            .spawn(move || {
                for write in rx {
                    let result = match write {
                        OutputWrite::Stdout(line) => write_line(&stdout, line),
                        OutputWrite::Stderr(line) => write_line(&stderr, line),
                        // Keep the bound file's path checks and exact bytes, including
                        // for inherited descriptors such as shell process substitution.
                        OutputWrite::LastMessage(file, message) => file.write(message.as_bytes()),
                    };
                    if written.send(WriteStatus::Written(result)).is_err() {
                        break;
                    }
                }
            })?;
        self.sink = OutputSink::Interruptible(StreamWriter {
            writes,
            status,
            drain_budget: None,
            truncated: false,
        });
        Ok(wake)
    }

    pub(crate) fn stdout(&mut self, line: String) {
        if let Err(err) = self.write_stdout_cow(Cow::Owned(line)) {
            self.record_error(err);
        }
    }

    pub(crate) fn stderr(&mut self, args: std::fmt::Arguments<'_>) {
        if let Err(err) = self.try_stderr(args) {
            self.record_error(err);
        }
    }

    /// Writes one stdout line and reports a non-broken-pipe failure instead of panicking.
    pub(crate) fn try_stdout(&mut self, line: &str) -> io::Result<()> {
        self.write_stdout_cow(Cow::Borrowed(line))
    }

    fn write_stdout_cow(&mut self, line: Cow<'_, str>) -> io::Result<()> {
        if self.stdout_broken_pipe {
            return Ok(());
        }
        let result = match &mut self.sink {
            OutputSink::Stdio => writeln!(io::stdout().lock(), "{line}"),
            #[cfg(unix)]
            OutputSink::Interruptible(writer) => {
                writer.write(OutputWrite::Stdout(line.into_owned()))
            }
            #[cfg(test)]
            OutputSink::Custom { stdout, .. } => writeln!(stdout, "{line}"),
        };
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                self.stdout_broken_pipe = true;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Writes one stderr line and reports a non-broken-pipe failure instead of panicking.
    pub(crate) fn try_stderr(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
        if self.stderr_broken_pipe {
            return Ok(());
        }
        let result = match &mut self.sink {
            OutputSink::Stdio => writeln!(io::stderr().lock(), "{args}"),
            #[cfg(unix)]
            OutputSink::Interruptible(writer) => {
                writer.write(OutputWrite::Stderr(args.to_string()))
            }
            #[cfg(test)]
            OutputSink::Custom { stderr, .. } => writeln!(stderr, "{args}"),
        };
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                self.stderr_broken_pipe = true;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn record_error(&mut self, err: io::Error) {
        if self.first_error.is_none() {
            self.first_error = Some(err);
        }
    }

    pub(crate) fn take_error(&mut self) -> Option<io::Error> {
        self.first_error.take()
    }

    pub(crate) fn has_error(&self) -> bool {
        self.first_error.is_some()
    }

    pub(crate) fn truncated(&self) -> bool {
        #[cfg(unix)]
        {
            matches!(&self.sink, OutputSink::Interruptible(writer) if writer.truncated)
        }
        #[cfg(not(unix))]
        false
    }
}

#[cfg(unix)]
fn write_line(stream: &impl AsFd, mut line: String) -> std::io::Result<()> {
    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::event::poll;
    use rustix::io::retry_on_intr;
    use std::io::ErrorKind;

    // Duplicated descriptors share O_NONBLOCK with the caller. Wait for space
    // without changing that flag or replaying a partially written line.
    line.push('\n');
    let mut bytes = line.as_bytes();
    while !bytes.is_empty() {
        match retry_on_intr(|| rustix::io::write(stream, bytes)) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let mut fds = [PollFd::new(stream, PollFlags::OUT)];
                retry_on_intr(|| poll(&mut fds, /*timeout*/ None))?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

#[cfg(unix)]
enum OutputWrite {
    Stdout(String),
    Stderr(String),
    LastMessage(BoundOutput, String),
}

#[cfg(unix)]
pub(crate) enum WriteStatus {
    Written(std::io::Result<()>),
    Interrupted,
}

#[cfg(unix)]
struct StreamWriter {
    writes: std::sync::mpsc::Sender<OutputWrite>,
    status: std::sync::mpsc::Receiver<WriteStatus>,
    drain_budget: Option<std::time::Duration>,
    truncated: bool,
}

#[cfg(unix)]
impl StreamWriter {
    fn write(&mut self, write: OutputWrite) -> std::io::Result<()> {
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::Duration;
        use std::time::Instant;

        if self.truncated {
            return Ok(());
        }
        // Wait for each write before accepting more output. A signal can
        // release this wait even when the reader never drains the pipe.
        if self.writes.send(write).is_err() {
            panic!("exec output writer exited");
        }
        loop {
            let status = if let Some(budget) = &mut self.drain_budget {
                let start = Instant::now();
                let status = self.status.recv_timeout(*budget);
                *budget = budget.saturating_sub(start.elapsed());
                status
            } else {
                self.status
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected)
            };
            match status {
                // A cancelling reader may close the pipe during the drain.
                // Let the turn interrupt run even when that write fails.
                Ok(WriteStatus::Written(Err(_))) if self.drain_budget.is_some() => {
                    self.truncated = true;
                    return Ok(());
                }
                Ok(WriteStatus::Written(result)) => return result,
                // Keep delivering final events to a live reader. Bound the
                // total time spent waiting for output across all of them.
                Ok(WriteStatus::Interrupted) => {
                    self.drain_budget = Some(Duration::from_millis(100))
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.truncated = true;
                    return Ok(());
                }
                Err(RecvTimeoutError::Disconnected) => panic!("exec output writer exited"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    struct FailingWriter {
        kind: io::ErrorKind,
        writes: Arc<AtomicUsize>,
    }

    impl FailingWriter {
        fn boxed(kind: io::ErrorKind) -> (Box<dyn Write + Send>, Arc<AtomicUsize>) {
            let writes = Arc::new(AtomicUsize::new(0));
            (
                Box::new(Self {
                    kind,
                    writes: Arc::clone(&writes),
                }),
                writes,
            )
        }
    }

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(self.kind, "synthetic write failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn broken_pipe_on_stdout_and_stderr_is_normalized_and_latched() {
        let (stdout, stdout_writes) = FailingWriter::boxed(io::ErrorKind::BrokenPipe);
        let (stderr, stderr_writes) = FailingWriter::boxed(io::ErrorKind::BrokenPipe);
        let mut output = ExecOutput::with_sinks(stdout, stderr);

        output.stdout("first".to_string());
        output.stdout("second".to_string());
        output.try_stdout("third").expect("broken pipe is ok");
        output.stderr(format_args!("err1"));
        output.stderr(format_args!("err2"));
        output
            .try_stderr(format_args!("err3"))
            .expect("broken pipe is ok");

        assert!(!output.has_error());
        assert!(output.take_error().is_none());
        assert_eq!(stdout_writes.load(Ordering::SeqCst), 1);
        assert_eq!(stderr_writes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn non_broken_pipe_errors_are_recorded_without_panicking() {
        let (stdout, _) = FailingWriter::boxed(io::ErrorKind::PermissionDenied);
        let (stderr, _) = FailingWriter::boxed(io::ErrorKind::WriteZero);
        let mut output = ExecOutput::with_sinks(stdout, stderr);

        output.stdout("line".to_string());
        output.stderr(format_args!("err"));

        assert!(output.has_error());
        let recorded = output.take_error().expect("first error recorded");
        assert_eq!(recorded.kind(), io::ErrorKind::PermissionDenied);
        assert!(!output.has_error());

        let direct = output
            .try_stderr(format_args!("still fails"))
            .expect_err("non-broken-pipe error must propagate");
        assert_eq!(direct.kind(), io::ErrorKind::WriteZero);
    }
}
