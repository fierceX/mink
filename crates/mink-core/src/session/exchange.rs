//! Provider IDs are only unique within a batch. Pair occurrences FIFO;
//! the position, not the provider string, identifies a specific call.
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
pub(crate) type Position = (usize, usize);
#[derive(Default)]
pub(crate) struct Exchanges {
    pending: HashMap<String, VecDeque<Position>>,
}
impl Exchanges {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
    pub(crate) fn push(&mut self, id: &str, pos: Position) {
        self.pending
            .entry(id.to_owned())
            .or_default()
            .push_back(pos);
    }
    pub(crate) fn resolve(&mut self, id: &str) -> Option<Position> {
        let queue = self.pending.get_mut(id)?;
        let matched = queue.pop_front();
        if queue.is_empty() {
            self.pending.remove(id);
        }
        matched
    }
    pub(crate) fn observe(&mut self, seq: usize, msg: &Value) -> anyhow::Result<()> {
        for (index, block) in msg["content"].as_array().into_iter().flatten().enumerate() {
            self.block((seq, index), block)?;
        }
        Ok(())
    }
    fn block(&mut self, pos: Position, block: &Value) -> anyhow::Result<Option<Position>> {
        match block["type"].as_str() {
            Some("tool_use") => {
                let id = block["id"].as_str().unwrap_or_default();
                anyhow::ensure!(!id.is_empty(), "tool call without id at msg #{}", pos.0);
                self.push(id, pos);
                Ok(None)
            }
            Some("tool_result") => {
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                let call = self.resolve(id).ok_or_else(|| {
                    anyhow::anyhow!("orphaned tool_result '{id}' at msg #{}", pos.0)
                })?;
                Ok(Some(call))
            }
            _ => Ok(None),
        }
    }
    pub(crate) fn remaining(self) -> Vec<(Position, String)> {
        let mut out: Vec<_> = self
            .pending
            .into_iter()
            .flat_map(|(id, positions)| positions.into_iter().map(move |pos| (pos, id.clone())))
            .collect();
        out.sort_unstable_by_key(|(pos, _)| *pos);
        out
    }
}

/// Resolve against the original sequence before hiding any rows. Pairs are
/// emitted in result order, so a reverse traversal can roll back a prefix.
#[derive(Default)]
pub(crate) struct ExchangeLinks {
    pub pairs: Vec<(usize, usize)>,
    pub unmatched: Vec<usize>,
}
impl ExchangeLinks {
    pub fn collect(rows: &[Value]) -> Self {
        let mut queue = Exchanges::default();
        let mut links = Self::default();
        for (seq, row) in rows.iter().enumerate() {
            for (index, block) in row["content"].as_array().into_iter().flatten().enumerate() {
                match queue.block((seq, index), block) {
                    Ok(Some((call, _))) => links.pairs.push((call, seq)),
                    Ok(None) => {}
                    Err(_) => links.unmatched.push(seq),
                }
            }
        }
        links
            .unmatched
            .extend(queue.remaining().into_iter().map(|((seq, _), _)| seq));
        links
    }
}

/// Exhaust all two-ID histories of eight operations, including missing,
/// out-of-order, duplicate and orphaned results. A flat occurrence list is
/// deliberately independent of the runtime's per-ID queues.
#[test]
fn all_short_exchanges_match_the_occurrence_model() {
    for trace in 0u32..(1 << 16) {
        let mut pending = Vec::new();
        let mut actual = Exchanges::default();
        for index in 0..8 {
            let op = (trace >> (index * 2)) & 3;
            let id = if op & 1 == 0 { "a" } else { "b" };
            let pos = (index / 2 + 1, index % 2);
            if op < 2 {
                pending.push((pos, id));
                actual.push(id, pos);
            } else {
                let expected = pending
                    .iter()
                    .position(|&(_, candidate)| candidate == id)
                    .map(|i| pending.remove(i).0);
                assert_eq!(
                    actual.resolve(id),
                    expected,
                    "trace={trace:#06x} at {index}"
                );
            }
            assert_eq!(actual.is_empty(), pending.is_empty());
        }
        let expected: Vec<_> = pending
            .into_iter()
            .map(|(p, id)| (p, id.to_owned()))
            .collect();
        assert_eq!(actual.remaining(), expected, "trace={trace:#06x}");
    }
}
