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
            match block["type"].as_str() {
                Some("tool_use") => {
                    let id = block["id"].as_str().unwrap_or_default();
                    anyhow::ensure!(!id.is_empty(), "tool call without id at msg #{seq}");
                    self.push(id, (seq, index));
                }
                Some("tool_result") => {
                    let id = block["tool_use_id"].as_str().unwrap_or_default();
                    anyhow::ensure!(
                        self.resolve(id).is_some(),
                        "orphaned tool_result '{id}' at msg #{seq}"
                    );
                }
                _ => {}
            }
        }
        Ok(())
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
