//! A process-wide drain hold carried from a finite completion to the turns that consume it.

use super::ThreadManager;
use crate::session::turn_context::TurnContext;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug)]
pub(crate) struct FiniteWorkHold(watch::Sender<usize>);

impl FiniteWorkHold {
    pub(crate) fn new(count: &watch::Sender<usize>) -> Arc<Self> {
        count.send_modify(|count| *count += 1);
        Arc::new(Self(count.clone()))
    }

    /// Keep the turn alive after its model accepts the result. A turn needs only one hold
    /// regardless of how many results from this manager it consumes.
    pub(crate) fn keep_for_turn(self: Arc<Self>, turn: &TurnContext) {
        turn.extension_data.get_or_init(|| TurnFiniteWork(self));
    }

    pub(crate) fn for_turn(turn: &TurnContext) -> Option<Arc<Self>> {
        turn.extension_data
            .get::<TurnFiniteWork>()
            .map(|hold| Arc::clone(&hold.0))
    }

    pub(crate) fn release_turn(turn: &TurnContext) {
        turn.extension_data.remove::<TurnFiniteWork>();
    }
}

impl Drop for FiniteWorkHold {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

struct TurnFiniteWork(Arc<FiniteWorkHold>);

impl ThreadManager {
    /// Counts registered finite completions and their in-flight delivery across local threads.
    pub fn subscribe_finite_work_count(&self) -> watch::Receiver<usize> {
        self.state.finite_work_count.subscribe()
    }
}
