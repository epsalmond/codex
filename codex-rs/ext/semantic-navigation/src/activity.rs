//! Content-free observations for enrolled turns, including delegated turns.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Instant;

use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::TurnAbortInput;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStartInput;
use codex_extension_api::TurnStopInput;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_tools::ToolCallSource;
use serde::Serialize;

use crate::trial::TRIAL_VERSION;
use crate::trial::private_receipt_dir;
use crate::trial::write_private_receipt;

pub(crate) struct TrialActivity {
    home: PathBuf,
    root: SessionId,
    thread: ThreadId,
    turns: Mutex<HashMap<String, Arc<TurnObservation>>>,
}

impl TrialActivity {
    pub(crate) fn new(home: PathBuf, root: SessionId, thread: ThreadId) -> Self {
        Self {
            home,
            root,
            thread,
            turns: Mutex::new(HashMap::new()),
        }
    }

    fn start(&self, turn: &ExtensionData) {
        let observation = Arc::new(TurnObservation {
            started: Instant::now(),
            counts: Mutex::default(),
        });
        self.turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(turn.level_id().to_owned(), Arc::clone(&observation));
        turn.insert_arc(observation);
    }

    pub(crate) fn navigation_call(&self, turn: &str, source: &ToolCallSource) {
        let observation = self
            .turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(turn)
            .cloned();
        if let Some(observation) = observation {
            let mut counts = observation
                .counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match source {
                ToolCallSource::Direct => counts.navigation_calls.direct += 1,
                ToolCallSource::CodeMode { .. } => counts.navigation_calls.code_mode += 1,
            }
        }
    }

    async fn finish(&self, turn: &ExtensionData) -> io::Result<()> {
        let turn_id = turn.level_id();
        let Some(observation) = self
            .turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(turn_id)
        else {
            return Ok(());
        };
        // The host generates turn UUIDs. Parse before using the ID as a filename.
        let file_id = SessionId::from_string(turn_id).map_err(io::Error::other)?;
        let receipt = TurnReceipt {
            version: TRIAL_VERSION,
            root_id: self.root,
            thread_id: self.thread,
            turn_id: turn_id.to_owned(),
            elapsed_ms: u64::try_from(observation.started.elapsed().as_millis())
                .map_err(io::Error::other)?,
            counts: *observation
                .counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        };
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            let dir = private_receipt_dir(
                &home,
                &["turns", &receipt.thread_id.to_string()],
                /*create*/ true,
            )?;
            write_private_receipt(&dir, &dir.join(format!("{file_id}.json")), &receipt)
        })
        .await?
    }
}

struct TurnObservation {
    started: Instant,
    counts: Mutex<TurnCounts>,
}

#[derive(Clone, Copy, Default, Serialize)]
struct TurnCounts {
    completed_responses: u64,
    responses_with_usage: u64,
    navigation_calls: NavigationCalls,
}

#[derive(Clone, Copy, Default, Serialize)]
struct NavigationCalls {
    direct: u64,
    code_mode: u64,
}

#[derive(Serialize)]
struct TurnReceipt {
    version: u32,
    root_id: SessionId,
    thread_id: ThreadId,
    turn_id: String,
    elapsed_ms: u64,
    #[serde(flatten)]
    counts: TurnCounts,
}

pub(crate) struct ActivityContributor;

impl TurnLifecycleContributor for ActivityContributor {
    fn on_turn_start<'a>(&'a self, input: TurnStartInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if let Some(activity) = input.thread_store.get::<TrialActivity>() {
                activity.start(input.turn_store);
            }
        })
    }

    fn on_model_response_completed(&self, turn: &ExtensionData, usage_reported: bool) {
        if let Some(observation) = turn.get::<TurnObservation>() {
            let mut counts = observation
                .counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            counts.completed_responses += 1;
            counts.responses_with_usage += u64::from(usage_reported);
        }
    }

    fn on_turn_stop<'a>(&'a self, input: TurnStopInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(finish(input.thread_store, input.turn_store))
    }

    fn on_turn_abort<'a>(&'a self, input: TurnAbortInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(finish(input.thread_store, input.turn_store))
    }
}

async fn finish(thread: &ExtensionData, turn: &ExtensionData) {
    if let Some(activity) = thread.get::<TrialActivity>()
        && let Err(error) = activity.finish(turn).await
    {
        tracing::warn!(
            error_kind = ?error.kind(),
            "could not write a private navigation trial turn observation"
        );
    }
}

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
