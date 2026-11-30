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
