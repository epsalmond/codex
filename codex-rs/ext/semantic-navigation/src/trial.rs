//! Private per-root assignment for the operator-enabled navigation experiment.

use std::fs;
use std::fs::DirBuilder;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use codex_extension_api::ExtensionFuture;
use codex_extension_api::LocalNavigationTrialCandidate;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_lsp_protocol::MAX_REQUEST_BYTES;
use codex_lsp_protocol::PROTOCOL_VERSION;
use codex_lsp_protocol::WorkspaceEligibilityKind;
use codex_lsp_protocol::WorkspaceEligibilityRequest;
use codex_lsp_protocol::WorkspaceEligibilityResponse;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;

use crate::activity::TrialActivity;
use crate::unix::secure_connect;

pub(crate) const TRIAL_VERSION: u32 = 1;
const MAX_RECEIPT_BYTES: u64 = 512;
const PROBE_TIMEOUT: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Arm {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Assignment {
    version: u32,
    arm: Arm,
    assigned_unix_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ThreadHasEnvironment(pub(crate) bool);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TrialDisposition {
    Enrolled(Assignment),
    Ineligible,
    Unreadable,
}

impl TrialDisposition {
    pub(crate) fn allows_tool(&self) -> bool {
        matches!(self, Self::Enrolled(Assignment { arm: Arm::On, .. }))
    }
}

pub(crate) struct Trial<C> {
    socket: PathBuf,
    home: fn(&C) -> &Path,
}

impl<C> Trial<C> {
    pub(crate) fn new(socket: PathBuf, home: fn(&C) -> &Path) -> Self {
        Self { socket, home }
    }
}

impl<C: Sync> ThreadLifecycleContributor<C> for Trial<C> {
    fn on_thread_start<'a>(&'a self, input: ThreadStartInput<'a, C>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input
                .thread_store
                .insert(ThreadHasEnvironment(!input.environments.is_empty()));
            let Ok(root) = SessionId::from_string(input.session_store.level_id()) else {
                return;
            };
            let home = (self.home)(input.config).to_path_buf();
            let candidate = input.thread_store.get::<LocalNavigationTrialCandidate>();
            let cwd = match candidate.as_deref() {
                Some(LocalNavigationTrialCandidate::LocalWorkspace(cwd)) => Some(cwd.as_path()),
                _ => None,
            };
            match self.disposition(home.clone(), root, cwd).await {
                Ok(Some(disposition @ TrialDisposition::Enrolled(_))) => {
                    input.thread_store.insert(disposition);
                    if let Ok(thread) = ThreadId::from_string(input.thread_store.level_id()) {
                        input
                            .thread_store
                            .insert(TrialActivity::new(home, root, thread));
                    }
                }
                Ok(Some(disposition)) => {
                    input.thread_store.insert(disposition);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        error_kind = ?error.kind(),
                        "could not bind the semantic navigation trial to its private assignment"
                    );
                    input.thread_store.insert(TrialDisposition::Unreadable);
                }
            }
        })
    }
}

impl<C> Trial<C> {
    async fn disposition(
        &self,
        home: PathBuf,
        root: SessionId,
        cwd: Option<&Path>,
    ) -> io::Result<Option<TrialDisposition>> {
        let read_home = home.clone();
        if let Some(existing) =
            tokio::task::spawn_blocking(move || read_assignment(&read_home, root)).await??
        {
            return Ok(Some(TrialDisposition::Enrolled(existing)));
        }
        let Some(cwd) = cwd else {
            return Ok(None);
        };
        if !tokio::time::timeout(PROBE_TIMEOUT, probe_workspace(&self.socket, cwd))
            .await
            .unwrap_or(false)
        {
            return Ok(Some(TrialDisposition::Ineligible));
        }
        tokio::task::spawn_blocking(move || create_assignment(&home, root))
            .await?
            .map(|assignment| Some(TrialDisposition::Enrolled(assignment)))
    }
}

async fn probe_workspace(socket: &Path, cwd: &Path) -> bool {
    let Ok(cwd) = tokio::fs::canonicalize(cwd).await else {
        return false;
    };
    let Ok(mut stream) = secure_connect(socket).await else {
        return false;
    };
    let request = WorkspaceEligibilityRequest {
        version: PROTOCOL_VERSION,
        kind: WorkspaceEligibilityKind::WorkspaceEligibility,
        cwd,
    };
    let Ok(bytes) = serde_json::to_vec(&request) else {
        return false;
    };
    if codex_lsp_protocol::write_frame(&mut stream, &bytes, MAX_REQUEST_BYTES)
        .await
        .is_err()
    {
        return false;
    }
    let Ok(bytes) = codex_lsp_protocol::read_frame(&mut stream, MAX_RECEIPT_BYTES as usize).await
    else {
        return false;
    };
    serde_json::from_slice::<WorkspaceEligibilityResponse>(&bytes)
        .is_ok_and(|response| response.version == PROTOCOL_VERSION && response.eligible)
}

pub(crate) fn private_receipt_dir(
    home: &Path,
    names: &[&str],
    create: bool,
) -> io::Result<PathBuf> {
    let mut dir = home.to_path_buf();
    for name in ["semantic-navigation-trials", "v1"]
        .into_iter()
        .chain(names.iter().copied())
    {
        dir.push(name);
        if create {
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => fs::File::open(
                    dir.parent()
                        .ok_or_else(|| io::Error::other("missing trial directory parent"))?,
                )?
                .sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe trial directory",
            ));
        }
    }
    Ok(dir)
}

fn read_assignment(home: &Path, root: SessionId) -> io::Result<Option<Assignment>> {
    let result = private_receipt_dir(home, &["roots"], /*create*/ false)
        .and_then(|dir| read_receipt(&dir.join(format!("{root}.json"))));
    match result {
        Ok(assignment) => Ok(Some(assignment)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_receipt(path: &Path) -> io::Result<Assignment> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o777 != 0o600
        || meta.len() > MAX_RECEIPT_BYTES
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe trial assignment",
        ));
    }
    let assignment: Assignment = serde_json::from_reader(file.take(MAX_RECEIPT_BYTES + 1))?;
    if assignment.version != TRIAL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported trial assignment",
        ));
    }
    Ok(assignment)
}

fn create_assignment(home: &Path, root: SessionId) -> io::Result<Assignment> {
    let dir = private_receipt_dir(home, &["roots"], /*create*/ true)?;
    let path = dir.join(format!("{root}.json"));
    let assigned_unix_ms = u64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis(),
    )
    .map_err(io::Error::other)?;
    let assignment = Assignment {
        version: TRIAL_VERSION,
        arm: if rand::random::<bool>() {
            Arm::On
        } else {
            Arm::Off
        },
        assigned_unix_ms,
    };
    match write_private_receipt(&dir, &path, &assignment) {
        Ok(()) => Ok(assignment),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_receipt(&path),
        Err(error) => Err(error),
    }
}

pub(crate) fn write_private_receipt(
    dir: &Path,
    path: &Path,
    record: &impl Serialize,
) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temporary, record)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
#[path = "trial_tests.rs"]
mod tests;
