//! Stores a bounded list of individually observed words in the local Codex home.

use std::collections::VecDeque;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use codex_config::types::HistoryPersistence;
use codex_utils_path::write_atomically;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const FILE_NAME: &str = "word_completion_history.json";
const WORD_LIMIT: usize = 512;
const MAX_FILE_BYTES: u64 = 32 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_millis(100);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct LearnedWords {
    path: Option<PathBuf>,
    recent: VecDeque<String>,
    writer: Option<mpsc::Sender<String>>,
    workers: Vec<JoinHandle<()>>,
}

impl LearnedWords {
    pub(super) fn configure(&mut self, codex_home: &Path, persistence: HistoryPersistence) {
        let path = (persistence == HistoryPersistence::SaveAll).then(|| codex_home.join(FILE_NAME));
        if self.path == path {
            return;
        }
        self.writer = None;
        self.workers.retain(|worker| !worker.is_finished());
        self.recent = path
            .as_deref()
            .map(|path| {
                read_recent(path).unwrap_or_else(|error| {
                    tracing::debug!(%error, "could not load word completion history");
                    VecDeque::new()
                })
            })
            .unwrap_or_default();
        self.path = path;
    }

    pub(super) fn inherit(&mut self, previous: &mut Self) {
        let mut retired = std::mem::take(previous);
        if self.path == retired.path {
            std::mem::swap(self, &mut retired);
        }
        drop(retired.writer.take());
        self.workers.append(&mut retired.workers);
        self.workers.retain(|worker| !worker.is_finished());
    }

    pub(super) fn recent(&self) -> impl Iterator<Item = &str> {
        self.recent.iter().rev().map(String::as_str)
    }

    pub(super) fn record(&mut self, word: &str) {
        remember(&mut self.recent, word.to_owned());

        let (Some(path), Ok(runtime)) = (&self.path, tokio::runtime::Handle::try_current()) else {
            return;
        };
        let sender = self.writer.get_or_insert_with(|| {
            let (sender, receiver) = mpsc::channel(WORD_LIMIT);
            self.workers
                .push(runtime.spawn(save_updates(path.clone(), receiver)));
            sender
        });
        if sender.try_send(word.to_owned()).is_err() {
            tracing::debug!("could not queue word completion history update");
        }
    }

    pub(super) async fn flush(&mut self) {
        drop(self.writer.take());
        let mut workers = std::mem::take(&mut self.workers);
        let drain = async {
            for worker in &mut workers {
                if let Err(error) = worker.await {
                    tracing::debug!(%error, "word completion history writer stopped");
                }
            }
        };
        if tokio::time::timeout(FLUSH_TIMEOUT, drain).await.is_err() {
            for worker in workers {
                worker.abort();
            }
            tracing::debug!("timed out saving word completion history");
        }
    }
}

fn remember(recent: &mut VecDeque<String>, word: String) {
    if let Some(index) = recent.iter().position(|entry| entry == &word) {
        recent.remove(index);
    }
    if recent.len() == WORD_LIMIT {
        recent.pop_front();
    }
    recent.push_back(word);
}

async fn save_updates(path: PathBuf, mut receiver: mpsc::Receiver<String>) {
    let mut received = Vec::new();
    let mut pending = VecDeque::new();
    while receiver.recv_many(&mut received, WORD_LIMIT).await != 0 {
        for word in received.drain(..) {
            remember(&mut pending, word);
        }
        save_pending(&path, &mut pending).await;
    }
    save_pending(&path, &mut pending).await;
}

async fn save_pending(path: &Path, pending: &mut VecDeque<String>) {
    if pending.is_empty() {
        return;
    }
    let path = path.to_path_buf();
    let updates = pending.clone();
    match tokio::task::spawn_blocking(move || save_recent(&path, updates)).await {
        Ok(Ok(())) => pending.clear(),
        Ok(Err(error)) => tracing::debug!(%error, "could not save word completion history"),
        Err(error) => tracing::debug!(%error, "word completion history writer stopped"),
    }
}

fn read_recent(path: &Path) -> io::Result<VecDeque<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other(
            "word completion history exceeds size limit",
        ));
    }
    let mut recent = VecDeque::new();
    let words = serde_json::from_slice::<Vec<String>>(&bytes).unwrap_or_default();
    for word in words.into_iter().filter(|word| super::can_learn(word)) {
        remember(&mut recent, word);
    }
    Ok(recent)
}

fn save_recent(path: &Path, words: VecDeque<String>) -> io::Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut recent = read_recent(path)?;
    for word in words {
        remember(&mut recent, word);
    }
    write_atomically(path, &serde_json::to_string(&recent)?)
}

#[cfg(test)]
#[path = "word_completion_store_tests.rs"]
mod tests;
