use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use clap::Parser;
use codex_install_context::InstallContext;

const RESOURCE: &str = "shake-estimate/estimate.py";

#[derive(Debug, Parser)]
#[command(bin_name = "codex-shake estimate")]
pub(crate) struct EstimateCli {
    /// Relative event window, for example 7d or 12h.
    #[arg(long, default_value = "7d")]
    since: String,

    /// Codex profile home. Repeat to combine profiles. Defaults to CODEX_HOME or ~/.codex.
    #[arg(long, value_name = "DIRECTORY")]
    codex_home: Vec<PathBuf>,

    /// Print a share-safe JSON aggregate.
    #[arg(long)]
    json: bool,
}

impl EstimateCli {
    pub(crate) fn run(self) -> anyhow::Result<()> {
        let script = InstallContext::current()
            .bundled_resource(RESOURCE)
            .context("this Codex Shake build does not include the offline estimator")?;
        let python = python_program().context("estimate requires Python 3.11 or newer on PATH")?;
        let mut command = Command::new(python);
        command
            .args(["-I", "-S", "-B"])
            .arg(script.as_path())
            .arg(format!("--since={}", self.since))
            .stdin(Stdio::null());
        for home in self.codex_home {
            let mut value = std::ffi::OsString::from("--codex-home=");
            value.push(home);
            command.arg(value);
        }
        if self.json {
            command.arg("--json");
        }
        let status = command
            .status()
            .context("could not run Python for estimate")?;
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        Ok(())
    }
}

fn python_program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| {
            directory.join(if cfg!(windows) {
                "python.exe"
            } else {
                "python3"
            })
        })
        .find(|program| {
            program.metadata().is_ok_and(|metadata| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                metadata.is_file()
            })
        })
}
