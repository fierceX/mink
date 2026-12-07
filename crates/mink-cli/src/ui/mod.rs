#[cfg(feature = "tui")]
pub use mink::runtime::tools::ToolResultKind;
#[cfg(test)]
pub use mink::runtime::ui::ToolResultDisplay;
pub use mink::runtime::ui::{
    ArtifactDisplay, PlanDisplay, PlanTransitionDisplay, SubAgentStreamKind, TodoChangeDisplay,
    TodoCountsDisplay, TodoDisplay, TodoItemDisplay, TodoStatusDisplay, ToolPresentation,
};
pub use mink::runtime::ui::{
    PresentedToolResultDisplay, StatsSnapshot, SubAgentStreamSink, ToolCallDisplay,
};
#[cfg(feature = "tui")]
pub use mink_goal::GoalDisplay;

// Display trait 的唯一实现在 mink-core（此前逐字复制两份，需手工同步）。
pub use mink::runtime::ui::Display;

pub mod engine;
pub mod replay;
pub(crate) mod sanitize;
