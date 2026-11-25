use super::*;

#[tokio::test]
async fn retains_a_batch_until_it_can_be_persisted() {
    let home = tempfile::tempdir().expect("temporary Codex home");
    let path = home.path().join(FILE_NAME);
    let lock = File::create(path.with_extension("lock")).expect("create history lock");
    lock.lock().expect("hold history lock");

    let mut pending = VecDeque::from([String::from("Lasse")]);
    save_pending(&path, &mut pending).await;

    assert_eq!(pending, ["Lasse"]);
    assert!(read_recent(&path).expect("read history").is_empty());

    drop(lock);
    remember(&mut pending, String::from("Chaitanya"));
    save_pending(&path, &mut pending).await;

    assert!(pending.is_empty());
    assert_eq!(
        read_recent(&path).expect("read history"),
        ["Lasse", "Chaitanya"]
    );
}
