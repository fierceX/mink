//! Incremental, tolerant reader for `events.jsonl`.
//!
//! The writer appends one JSON object per line. A reader may run while the
//! writer is active, so this module only consumes complete lines and leaves a
//! trailing partial line for the next call. Unknown event types and malformed
//! complete lines are counted as skipped instead of failing the whole batch:
//! the event vocabulary is a durable contract that grows over time, and a
//! host reading an older or newer session must still see the records it
//! understands.

use crate::events::{EventLog, SessionEventBatch};
use anyhow::{Result, bail, ensure};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// Read at most `max_events` known events starting at `offset`.
///
/// `offset` must be 0 or a value previously returned as `next_offset`. A
/// missing file yields an empty batch; other I/O errors propagate. A line
/// above the per-line cap is consumed and counted as `skipped`.
pub(crate) fn events_since(
    path: &Path,
    offset: u64,
    max_events: usize,
) -> Result<SessionEventBatch> {
    ensure!(max_events > 0, "max_events must be greater than 0");
    let mut batch = SessionEventBatch {
        next_offset: offset,
        ..SessionEventBatch::default()
    };
    let mut file = match crate::session::jsonl::open_regular_file_readonly(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(batch),
        Err(error) => return Err(error.into()),
    };
    let len = file.metadata()?.len();
    if offset > len {
        batch.truncated = true;
        batch.next_offset = 0;
        return Ok(batch);
    }
    if offset > 0 {
        // The caller must pass a line boundary. Rejecting a mid-line offset
        // keeps a truncated first fragment from being parsed as one event.
        file.seek(SeekFrom::Start(offset - 1))?;
        let mut previous = [0u8; 1];
        file.read_exact(&mut previous)?;
        if previous[0] != b'\n' {
            bail!("event log offset {offset} is not at a line boundary");
        }
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut consumed = offset;
    let mut line = Vec::new();
    while batch.events.len() < max_events {
        let Some(read) = crate::session::jsonl::read_line_capped(
            &mut reader,
            &mut line,
            crate::session::jsonl::MAX_SESSION_JSONL_LINE_BYTES,
        )?
        else {
            break;
        };
        if !read.terminated {
            // A partial trailing line is not consumed: the writer may still
            // be appending to it.
            break;
        }
        consumed = consumed.saturating_add(read.bytes);
        if read.oversized {
            batch.skipped += 1;
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            batch.skipped += 1;
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            batch.skipped += 1;
            continue;
        }
        match serde_json::from_str::<EventLog>(text) {
            Ok(event) => batch.events.push(event),
            Err(_) => batch.skipped += 1,
        }
    }
    batch.next_offset = consumed;
    Ok(batch)
}

/// One typed event from `events.jsonl` together with its optional disk timestamp.
#[derive(Debug, Clone)]
pub struct TimestampedEvent {
    pub ts_ms: Option<u64>,
    pub event: EventLog,
}

/// Read all complete, valid records from `events.jsonl` with optional `ts_ms`.
///
/// Matches [`events_since`] tolerance: a missing file yields an empty `Vec`, a
/// trailing partial line is ignored, and oversized / invalid UTF-8 / blank /
/// unknown-type lines are skipped.
pub(crate) fn events_timestamped(path: &Path) -> Result<Vec<TimestampedEvent>> {
    let mut lines = match crate::session::jsonl::JsonlLines::open(path) {
        Ok(lines) => lines,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut events = Vec::new();
    while let Some(line) = lines.next_line()? {
        if !line.terminated {
            break;
        }
        if line.oversized {
            continue;
        }
        let Ok(text) = line.text() else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        let ts_ms = value.get("ts_ms").and_then(serde_json::Value::as_u64);
        if let Ok(event) = serde_json::from_value::<EventLog>(value) {
            events.push(TimestampedEvent { ts_ms, event });
        }
    }
    Ok(events)
}
