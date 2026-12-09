//! Shared value types for context window projection and compaction state.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MsgRange {
    pub start: usize, // inclusive 0-based logical message_index
    pub end: usize,   // exclusive 0-based logical message_index
}

impl MsgRange {
    pub(crate) fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub(crate) fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub(crate) fn contains(&self, index: usize) -> bool {
        index >= self.start && index < self.end
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TurnStepId {
    pub turn: usize,
    pub step: usize,
}

impl TurnStepId {
    pub(crate) fn new(turn: usize, step: usize) -> Self {
        Self { turn, step }
    }
}

impl std::fmt::Display for TurnStepId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "T{}.{}", self.turn, self.step)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OmittedLabel {
    pub range: MsgRange,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct FrozenProjectionHeader {
    pub generation: u64,
    pub rendered: String,
}
