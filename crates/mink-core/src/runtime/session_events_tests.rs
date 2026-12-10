use super::*;
use crate::events::EventLog;

fn temp_session(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mink-session-events-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn line(event: &EventLog) -> String {
    serde_json::to_string(event).unwrap()
}

#[test]
fn events_reader_returns_known_records_and_counts_skipped_lines() {
    let dir = temp_session("mixed");
    let known_a = line(&EventLog::SessionStart {
        session_id: "s-1".into(),
    });
    let known_b = line(&EventLog::Retry);
    let unknown = r#"{"type":"future_event","value":1}"#;
    let malformed = "not json";
    let partial = r#"{"type":"stop","reason":"unfinished""#;
    let data = format!("{known_a}\n{unknown}\n{malformed}\n{known_b}\n{partial}");
    std::fs::write(dir.join("events.jsonl"), &data).unwrap();

    let batch = SessionReader::new(&dir).events_since(0, 100).unwrap();
    assert_eq!(batch.events.len(), 2);
    assert_eq!(batch.skipped, 2);
    assert!(!batch.truncated);
    assert_eq!(
        batch.next_offset,
        (known_a.len() + unknown.len() + malformed.len() + known_b.len() + 4) as u64
    );

    // Finish the partial line: the next call must see it exactly once.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("events.jsonl"))
        .unwrap();
    use std::io::Write as _;
    file.write_all(b"}\n").unwrap();
    let next = SessionReader::new(&dir)
        .events_since(batch.next_offset, 100)
        .unwrap();
    assert_eq!(next.events.len(), 1);
    assert!(matches!(
        &next.events[0],
        EventLog::Stop { reason } if reason == "unfinished"
    ));
    assert_eq!(next.skipped, 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn events_reader_pages_without_duplicates_or_loss() {
    let dir = temp_session("pages");
    let mut data = String::new();
    for index in 0..4 {
        data.push_str(&line(&EventLog::Stop {
            reason: format!("r{index}"),
        }));
        data.push('\n');
    }
    std::fs::write(dir.join("events.jsonl"), data).unwrap();
    let reader = SessionReader::new(&dir);

    let first = reader.events_since(0, 2).unwrap();
    assert_eq!(first.events.len(), 2);
    let second = reader.events_since(first.next_offset, 2).unwrap();
    assert_eq!(second.events.len(), 2);
    assert_ne!(first.next_offset, second.next_offset);
    let third = reader.events_since(second.next_offset, 2).unwrap();
    assert!(third.events.is_empty());
    assert_eq!(third.skipped, 0);

    let reasons: Vec<String> = first
        .events
        .iter()
        .chain(second.events.iter())
        .map(|event| match event {
            EventLog::Stop { reason } => reason.clone(),
            other => panic!("unexpected event: {other:?}"),
        })
        .collect();
    assert_eq!(reasons, ["r0", "r1", "r2", "r3"]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn events_reader_rejects_a_mid_line_offset() {
    let dir = temp_session("midline");
    std::fs::write(
        dir.join("events.jsonl"),
        format!("{}\n", line(&EventLog::Retry)),
    )
    .unwrap();
    let error = SessionReader::new(&dir).events_since(1, 10).unwrap_err();
    assert!(format!("{error:#}").contains("not at a line boundary"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn events_reader_reports_a_truncated_offset_and_resets_it() {
    let dir = temp_session("truncated");
    std::fs::write(
        dir.join("events.jsonl"),
        format!("{}\n", line(&EventLog::Retry)),
    )
    .unwrap();
    let batch = SessionReader::new(&dir).events_since(999, 10).unwrap();
    assert!(batch.events.is_empty());
    assert!(batch.truncated);
    assert_eq!(batch.next_offset, 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn events_reader_handles_missing_files_and_the_end_offset() {
    let dir = temp_session("missing");
    let missing = SessionReader::new(dir.join("absent"))
        .events_since(0, 10)
        .unwrap();
    assert!(missing.events.is_empty());
    assert_eq!(missing.next_offset, 0);
    assert!(!missing.truncated);

    let data = format!("{}\n", line(&EventLog::Retry));
    std::fs::write(dir.join("events.jsonl"), &data).unwrap();
    let at_end = SessionReader::new(&dir)
        .events_since(data.len() as u64, 10)
        .unwrap();
    assert!(at_end.events.is_empty());
    assert_eq!(at_end.next_offset, data.len() as u64);
    assert!(!at_end.truncated);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn events_reader_requires_a_positive_limit() {
    let dir = temp_session("limit");
    let error = SessionReader::new(&dir).events_since(0, 0).unwrap_err();
    assert!(format!("{error:#}").contains("max_events"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn turn_final_failure_field_is_optional_and_round_trips() {
    let with_failure = EventLog::TurnFinal {
        billing_turn_id: "turn-1".into(),
        status: "failed".into(),
        failure: Some(crate::runtime::TurnFailureReason::RequestTimeout),
        tool_call_count: 1,
        tool_error_count: 0,
        elapsed_ms: 12,
        error: Some("request_timeout: deadline".into()),
        usage: Default::default(),
    };
    let line = serde_json::to_string(&with_failure).unwrap();
    assert!(line.contains("\"failure\":\"request_timeout\""), "{line}");
    let parsed: EventLog = serde_json::from_str(&line).unwrap();
    assert!(matches!(
        parsed,
        EventLog::TurnFinal {
            failure: Some(crate::runtime::TurnFailureReason::RequestTimeout),
            ..
        }
    ));

    // A pre-failure log line has no such field and must still decode.
    let without = EventLog::TurnFinal {
        billing_turn_id: "turn-2".into(),
        status: "failed".into(),
        failure: None,
        tool_call_count: 0,
        tool_error_count: 0,
        elapsed_ms: 1,
        error: Some("old record".into()),
        usage: Default::default(),
    };
    let line = serde_json::to_string(&without).unwrap();
    assert!(!line.contains("failure"), "{line}");
    let parsed: EventLog = serde_json::from_str(&line).unwrap();
    assert!(matches!(parsed, EventLog::TurnFinal { failure: None, .. }));
}

#[test]
fn session_event_alias_is_public() {
    // The prelude and runtime must expose the same durable vocabulary.
    let event: crate::runtime::SessionEvent = crate::prelude::SessionEvent::Retry;
    let _: crate::runtime::SessionEventBatch = crate::runtime::SessionEventBatch::default();
    assert!(matches!(event, EventLog::Retry));
}

#[test]
fn events_readers_stream_past_the_old_whole_file_limit() {
    let dir = temp_session("past-old-file-limit");
    let event = line(&EventLog::Retry);
    let path = dir.join("events.jsonl");
    {
        use std::io::{Seek, SeekFrom, Write as _};
        let mut file = std::fs::File::create(&path).unwrap();
        file.set_len(64 * 1024 * 1024 + 1).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"\n").unwrap();
        writeln!(file, "{event}").unwrap();
    }
    let file_len = std::fs::metadata(&path).unwrap().len();

    let batch = SessionReader::new(&dir).events_since(0, 10).unwrap();
    assert_eq!(batch.events.len(), 1);
    assert!(matches!(&batch.events[0], EventLog::Retry));
    assert_eq!(batch.skipped, 1, "oversized line is counted as skipped");
    assert_eq!(batch.next_offset, file_len);

    let events = SessionReader::new(&dir).events_timestamped().unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0].event, EventLog::Retry));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn events_timestamped_reads_mixed_legacy_and_stamped_lines() {
    let dir = temp_session("timestamped");
    let legacy = line(&EventLog::SessionStart {
        session_id: "s-1".into(),
    });
    let stamped = serde_json::json!({
        "type": "stop",
        "reason": "end_turn",
        "ts_ms": 1_765_000_000_123_u64
    })
    .to_string();
    let unknown = r#"{"type":"future_event","ts_ms":123,"value":1}"#;
    let malformed = "not json";
    let partial = r#"{"type":"retry","ts_ms":999"#;
    let data = format!("{legacy}\n{stamped}\n{unknown}\n{malformed}\n\n{partial}");
    std::fs::write(dir.join("events.jsonl"), data).unwrap();

    let events = SessionReader::new(&dir).events_timestamped().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].ts_ms, None);
    assert!(matches!(events[0].event, EventLog::SessionStart { .. }));
    assert_eq!(events[1].ts_ms, Some(1_765_000_000_123));
    assert!(matches!(&events[1].event, EventLog::Stop { reason } if reason == "end_turn"));

    let missing = SessionReader::new(dir.join("absent"))
        .events_timestamped()
        .unwrap();
    assert!(missing.is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn usage_records_reads_resilient_with_optional_duration_ms() {
    let dir = temp_session("usage-records");
    let legacy_line = serde_json::json!({
        "version": 1,
        "billing_turn_id": "turn-1",
        "request_id": "req-1",
        "kind": "agent",
        "origin_session_id": "s-1",
        "model": "mock",
        "attempt_count": 1,
        "status": "reported",
        "tokens": {
            "input_tokens": 10,
            "cache_read_tokens": 2,
            "cache_creation_tokens": 0,
            "output_tokens": 5
        },
        "cost_nano_cny": 0,
        "reason": null,
        "completed_at": "2026-12-03T08:00:00Z"
    })
    .to_string();
    let timed_line = serde_json::json!({
        "version": 1,
        "billing_turn_id": "turn-1",
        "request_id": "req-2",
        "kind": "sub_agent",
        "origin_session_id": "sub-1",
        "model": "mock",
        "attempt_count": 1,
        "status": "reported",
        "tokens": {
            "input_tokens": 20,
            "cache_read_tokens": 0,
            "cache_creation_tokens": 1,
            "output_tokens": 7
        },
        "cost_nano_cny": 0,
        "reason": null,
        "completed_at": "2026-12-03T08:00:02Z",
        "duration_ms": 420
    })
    .to_string();
    std::fs::write(
        dir.join("usage.jsonl"),
        format!("{legacy_line}\nnot-json\n{timed_line}\n"),
    )
    .unwrap();

    let records = SessionReader::new(&dir).usage_records().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].duration_ms, None);
    assert_eq!(records[1].duration_ms, Some(420));

    let missing = SessionReader::new(dir.join("absent"))
        .usage_records()
        .unwrap();
    assert!(missing.is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn disk_events_inject_ts_ms_across_all_writers_while_stream_json_omits_it() {
    let ctx = crate::regression::test_context_for_agent("ts-ms-injection")
        .await
        .unwrap();
    ctx.flush_event_log().await.unwrap();
    let baseline = std::fs::read_to_string(&ctx.paths.events_path)
        .unwrap_or_default()
        .lines()
        .count();

    ctx.log_event(EventLog::Retry);
    ctx.log_critical_event(EventLog::PrefixSnapshot {
        version: Some(1),
        fingerprint: "fp".into(),
        dependency_fingerprint: "dep".into(),
        system_prompt: "sys".into(),
        tools_json: Vec::new(),
    })
    .await
    .unwrap();
    ctx.log_raw_event(serde_json::json!({"type": "extension", "kind": "k", "payload": {}}));
    ctx.stores.compaction.write_event(EventLog::Compact {
        version: Some(2),
        trigger: "test".into(),
        result: "ok".into(),
    });
    ctx.log_raw_event(serde_json::json!({
        "type": "extension",
        "kind": "preset",
        "payload": {},
        "ts_ms": 42
    }));
    ctx.flush_event_log().await.unwrap();

    let raw = std::fs::read_to_string(&ctx.paths.events_path).unwrap();
    let values: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(values.len(), baseline + 5);
    for (idx, val) in values.iter().enumerate() {
        let ts = val.get("ts_ms").and_then(serde_json::Value::as_u64);
        assert!(ts.is_some(), "missing ts_ms on disk line {idx}: {val}");
    }
    assert_eq!(values[baseline + 3]["type"], "compact");
    assert_eq!(values[baseline + 4]["ts_ms"], 42);

    // serialize_with_ts_ms preserves stream_json omission when not used on stdout value.
    let plain = serde_json::to_value(EventLog::Retry).unwrap();
    assert!(plain.get("ts_ms").is_none());
}
