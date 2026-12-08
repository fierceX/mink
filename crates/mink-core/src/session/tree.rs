//! Read-only recursive session tree loader backed by on-disk `session.json`.
//!
//! `events.jsonl` is best-effort diagnostic telemetry; `<session_dir>/session.json`
//! and `<session_dir>/subagents/*` remain the durable source of truth for the
//! session hierarchy.

use crate::session::metadata::SessionMetadata;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Hard recursion bound for `load_session_tree` to guard against pathologically
/// deep or cyclic directory layouts.
pub const MAX_SESSION_TREE_DEPTH: usize = 16;

/// Hard node budget across the entire tree returned by `load_session_tree`.
pub const MAX_SESSION_TREE_NODES: usize = 512;

/// One node in a persisted session delegation tree.
#[derive(Debug, Clone)]
pub struct SessionTreeNode {
    pub session_id: String,
    pub dir: PathBuf,
    pub metadata: SessionMetadata,
    pub children: Vec<SessionTreeNode>,
}

/// Recursively read `<session_dir>` and `<session_dir>/subagents/*` into a tree,
/// sorted deterministically by `created_at` (with `session_id` tie-breaker).
///
/// Missing or corrupt child directories are skipped with a stderr warning so
/// one damaged child never blocks loading the rest of the tree. Symlinks under
/// `subagents/` are always skipped.
pub fn load_session_tree(session_dir: &Path) -> Result<SessionTreeNode> {
    let mut remaining_nodes = MAX_SESSION_TREE_NODES.saturating_sub(1);
    load_node(session_dir, 0, &mut remaining_nodes)
}

fn load_node(dir: &Path, depth: usize, remaining_nodes: &mut usize) -> Result<SessionTreeNode> {
    let metadata_path = dir.join("session.json");
    let raw = crate::session::jsonl::read_regular_file_bounded(
        &metadata_path,
        crate::session::jsonl::MAX_SESSION_JSON_BYTES,
    )
    .with_context(|| format!("failed to read {}", metadata_path.display()))?;
    let metadata: SessionMetadata = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", metadata_path.display()))?;
    let session_id = if metadata.id.trim().is_empty() {
        dir.file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        metadata.id.clone()
    };

    let mut children = Vec::new();
    let subagents_dir = dir.join("subagents");
    match std::fs::symlink_metadata(&subagents_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            eprintln!(
                "[mink] Warning: skipping symlinked subagents directory {}",
                subagents_dir.display()
            );
        }
        Ok(meta) if meta.is_dir() => {
            if depth >= MAX_SESSION_TREE_DEPTH {
                eprintln!(
                    "[mink] Warning: session tree depth limit ({MAX_SESSION_TREE_DEPTH}) reached at {}",
                    subagents_dir.display()
                );
            } else {
                load_children(&subagents_dir, depth + 1, remaining_nodes, &mut children);
            }
        }
        Ok(_) => {
            eprintln!(
                "[mink] Warning: skipping non-directory subagents path {}",
                subagents_dir.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!(
                "[mink] Warning: cannot inspect {}: {error}",
                subagents_dir.display()
            );
        }
    }

    children.sort_by(|left, right| {
        let left_ts = parse_rfc3339(&left.metadata.created_at);
        let right_ts = parse_rfc3339(&right.metadata.created_at);
        left_ts
            .cmp(&right_ts)
            .then_with(|| left.metadata.created_at.cmp(&right.metadata.created_at))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });

    Ok(SessionTreeNode {
        session_id,
        dir: dir.to_path_buf(),
        metadata,
        children,
    })
}

