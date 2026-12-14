use super::*;
use tokio::sync::broadcast;
/// Structured progress event. Events never carry credentials, task inputs or
/// output payloads: only instance identity, status, attempt numbering, timing
/// and a short diagnostic.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DagEvent {
    RunStarted {
        run_id: String,
        timestamp_ms: u64,
    },
    AttemptStarted {
        run_id: String,
        instance: String,
        title: Option<String>,
        attempt: u64,
        retry: u16,
        timestamp_ms: u64,
    },
    AttemptFinished {
        run_id: String,
        instance: String,
        attempt: u64,
        status: Status,
        duration_ms: u64,
        timestamp_ms: u64,
    },
    InstanceSettled {
        run_id: String,
        instance: String,
        title: Option<String>,
        kind: InstanceKind,
        status: Status,
        reused: bool,
        duration_ms: Option<u64>,
        diagnostic: String,
        timestamp_ms: u64,
    },
    RunFinished {
        run_id: String,
        status: RunStatus,
        timed_out: bool,
        duration_ms: u64,
        timestamp_ms: u64,
    },
}
/// Must be non-blocking: the engine calls it on the scheduling path.
pub trait Observer: Send + Sync {
    fn on_event(&self, event: &DagEvent);
}
/// Fan-out observer for hosts that forward events to a queue, SSE stream or
/// log. A slow subscriber loses old events instead of blocking the run.
pub struct BroadcastObserver {
    tx: broadcast::Sender<DagEvent>,
}
impl BroadcastObserver {
    pub fn new(capacity: usize) -> (Arc<Self>, broadcast::Receiver<DagEvent>) {
        let (tx, rx) = broadcast::channel(capacity.max(1));
        (Arc::new(Self { tx }), rx)
    }
    pub fn subscribe(&self) -> broadcast::Receiver<DagEvent> {
        self.tx.subscribe()
    }
}
impl Observer for BroadcastObserver {
    fn on_event(&self, event: &DagEvent) {
        let _ = self.tx.send(event.clone());
    }
}
