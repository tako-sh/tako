use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

use crate::task_tree::{TaskItemState, TaskState, TreeNode, render_plain_lines};

/// A task that started, changed while running, or finished. The top-level target label
/// gives a transcript enough context to distinguish concurrent targets.
#[derive(Clone, Copy, Debug)]
pub struct TaskEvent<'a> {
    pub target: Option<&'a str>,
    pub task: &'a TaskItemState,
}

/// Receives progress synchronously from a command's async workers.
pub trait Reporter: Send + Sync {
    fn emit(&self, event: TaskEvent<'_>);
}

/// Commands publish transitions. The same transition updates the live model
/// and notifies a transcript reporter without comparing tree snapshots.
#[derive(Debug)]
pub enum TaskUpdate {
    Start,
    Rename(String),
    Progress {
        fraction: f64,
        detail: Option<String>,
    },
    Finish {
        outcome: Outcome,
        label: Option<String>,
        detail: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

impl TaskUpdate {
    pub fn finish(outcome: Outcome, detail: Option<String>) -> Self {
        Self::Finish {
            outcome,
            label: None,
            detail,
        }
    }

    /// Call under the operation's state lock so concurrent workers publish
    /// in order. Terminal states are final, even if a late worker replies.
    pub fn apply(
        self,
        task: &mut TaskItemState,
        target: Option<&str>,
        reporter: Option<&dyn Reporter>,
    ) {
        let started = match task.state {
            TaskState::Pending => None,
            TaskState::Running { started_at } => Some(started_at),
            _ => return,
        };
        match self {
            Self::Start => {
                if started.is_some() {
                    return;
                }
                task.state = TaskState::Running {
                    started_at: Instant::now(),
                };
                task.detail = None;
            }
            Self::Rename(label) => {
                if task.label == label {
                    return;
                }
                task.label = label;
                if started.is_none() {
                    return;
                }
            }
            Self::Progress { fraction, detail } => {
                if started.is_none() || !fraction.is_finite() {
                    return;
                }
                let progress = Some(fraction.clamp(0.0, 1.0));
                if task.progress == progress && task.detail == detail {
                    return;
                }
                task.progress = progress;
                task.detail = detail;
            }
            Self::Finish {
                outcome,
                label,
                detail,
            } => {
                if let Some(label) = label {
                    task.label = label;
                }
                let elapsed = started.map(|start| start.elapsed());
                task.state = match outcome {
                    Outcome::Succeeded => TaskState::Succeeded { elapsed },
                    Outcome::Failed => TaskState::Failed { elapsed },
                    Outcome::Skipped => TaskState::Skipped { elapsed },
                    Outcome::Cancelled => TaskState::Cancelled { elapsed },
                };
                task.progress = None;
                task.detail = detail;
                // A cancelled, unstarted row belongs only in the live plan.
                if started.is_none() && outcome == Outcome::Cancelled {
                    return;
                }
            }
        }
        if let Some(reporter) = reporter {
            reporter.emit(TaskEvent { target, task });
        }
    }
}

/// Plain output for redirected stderr. Each successful leaf gets a single
/// line. Command errors and summaries are rendered by the caller.
pub struct PrettyReporter<W> {
    writer: Mutex<W>,
}

impl<W> PrettyReporter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(writer),
        }
    }
}

impl<W: Write + Send> Reporter for PrettyReporter<W> {
    fn emit(&self, event: TaskEvent<'_>) {
        let task = event.task;
        if !matches!(task.state, TaskState::Succeeded { .. }) || !task.children.is_empty() {
            return;
        }

        let mut row = task.clone();
        if let Some(target) = event.target {
            row.label = format!("[{target}] {}", row.label);
        }
        let mut writer = self.writer.lock().unwrap();
        for line in render_plain_lines(&[TreeNode::Task(row)]) {
            // Progress is best effort. A closed stderr must not end the operation.
            let _ = writeln!(writer, "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_tree::TaskIcon;
    use std::time::Duration;

    #[test]
    fn plain_output_identifies_targets_without_repeating_children_or_errors() {
        let mut out = Vec::new();
        let reporter = PrettyReporter::new(&mut out);
        let mut step = TaskItemState::pending("prod:upload", "Uploaded").with_icon(TaskIcon::Box);
        step.state = TaskState::Succeeded {
            elapsed: Some(Duration::from_secs(3)),
        };
        reporter.emit(TaskEvent {
            target: Some("prod"),
            task: &step,
        });
        let mut target = TaskItemState::pending("prod", "prod").with_children(vec![step]);
        target.state = TaskState::Succeeded { elapsed: None };
        reporter.emit(TaskEvent {
            target: None,
            task: &target,
        });
        let mut failed = TaskItemState::pending("test", "test");
        failed.state = TaskState::Failed { elapsed: None };
        reporter.emit(TaskEvent {
            target: None,
            task: &failed,
        });
        assert_eq!(String::from_utf8(out).unwrap(), "■ [prod] Uploaded  3.0s\n");
    }
}