fn load_children(
    subagents_dir: &Path,
    child_depth: usize,
    remaining_nodes: &mut usize,
    out: &mut Vec<SessionTreeNode>,
) {
    if *remaining_nodes == 0 {
        eprintln!(
            "[mink] Warning: session tree node limit ({MAX_SESSION_TREE_NODES}) reached at {}",
            subagents_dir.display()
        );
        return;
    }
    let entries = match std::fs::read_dir(subagents_dir) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!(
                "[mink] Warning: cannot read {}: {error}",
                subagents_dir.display()
            );
            return;
        }
    };
    for entry in entries {
        if *remaining_nodes == 0 {
            eprintln!(
                "[mink] Warning: session tree node limit ({MAX_SESSION_TREE_NODES}) reached at {}",
                subagents_dir.display()
            );
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                eprintln!(
                    "[mink] Warning: error reading entry in {}: {error}",
                    subagents_dir.display()
                );
                continue;
            }
        };
        let child_dir = entry.path();
        let meta = match std::fs::symlink_metadata(&child_dir) {
            Ok(meta) => meta,
            Err(error) => {
                eprintln!(
                    "[mink] Warning: cannot stat {}: {error}",
                    child_dir.display()
                );
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        *remaining_nodes -= 1;
        match load_node(&child_dir, child_depth, remaining_nodes) {
            Ok(node) => out.push(node),
            Err(error) => {
                *remaining_nodes += 1;
                eprintln!(
                    "[mink] Warning: skipping unreadable child session {}: {error:#}",
                    child_dir.display()
                );
            }
        }
    }
}

