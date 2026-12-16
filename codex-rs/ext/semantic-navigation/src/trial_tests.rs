#![allow(clippy::unwrap_used, reason = "test fixtures must be valid")]

use std::os::unix::fs::PermissionsExt;

use super::*;

#[test]
fn first_assignment_wins_for_concurrent_children_and_resume() {
    let home = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    assert_eq!(read_assignment(home.path(), root).unwrap(), None);
    let (first, second) = std::thread::scope(|scope| {
        let a = scope.spawn(|| create_assignment(home.path(), root).unwrap());
        let b = scope.spawn(|| create_assignment(home.path(), root).unwrap());
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(first, second);
    assert_eq!(read_assignment(home.path(), root).unwrap(), Some(first));
    assert_eq!(
        read_assignment(home.path(), SessionId::new()).unwrap(),
        None
    );
    let path = private_receipt_dir(home.path(), &["roots"], /*create*/ false)
        .unwrap()
        .join(format!("{root}.json"));
    assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o600);
}

#[test]
fn only_treatment_receipt_enables_the_catalog() {
    for (arm, available) in [(Arm::On, true), (Arm::Off, false)] {
        assert_eq!(
            TrialDisposition::Enrolled(Assignment {
                version: TRIAL_VERSION,
                arm,
                assigned_unix_ms: 1,
            })
            .allows_tool(),
            available
        );
    }
    assert!(!TrialDisposition::Ineligible.allows_tool());
    assert!(!TrialDisposition::Unreadable.allows_tool());
}

#[test]
fn refuses_an_unsafe_receipt_instead_of_resampling() {
    let home = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    create_assignment(home.path(), root).unwrap();
    let path = private_receipt_dir(home.path(), &["roots"], /*create*/ false)
        .unwrap()
        .join(format!("{root}.json"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        read_assignment(home.path(), root).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        create_assignment(home.path(), root).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[tokio::test]
async fn ineligible_trial_candidate_suppresses_tool_without_writing_receipt() {
    use codex_extension_api::ExtensionData;
    use codex_protocol::protocol::EnvironmentConfigState;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::TurnEnvironmentRequest;
    use codex_protocol::protocol::TurnEnvironmentSelection;
    use codex_utils_path_uri::PathUri;
    use tokio::net::UnixListener;

    let directory = codex_uds::prepare_shared_daemon_socket_directory().unwrap();
    let socket_guard = tempfile::Builder::new()
        .prefix("trial-ineligible-")
        .tempfile_in(directory)
        .unwrap()
        .into_temp_path();
    let socket_path = socket_guard.to_path_buf();
    fs::remove_file(&socket_path).unwrap();
    let listener = UnixListener::bind(&socket_path).unwrap();
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let bytes = codex_lsp_protocol::read_frame(&mut stream, MAX_REQUEST_BYTES)
            .await
            .unwrap();
        let request: WorkspaceEligibilityRequest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.version, PROTOCOL_VERSION);
        let response = serde_json::to_vec(&WorkspaceEligibilityResponse {
            version: PROTOCOL_VERSION,
            eligible: false,
        })
        .unwrap();
        codex_lsp_protocol::write_frame(&mut stream, &response, MAX_RECEIPT_BYTES as usize)
            .await
            .unwrap();
    });

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    let thread = ThreadId::new();
    let session_store = ExtensionData::new(root.to_string());
    let thread_store = ExtensionData::new(thread.to_string());
    thread_store.insert(LocalNavigationTrialCandidate::LocalWorkspace(
        workspace.path().to_path_buf(),
    ));
    let home_path = home.path().to_path_buf();
    let environments = vec![TurnEnvironmentSelection::new(
        TurnEnvironmentRequest {
            environment_id: "local".to_owned(),
            cwd: PathUri::from_host_native_path(workspace.path()).unwrap(),
            workspace_roots: Vec::new(),
            config: EnvironmentConfigState::FromThread,
        },
        &[],
    )];
    let trial = Trial::new(socket_path, |path: &PathBuf| path.as_path());
    trial
        .on_thread_start(ThreadStartInput {
            config: &home_path,
            session_source: &SessionSource::Cli,
            persistent_thread_state_available: true,
            environments: &environments,
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store: &thread_store,
        })
        .await;
    server.await.unwrap();

    assert_eq!(
        thread_store.get::<TrialDisposition>().as_deref().copied(),
        Some(TrialDisposition::Ineligible)
    );
    assert!(thread_store.get::<TrialActivity>().is_none());
    assert_eq!(
        thread_store
            .get::<ThreadHasEnvironment>()
            .as_deref()
            .copied(),
        Some(ThreadHasEnvironment(true))
    );
    assert!(!home.path().join("semantic-navigation-trials").exists());
}

#[tokio::test]
async fn non_trial_session_leaves_disposition_absent_and_records_environment_presence() {
    use codex_extension_api::ExtensionData;
    use codex_protocol::protocol::SessionSource;

    let home = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    let thread = ThreadId::new();
    let session_store = ExtensionData::new(root.to_string());
    let thread_store = ExtensionData::new(thread.to_string());
    let home_path = home.path().to_path_buf();
    let trial = Trial::new(PathBuf::from("/unused"), |path: &PathBuf| path.as_path());
    trial
        .on_thread_start(ThreadStartInput {
            config: &home_path,
            session_source: &SessionSource::Exec,
            persistent_thread_state_available: false,
            environments: &[],
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store: &thread_store,
        })
        .await;

    assert!(thread_store.get::<TrialDisposition>().is_none());
    assert!(thread_store.get::<TrialActivity>().is_none());
    assert_eq!(
        thread_store
            .get::<ThreadHasEnvironment>()
            .as_deref()
            .copied(),
        Some(ThreadHasEnvironment(false))
    );
    assert!(!home.path().join("semantic-navigation-trials").exists());
}

#[tokio::test]
async fn eligible_trial_candidate_writes_receipt_and_attaches_activity() {
    use codex_extension_api::ExtensionData;
    use codex_protocol::protocol::EnvironmentConfigState;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::TurnEnvironmentRequest;
    use codex_protocol::protocol::TurnEnvironmentSelection;
    use codex_utils_path_uri::PathUri;
    use tokio::net::UnixListener;

    let directory = codex_uds::prepare_shared_daemon_socket_directory().unwrap();
    let socket_guard = tempfile::Builder::new()
        .prefix("trial-eligible-")
        .tempfile_in(directory)
        .unwrap()
        .into_temp_path();
    let socket_path = socket_guard.to_path_buf();
    fs::remove_file(&socket_path).unwrap();
    let listener = UnixListener::bind(&socket_path).unwrap();
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let bytes = codex_lsp_protocol::read_frame(&mut stream, MAX_REQUEST_BYTES)
            .await
            .unwrap();
        let request: WorkspaceEligibilityRequest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.version, PROTOCOL_VERSION);
        let response = serde_json::to_vec(&WorkspaceEligibilityResponse {
            version: PROTOCOL_VERSION,
            eligible: true,
        })
        .unwrap();
        codex_lsp_protocol::write_frame(&mut stream, &response, MAX_RECEIPT_BYTES as usize)
            .await
            .unwrap();
    });

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = SessionId::new();
    let thread = ThreadId::new();
    let session_store = ExtensionData::new(root.to_string());
    let thread_store = ExtensionData::new(thread.to_string());
    thread_store.insert(LocalNavigationTrialCandidate::LocalWorkspace(
        workspace.path().to_path_buf(),
    ));
    let home_path = home.path().to_path_buf();
    let environments = vec![TurnEnvironmentSelection::new(
        TurnEnvironmentRequest {
            environment_id: "local".to_owned(),
            cwd: PathUri::from_host_native_path(workspace.path()).unwrap(),
            workspace_roots: Vec::new(),
            config: EnvironmentConfigState::FromThread,
        },
        &[],
    )];
    let trial = Trial::new(socket_path, |path: &PathBuf| path.as_path());
    trial
        .on_thread_start(ThreadStartInput {
            config: &home_path,
            session_source: &SessionSource::Cli,
            persistent_thread_state_available: true,
            environments: &environments,
            mcp_resource_client: None,
            extension_metrics: None,
            session_store: &session_store,
            thread_store: &thread_store,
        })
        .await;
    server.await.unwrap();

    let persisted = read_assignment(home.path(), root)
        .unwrap()
        .expect("eligible trial must write a root assignment receipt");
    assert_eq!(
        thread_store.get::<TrialDisposition>().as_deref().copied(),
        Some(TrialDisposition::Enrolled(persisted))
    );
    assert!(thread_store.get::<TrialActivity>().is_some());
}
