//! Small, writer-friendly CLI UI primitives shared by the Tako CLI.
//!
//! This crate has no global state: renderers write to caller-provided
//! writers, so behavior can be verified with buffered output.

pub mod json;
pub mod key_values;
pub mod mode;
pub mod output;
pub mod prompts;
pub mod reporter;
pub mod table;
pub mod task_tree;
pub mod time;

pub use mode::OutputMode;
pub use output::Printer;
pub use reporter::{Outcome, PrettyReporter, Reporter, TaskEvent, TaskUpdate};
pub use task_tree::{
    SPINNER_TICKS, TaskIcon, TaskItemState, TaskState, TreeNode, TreeTextTone,
    append_interrupt_message, render_plain_lines,
};