fn parse_rfc3339(raw: &str) -> Option<time::OffsetDateTime> {
    let raw = raw.trim();
    let (date_part, rest) = raw.split_once(['T', 't'])?;
    let mut date_iter = date_part.split('-');
    let year: i32 = date_iter.next()?.parse().ok()?;
    let month: u8 = date_iter.next()?.parse().ok()?;
    let day: u8 = date_iter.next()?.parse().ok()?;
    if date_iter.next().is_some() {
        return None;
    }
    let month = time::Month::try_from(month).ok()?;
    let date = time::Date::from_calendar_date(year, month, day).ok()?;

    let (time_part, offset) = if let Some(prefix) = rest.strip_suffix(['Z', 'z']) {
        (prefix, time::UtcOffset::UTC)
    } else {
        let idx = rest.rfind(['+', '-'])?;
        let (prefix, off) = rest.split_at(idx);
        let sign: i8 = if off.starts_with('-') { -1 } else { 1 };
        let (oh, om) = off[1..].split_once(':')?;
        let oh: i8 = oh.parse().ok()?;
        let om: i8 = om.parse().ok()?;
        let offset = time::UtcOffset::from_hms(sign * oh, sign * om, 0).ok()?;
        (prefix, offset)
    };

    let (hms, frac) = match time_part.split_once('.') {
        Some((hms, frac)) => (hms, frac),
        None => (time_part, ""),
    };
    let mut hms_iter = hms.split(':');
    let hour: u8 = hms_iter.next()?.parse().ok()?;
    let minute: u8 = hms_iter.next()?.parse().ok()?;
    let second: u8 = hms_iter.next()?.parse().ok()?;
    if hms_iter.next().is_some() {
        return None;
    }
    let nanos: u32 = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(9).collect();
        if digits.len() != frac.len().min(9) || !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut padded = digits;
        while padded.len() < 9 {
            padded.push('0');
        }
        padded.parse().ok()?
    };

    let t = time::Time::from_hms_nano(hour, minute, second, nanos).ok()?;
    Some(time::PrimitiveDateTime::new(date, t).assume_offset(offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::metadata::SubAgentMetadata;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mink-session-tree-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_meta(dir: &Path, id: &str, created_at: &str, subagent: Option<SubAgentMetadata>) {
        std::fs::create_dir_all(dir).unwrap();
        let meta = SessionMetadata {
            id: id.to_string(),
            created_at: created_at.to_string(),
            updated_at: created_at.to_string(),
            cwd: "/workspace".to_string(),
            subagent,
            ..Default::default()
        };
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn loads_sorted_tree_and_skips_corrupt_children_and_symlinks() {
        let root = temp_dir("sorted-and-resilient");
        write_meta(&root, "root_1", "2026-12-03T10:00:00Z", None);

        let sub_b = root.join("subagents/sub_b");
        write_meta(
            &sub_b,
            "sub_b",
            "2026-12-03T10:00:02Z",
            Some(SubAgentMetadata {
                version: 1,
                origin: "sub_agent".into(),
                mode: "fresh".into(),
                label: Some("second".into()),
                depth: 1,
                root_session_id: Some("root_1".into()),
                parent_turn_id: Some("turn-1".into()),
                parent_tool_use_id: Some("call-2".into()),
                fork_start_seq: None,
            }),
        );
        let sub_a = root.join("subagents/sub_a");
        // Mix whole-second and fractional-second RFC3339 timestamps to verify
        // chronological sorting (not raw ASCII byte order where 'Z' > '.').
        write_meta(
            &sub_a,
            "sub_a",
            "2026-12-03T10:00:01.5Z",
            Some(SubAgentMetadata {
                version: 1,
                origin: "sub_agent".into(),
                mode: "fork".into(),
                label: Some("first".into()),
                depth: 1,
                root_session_id: Some("root_1".into()),
                parent_turn_id: Some("turn-1".into()),
                parent_tool_use_id: Some("call-1".into()),
                fork_start_seq: Some(4),
            }),
        );
        let sub_a_child = sub_a.join("subagents/sub_a_1");
        write_meta(
            &sub_a_child,
            "sub_a_1",
            "2026-12-03T10:00:01.8Z",
            Some(SubAgentMetadata {
                version: 1,
                origin: "sub_agent".into(),
                mode: "fresh".into(),
                label: Some("grandchild".into()),
                depth: 2,
                root_session_id: Some("root_1".into()),
                parent_turn_id: Some("turn-1".into()),
                parent_tool_use_id: Some("call-9".into()),
                fork_start_seq: None,
            }),
        );

        let corrupt = root.join("subagents/sub_corrupt");
        std::fs::create_dir_all(&corrupt).unwrap();
        std::fs::write(corrupt.join("session.json"), "{bad json").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("subagents/loop_link")).unwrap();

        let tree = load_session_tree(&root).unwrap();
        assert_eq!(tree.session_id, "root_1");
        assert_eq!(tree.children.len(), 2);
        assert_eq!(tree.children[0].session_id, "sub_a");
        assert_eq!(tree.children[1].session_id, "sub_b");
        assert_eq!(tree.children[0].children.len(), 1);
        assert_eq!(tree.children[0].children[0].session_id, "sub_a_1");
        assert_eq!(
            tree.children[0].children[0]
                .metadata
                .subagent
                .as_ref()
                .and_then(|s| s.root_session_id.as_deref()),
            Some("root_1")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enforces_max_session_tree_depth() {
        let root = temp_dir("depth-limit");
        let mut cursor = root.clone();
        for depth in 0..=(MAX_SESSION_TREE_DEPTH + 2) {
            write_meta(
                &cursor,
                &format!("node_{depth}"),
                "2026-12-03T10:00:00Z",
                None,
            );
            cursor = cursor.join("subagents").join(format!("node_{}", depth + 1));
        }

        let mut node = load_session_tree(&root).unwrap();
        let mut reached = 0usize;
        while let Some(child) = node.children.into_iter().next() {
            reached += 1;
            node = child;
        }
        assert_eq!(reached, MAX_SESSION_TREE_DEPTH);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enforces_max_session_tree_nodes_and_rejects_symlink_or_fifo_files() {
        let root = temp_dir("nodes-and-fifo");
        write_meta(&root, "root", "2026-12-03T10:00:00Z", None);
        for i in 0..10 {
            let child = root.join("subagents").join(format!("c{i}"));
            write_meta(&child, &format!("c{i}"), "2026-12-03T10:00:01Z", None);
        }
        let mut remaining = 3;
        let tree = load_node(&root, 0, &mut remaining).unwrap();
        assert_eq!(tree.children.len(), 3, "must stop at remaining node budget");

        #[cfg(unix)]
        {
            let link_dir = temp_dir("symlink-session-json");
            std::fs::create_dir_all(&link_dir).unwrap();
            std::fs::write(link_dir.join("real.json"), r#"{"id":"x","created_at":"2026-12-03T10:00:00Z","updated_at":"2026-12-03T10:00:00Z","cwd":"/"}"#).unwrap();
            std::os::unix::fs::symlink(link_dir.join("real.json"), link_dir.join("session.json"))
                .unwrap();
            assert!(
                load_session_tree(&link_dir).is_err(),
                "symlink session.json must fail"
            );

            let fifo_dir = temp_dir("fifo-events");
            std::fs::create_dir_all(&fifo_dir).unwrap();
            let fifo_c =
                std::ffi::CString::new(fifo_dir.join("events.jsonl").to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
            assert!(
                crate::session::event_reader::events_timestamped(&fifo_dir.join("events.jsonl"))
                    .is_err()
            );

            let _ = std::fs::remove_dir_all(&link_dir);
            let _ = std::fs::remove_dir_all(&fifo_dir);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
