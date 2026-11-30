//! Immutable operator registry. See `.codex/design/nas-lsp-broker.md`.

use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::{self};
use std::io::Read;
use std::io::{self};
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct WorkspaceConfig {
    pub id: String,
    pub root: PathBuf,
    pub language: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub source_extensions: Vec<String>,
    pub exclude_dirs: Vec<String>,
    pub readiness: Readiness,
    pub typescript_tsserver: Option<PathBuf>,
    pub rustc: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Readiness {
    PyreflyLazyBlocking,
    TypeScriptProject,
    RustAnalyzerProject,
}
impl Readiness {
    fn name(self) -> &'static str {
        match self {
            Self::PyreflyLazyBlocking => "pyrefly_lazy_blocking",
            Self::TypeScriptProject => "typescript_project",
            Self::RustAnalyzerProject => "rust_analyzer_project",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BrokerConfig {
    pub socket_path: PathBuf,
    pub workspaces: Vec<Arc<WorkspaceConfig>>,
    pub indexed_workspaces: Vec<crate::index::IndexConfig>,
    pub limits: PoolLimits,
}

#[derive(Clone, Debug)]
pub struct PoolLimits {
    pub max_workers: usize,
    pub max_queue_per_worker: usize,
    pub max_queries: usize,
    pub max_connections: usize,
    pub idle_ttl: Duration,
    pub memory_max_bytes: u64,
    pub pids_max: u64,
}

impl Default for PoolLimits {
    fn default() -> Self {
        Self {
            max_workers: 2,
            max_queue_per_worker: 4,
            max_queries: 8,
            max_connections: 32,
            idle_ttl: Duration::from_secs(60),
            memory_max_bytes: 1024 * 1024 * 1024,
            pids_max: 64,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    socket_path: PathBuf,
    #[serde(default)]
    limits: LimitsWire,
    #[serde(default)]
    workspaces: Vec<WorkspaceWire>,
    #[serde(default)]
    indexed_workspaces: Vec<crate::index::IndexConfig>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LimitsWire {
    max_workers: usize,
    max_queue_per_worker: usize,
    max_queries: usize,
    max_connections: usize,
    idle_ttl_secs: u64,
    memory_max_bytes: u64,
    pids_max: u64,
}
impl Default for LimitsWire {
    fn default() -> Self {
        let l = PoolLimits::default();
        Self {
            max_workers: l.max_workers,
            max_queue_per_worker: l.max_queue_per_worker,
            max_queries: l.max_queries,
            max_connections: l.max_connections,
            idle_ttl_secs: l.idle_ttl.as_secs(),
            memory_max_bytes: l.memory_max_bytes,
            pids_max: l.pids_max,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceWire {
    id: String,
    root: PathBuf,
    language: String,
    executable: PathBuf,
    args: Vec<String>,
    #[serde(default)]
    source_extensions: Option<Vec<String>>,
    #[serde(default = "default_excludes")]
    exclude_dirs: Vec<String>,
    readiness: String,
    #[serde(default)]
    typescript_tsserver: Option<PathBuf>,
    #[serde(default)]
    rustc: Option<PathBuf>,
}
pub(crate) fn extensions(language: &str) -> &[&str] {
    match language {
        "python" => &["py", "pyi"],
        "typescript" => &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"],
        "rust" => &["rs"],
        "swift" => &["swift"],
        _ => &[],
    }
}
fn default_excludes() -> Vec<String> {
    [".git", "target", "node_modules", ".venv"]
        .map(String::from)
        .to_vec()
}
fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// Only direct children of the sandbox-masked daemon directory are endpoints/configs.
pub fn validate_reserved_path(path: &Path) -> io::Result<()> {
    let directory = codex_uds::shared_daemon_socket_directory()?;
    if !path.is_absolute()
        || path.parent() != Some(directory.as_path())
        || !matches!(path.file_name(), Some(name) if !name.is_empty())
        || path
            .components()
            .any(|p| matches!(p, Component::ParentDir | Component::CurDir))
    {
        return Err(invalid("path must be inside reserved daemon directory"));
    }
    Ok(())
}

impl BrokerConfig {
    pub fn load(path: &Path) -> io::Result<Self> {
        validate_reserved_path(path)?;
        codex_uds::prepare_shared_daemon_socket_directory()?;
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        validate_registry_file(&file)?;
        let mut bytes = Vec::new();
        file.by_ref().take(65_537).read_to_end(&mut bytes)?;
        if bytes.len() > 65_536 {
            return Err(invalid("registry too large"));
        }
        let registry: Registry = toml::from_str(
            std::str::from_utf8(&bytes).map_err(|_| invalid("registry is not UTF-8"))?,
        )
        .map_err(|_| invalid("invalid registry schema"))?;
        let l = registry.limits;
        let workspaces = registry
            .workspaces
            .into_iter()
            .map(|w| {
                let readiness = match w.readiness.as_str() {
                    "pyrefly_lazy_blocking" => Readiness::PyreflyLazyBlocking,
                    "typescript_project" => Readiness::TypeScriptProject,
                    "rust_analyzer_project" => Readiness::RustAnalyzerProject,
                    _ => return Err(invalid("unsupported readiness")),
                };
                let source_extensions = w.source_extensions.unwrap_or_else(|| {
                    extensions(&w.language)
                        .iter()
                        .map(|ext| (*ext).to_owned())
                        .collect()
                });
                Ok(Arc::new(WorkspaceConfig {
                    id: w.id,
                    root: w.root,
                    language: w.language,
                    executable: w.executable,
                    args: w.args,
                    source_extensions,
                    exclude_dirs: w.exclude_dirs,
                    readiness,
                    typescript_tsserver: w.typescript_tsserver,
                    rustc: w.rustc,
                }))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let config = Self {
            socket_path: registry.socket_path,
            workspaces,
            indexed_workspaces: registry.indexed_workspaces,
            limits: PoolLimits {
                max_workers: l.max_workers,
                max_queue_per_worker: l.max_queue_per_worker,
                max_queries: l.max_queries,
                max_connections: l.max_connections,
                idle_ttl: Duration::from_secs(l.idle_ttl_secs),
                memory_max_bytes: l.memory_max_bytes,
                pids_max: l.pids_max,
            },
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> io::Result<()> {
        validate_reserved_path(&self.socket_path)?;
        if cfg!(target_os = "macos")
            && (!self.workspaces.is_empty()
                || self
                    .indexed_workspaces
                    .iter()
                    .any(|workspace| workspace.language != "swift"))
        {
            return Err(invalid("macOS supports only managed Swift workspaces"));
        }
        let l = &self.limits;
        if !(1..=32).contains(&l.max_workers)
            || l.max_queue_per_worker > 64
            || !(1..=256).contains(&l.max_queries)
            || !(1..=32).contains(&l.max_connections)
            || l.idle_ttl.is_zero()
            || l.idle_ttl > Duration::from_secs(86400)
            || l.memory_max_bytes == 0
            || l.pids_max == 0
        {
            return Err(invalid("invalid pool limits"));
        }
        if !(1..=128).contains(&(self.workspaces.len() + self.indexed_workspaces.len())) {
            return Err(invalid("invalid workspace count"));
        }
        let mut ids = HashSet::new();
        for (index, w) in self.workspaces.iter().enumerate() {
            if w.id.is_empty() || w.id.len() > 128 || !ids.insert(&w.id) {
                return Err(invalid("invalid workspace id"));
            }
            if !w.root.is_absolute() || fs::canonicalize(&w.root)? != w.root || !w.root.is_dir() {
                return Err(invalid("root must be canonical directory"));
            }
            if self.workspaces[..index]
                .iter()
                .any(|other| w.root.starts_with(&other.root) || other.root.starts_with(&w.root))
            {
                return Err(invalid("overlapping workspace roots"));
            }
            let profile_valid = match (w.language.as_str(), w.readiness) {
                ("python", Readiness::PyreflyLazyBlocking) => {
                    w.args == ["lsp", "--indexing-mode", "lazy-blocking", "--threads", "1"]
                        && w.typescript_tsserver.is_none()
                        && w.rustc.is_none()
                }
                ("typescript", Readiness::TypeScriptProject) => {
                    if w.args.len() != 2 || w.args[1] != "--stdio" || w.rustc.is_some() {
                        false
                    } else if let Some(tsserver) = &w.typescript_tsserver {
                        validate_runtime_path(Path::new(&w.args[0]), false)?;
                        validate_runtime_path(tsserver, false)?;
                        !Path::new(&w.args[0]).starts_with(&w.root)
                            && !tsserver.starts_with(&w.root)
                            && tsserver
                                .file_name()
                                .is_some_and(|name| name == "tsserver.js")
                    } else {
                        false
                    }
                }
                ("rust", Readiness::RustAnalyzerProject) => {
                    if let Some(rustc) = &w.rustc {
                        validate_runtime_path(rustc, true)?;
                        w.args.is_empty()
                            && w.typescript_tsserver.is_none()
                            && !rustc.starts_with(&w.root)
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !profile_valid {
                return Err(invalid("unsupported language or server arguments"));
            }
            // A missing registered binary is an explicit query-time availability result.
            validate_runtime_path(&w.executable, true)?;
            if w.language != "python" && w.executable.starts_with(&w.root) {
                return Err(invalid("language runtime must be outside workspace"));
            }
            if w.source_extensions.is_empty()
                || w.source_extensions
                    .iter()
                    .any(|s| !extensions(&w.language).contains(&s.as_str()))
                || w.exclude_dirs.len() > 64
                || w.exclude_dirs.iter().any(|s| {
                    s.is_empty() || s == ".." || s == "." || s.contains('/') || s.len() > 128
                })
            {
                return Err(invalid("invalid source policy"));
            }
        }
        for (index, workspace) in self.indexed_workspaces.iter().enumerate() {
            workspace.validate()?;
            if workspace.language == "rust" {
                let project = workspace.checkout.join(&workspace.project);
                if self.workspaces.iter().any(|live| {
                    live.language == "rust"
                        && (live.root.starts_with(&project) || project.starts_with(&live.root))
                }) {
                    return Err(invalid("overlapping live and managed Rust workspace roots"));
                }
            }
            if !ids.insert(&workspace.id)
                || self.indexed_workspaces[..index].iter().any(|other| {
                    workspace.database.is_some() && other.database == workspace.database
                        || workspace
                            .prepared
                            .as_ref()
                            .zip(other.prepared.as_ref())
                            .is_some_and(|(left, right)| left.catalog == right.catalog)
                        || (other.checkout == workspace.checkout
                            && other.project == workspace.project
                            && other.language == workspace.language)
                })
            {
                return Err(invalid("duplicate index registration"));
            }
        }
        Ok(())
    }
}
fn validate_runtime_path(path: &Path, executable: bool) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(invalid("runtime path must be absolute without traversal"));
    }
    match fs::metadata(path) {
        Ok(meta)
            if !meta.is_file()
                || (executable && meta.mode() & 0o111 == 0)
                || fs::canonicalize(path)? != path =>
        {
            Err(invalid("runtime path must be canonical regular file"))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
fn validate_registry_file(file: &File) -> io::Result<()> {
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "registry must be owner-owned regular file without group/other write",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RootIdentity {
    device: u64,
    inode: u64,
}
impl RootIdentity {
    pub(crate) fn read(root: &Path) -> io::Result<Self> {
        let m = fs::symlink_metadata(root)?;
        if !m.is_dir() || fs::canonicalize(root)? != root {
            return Err(invalid("root identity changed"));
        }
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
        })
    }
}
impl WorkspaceConfig {
    #[expect(
        clippy::expect_used,
        reason = "Validated registry paths and strings have infallible JSON serialization"
    )]
    pub(crate) fn key(&self, identity: &RootIdentity) -> String {
        let mut hash = Sha256::new();
        // Length-delimited JSON prevents argument/policy concatenation collisions.
        hash.update(
            serde_json::to_vec(&(
                &self.root,
                identity.device,
                identity.inode,
                &self.language,
                &self.executable,
                &self.args,
                &self.source_extensions,
                &self.exclude_dirs,
                self.readiness.name(),
                &self.typescript_tsserver,
                &self.rustc,
            ))
            .expect("configuration serializes"),
        );
        format!("{:x}", hash.finalize())
    }

    pub(crate) fn resolve_source(&self, path: &str) -> io::Result<PathBuf> {
        let relative = Path::new(path);
        if path.is_empty()
            || path.len() > 1024
            || relative.is_absolute()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(invalid("invalid source path"));
        }
        let canonical = fs::canonicalize(self.root.join(relative))?;
        if !canonical.starts_with(&self.root)
            || !canonical.is_file()
            || !canonical
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| self.source_extensions.iter().any(|s| s == ext))
        {
            return Err(invalid("source outside registered policy"));
        }
        // Symlinked files are unsupported even when their destination is local.
        let mut current = self.root.clone();
        for part in relative.components() {
            current.push(part);
            if fs::symlink_metadata(&current)?.file_type().is_symlink() {
                return Err(invalid("symlink source"));
            }
        }
        Ok(canonical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;
    #[test]
    fn registry_fd_rejects_nonregular_or_writable_files() {
        let dir = tempfile::tempdir().expect("temp");
        let path = dir.path().join("registry");
        fs::write(&path, b"registry").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
        assert!(validate_registry_file(&File::open(&path).expect("open")).is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o620)).expect("mode");
        assert!(validate_registry_file(&File::open(&path).expect("open")).is_err());
        assert!(validate_registry_file(&File::open(dir.path()).expect("open directory")).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn registry_schema_load_is_private_immutable_and_rejects_unknown_fields() {
        let directory = codex_uds::prepare_shared_daemon_socket_directory().expect("directory");
        let root = tempfile::tempdir().expect("root");
        let mut registry = tempfile::NamedTempFile::new_in(&directory).expect("registry");
        let executable = fs::canonicalize("/bin/true").expect("executable");
        let text = format!(
            r#"socket_path = "{}/registry-schema-test.sock"
[[workspaces]]
id = "schema"
root = "{}"
language = "python"
executable = "{}"
args = ["lsp", "--indexing-mode", "lazy-blocking", "--threads", "1"]
readiness = "pyrefly_lazy_blocking"
"#,
            directory.display(),
            root.path().display(),
            executable.display()
        );
        use std::io::Write;
        registry.write_all(text.as_bytes()).expect("write registry");
        let config = BrokerConfig::load(registry.path()).expect("parse schema");
        assert_eq!(config.workspaces[0].source_extensions, vec!["py", "pyi"]);
        fs::write(registry.path(), "unexpected = true\n".to_owned() + &text)
            .expect("invalid schema");
        assert!(BrokerConfig::load(registry.path()).is_err());
        assert_eq!(
            config.workspaces[0].id, "schema",
            "already loaded config is immutable"
        );
        fs::write(registry.path(), &text).expect("restore registry");
        fs::set_permissions(registry.path(), fs::Permissions::from_mode(0o620))
            .expect("unsafe mode");
        assert!(BrokerConfig::load(registry.path()).is_err());
    }

    #[test]
    fn source_policy_rejects_absolute_traversal_and_symlink() {
        let root = tempfile::tempdir().expect("root");
        let root_path = root.path().canonicalize().expect("canonical root");
        fs::write(root_path.join("a.py"), "value=1").expect("source");
        symlink(root_path.join("a.py"), root_path.join("alias.py")).expect("symlink");
        let workspace = WorkspaceConfig {
            id: "one".into(),
            root: root_path,
            language: "python".into(),
            executable: PathBuf::from("/unused"),
            args: Vec::new(),
            source_extensions: vec!["py".into()],
            exclude_dirs: Vec::new(),
            readiness: Readiness::PyreflyLazyBlocking,
            typescript_tsserver: None,
            rustc: None,
        };
        assert!(workspace.resolve_source("a.py").is_ok());
        for path in ["/etc/passwd", "../a.py", "alias.py", "a.txt", ""] {
            assert!(workspace.resolve_source(path).is_err(), "{path}");
        }
    }
    #[test]
    fn workspace_key_includes_root_identity_and_argument_boundaries() {
        let root = tempfile::tempdir().expect("root");
        let root_path = root.path().canonicalize().expect("canonical root");
        let workspace = WorkspaceConfig {
            id: "one".into(),
            root: root_path,
            language: "python".into(),
            executable: PathBuf::from("/unused"),
            args: vec!["ab".into(), "c".into()],
            source_extensions: vec!["py".into()],
            exclude_dirs: Vec::new(),
            readiness: Readiness::PyreflyLazyBlocking,
            typescript_tsserver: None,
            rustc: None,
        };
        let identity = RootIdentity::read(&workspace.root).expect("identity");
        let mut changed = workspace.clone();
        changed.args = vec!["a".into(), "bc".into()];
        assert_ne!(workspace.key(&identity), changed.key(&identity));
        assert_ne!(
            workspace.key(&identity),
            workspace.key(&RootIdentity {
                device: identity.device,
                inode: identity.inode + 1
            })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn language_profiles_require_fixed_runtime_fields_and_distinct_keys() {
        let root = tempfile::tempdir().expect("root");
        let runtime = tempfile::tempdir().expect("runtime");
        let cli = runtime.path().join("cli.mjs");
        let tsserver = runtime.path().join("tsserver.js");
        fs::write(&cli, "// pinned operator runtime").expect("cli");
        fs::write(&tsserver, "// pinned operator runtime").expect("tsserver");
        let executable = fs::canonicalize("/bin/true").expect("executable");
        let mut workspace = WorkspaceConfig {
            id: "language".into(),
            root: root.path().to_owned(),
            language: "typescript".into(),
            executable: executable.clone(),
            args: vec![cli.to_string_lossy().into_owned(), "--stdio".into()],
            source_extensions: vec!["ts".into(), "tsx".into(), "js".into()],
            exclude_dirs: vec!["node_modules".into()],
            readiness: Readiness::TypeScriptProject,
            typescript_tsserver: Some(tsserver),
            rustc: None,
        };
        let validate = |workspace: &WorkspaceConfig| {
            BrokerConfig {
                socket_path: codex_uds::shared_daemon_socket_directory()
                    .expect("daemon")
                    .join("language-profile.sock"),
                workspaces: vec![Arc::new(workspace.clone())],
                indexed_workspaces: Vec::new(),
                limits: PoolLimits::default(),
            }
            .validate()
        };
        assert!(validate(&workspace).is_ok());
        workspace.typescript_tsserver = None;
        assert!(validate(&workspace).is_err());
        workspace.language = "rust".into();
        workspace.args.clear();
        workspace.source_extensions = vec!["rs".into()];
        workspace.readiness = Readiness::RustAnalyzerProject;
        assert!(validate(&workspace).is_err(), "Rust requires fixed rustc");
        workspace.rustc = Some(executable);
        assert!(validate(&workspace).is_ok());
        let identity = RootIdentity::read(root.path()).expect("identity");
        let key = workspace.key(&identity);
        workspace.rustc = Some(PathBuf::from("/missing/different/rustc"));
        assert_ne!(key, workspace.key(&identity));
        workspace.readiness = Readiness::PyreflyLazyBlocking;
        assert!(
            validate(&workspace).is_err(),
            "readiness cannot cross languages"
        );
    }
}
