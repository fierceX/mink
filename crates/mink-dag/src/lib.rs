use anyhow::{Context, Result, bail, ensure};
pub use async_trait::async_trait;
use futures::{FutureExt, StreamExt, future::BoxFuture, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap as Map, BTreeSet as Set},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, Semaphore};
pub use tokio_util::sync::CancellationToken;
pub type Values = Map<String, V>;
fn hash(b: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    Sha256::digest(b).iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}
/// Wall-clock timestamp for public trace data. Monotonic timing inside one
/// attempt still uses `Instant`.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Succeeded,
    Failed,
    Skipped,
    Blocked,
    TimedOut,
    NeedsReconciliation,
}
/// One executed attempt. `number` is the journal record sequence, the only
/// identifier an attempt directory is named after.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSummary {
    pub number: u64,
    pub retry: u16,
    pub status: Status,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub diagnostic: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub status: Status,
    pub outputs: Values,
    pub diagnostic: String,
    /// Timing of the attempt this outcome came from, also when it was reused
    /// from a previous run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<AttemptSummary>,
    /// Driver supplied telemetry. Reserved keys are `driver`, `session_dir`,
    /// `sessions` and `usage`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metrics: Values,
    /// True when this run read the outcome from persistence instead of
    /// executing the node.
    ///
    /// Deliberately not serialized: it describes the current run, not the
    /// persisted result. `join` and `map` embed upstream outcomes into their
    /// `results` output, so persisting this flag would change those bytes on a
    /// cache hit and invalidate every downstream cache key. Read
    /// `Instance::reused` instead.
    #[serde(skip)]
    pub reused: bool,
}
fn outcome(status: Status) -> Outcome {
    Outcome {
        status,
        outputs: Map::new(),
        diagnostic: String::new(),
        timing: None,
        metrics: Map::new(),
        reused: false,
    }
}
mod artifact;
mod journal;
use journal::*;

pub mod driver;
mod graph;
mod observer;
mod runtime;
pub use driver::*;
pub use graph::*;
pub use observer::*;
pub use runtime::*;
