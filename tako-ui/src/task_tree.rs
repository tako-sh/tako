use std::time::{Duration, Instant};

use crate::time::{format_elapsed, format_elapsed_always};

pub const SPINNER_TICKS: &[&str] = &["◧", "◨", "◩", "◪"];

pub const TASK_INDENT: &str = "  ";
pub const ELAPSED_GAP: usize = 2;
pub const PROGRESS_BAR_WIDTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Pending,
    Running { started_at: Instant },
    Succeeded { elapsed: Option<Duration> },
    Failed { elapsed: Option<Duration> },
    Skipped { elapsed: Option<Duration> },
    Cancelled { elapsed: Option<Duration> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskItemState {
    pub id: String,
    pub label: String,
    pub state: TaskState,
    pub icon: TaskIcon,
    pub detail: Option<String>,
    pub progress: Option<f64>,
    pub children: Vec<TaskItemState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskIcon {
    State,
    Box,
}

impl TaskItemState {
    pub fn pending(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            state: TaskState::Pending,
            icon: TaskIcon::State,
            detail: None,
            progress: None,
            children: Vec::new(),
        }
    }

    pub fn with_children(mut self, children: Vec<TaskItemState>) -> Self {
        self.children = children;
        self
    }

    pub fn with_icon(mut self, icon: TaskIcon) -> Self {
        self.icon = icon;
        self
    }

    pub fn append_child(&mut self, child: TaskItemState) {
        self.children.push(child);
    }

    pub fn find(&self, id: &str) -> Option<&TaskItemState> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut TaskItemState> {
        if self.id == id {
            return Some(self);
        }
        self.children
            .iter_mut()
            .find_map(|child| child.find_mut(id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeTextTone {
    Error,
}

#[derive(Debug, Clone)]
pub enum TreeNode {
    /// A task item (leaf or group with children).
    Task(TaskItemState),
    /// An accent task item rendered as a top-level reporter.
    AccentTask(TaskItemState),
    /// A non-task text row.
    Text { text: String, tone: TreeTextTone },
    /// Label (accent) + value (normal) on one line, with a space between.
    LabeledText { label: String, value: String },
    /// Blank spacer line.
    Spacer,
}

/// Apply a Ctrl-C interrupt message to a task tree and cancel running tasks.
pub fn append_interrupt_message(tree: &mut Vec<TreeNode>, message: &str) {
    let already_appended = matches!(
        tree.last(),
        Some(TreeNode::Text { text, tone: TreeTextTone::Error }) if text == message
    );
    if already_appended {
        return;
    }

    cancel_running_tasks(tree, Instant::now());

    if !tree.is_empty() && !matches!(tree.last(), Some(TreeNode::Spacer)) {
        tree.push(TreeNode::Spacer);
    }
    tree.push(TreeNode::Text {
        text: message.to_string(),
        tone: TreeTextTone::Error,
    });
}

fn cancel_running_tasks(tree: &mut [TreeNode], now: Instant) {
    for node in tree {
        match node {
            TreeNode::Task(task) | TreeNode::AccentTask(task) => {
                cancel_running_task_item(task, now);
            }
            TreeNode::Text { .. } | TreeNode::LabeledText { .. } | TreeNode::Spacer => {}
        }
    }
}

fn cancel_running_task_item(task: &mut TaskItemState, now: Instant) {
    if let TaskState::Running { started_at } = task.state {
        task.state = TaskState::Cancelled {
            elapsed: Some(now.saturating_duration_since(started_at)),
        };
    }
    for child in &mut task.children {
        cancel_running_task_item(child, now);
    }
}

/// Render a task tree as plain text lines (no terminal styling).
pub fn render_plain_lines(tree: &[TreeNode]) -> Vec<String> {
    let now = Instant::now();
    let mut lines = Vec::new();
    for node in tree {
        match node {
            TreeNode::Task(task) | TreeNode::AccentTask(task) => {
                render_task_item_plain(&mut lines, task, "", now);
            }
            TreeNode::Text { text, .. } => lines.push(text.clone()),
            TreeNode::LabeledText { label, value } => {
                if label.is_empty() {
                    lines.push(value.clone());
                } else {
                    lines.push(format!("{label} {value}"));
                }
            }
            TreeNode::Spacer => lines.push(String::new()),
        }
    }
    lines
}

fn render_task_item_plain(
    lines: &mut Vec<String>,
    task: &TaskItemState,
    prefix: &str,
    now: Instant,
) {
    let is_group = !task.children.is_empty();
    let icon = if is_group {
        ""
    } else {
        task_icon(task.icon, &task.state, 0)
    };
    let label = pending_task_label(&task.label, &task.state);
    let detail = format_task_detail(task);
    let elapsed = if is_group {
        None
    } else {
        format_task_elapsed(task, now)
    };

    let has_progress = task.progress.is_some();
    let mut line = if icon.is_empty() {
        format!("{prefix}{label}")
    } else {
        format!("{prefix}{icon} {label}")
    };
    if !has_progress && let Some(detail) = detail.as_deref() {
        line.push(' ');
        line.push_str(detail);
    }
    if let Some(elapsed) = elapsed {
        line.push_str(&" ".repeat(ELAPSED_GAP));
        line.push_str(&elapsed);
    }
    if has_progress {
        line.push_str(&" ".repeat(2 + PROGRESS_BAR_WIDTH));
        if let Some(detail) = detail.as_deref() {
            line.push_str("  ");
            line.push_str(detail);
        }
    }
    lines.push(line);

    if matches!(task.state, TaskState::Failed { .. })
        && let Some(detail) = task
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
    {
        lines.push(format!("{prefix}{TASK_INDENT}{detail}"));
    }

    if is_group {
        let child_prefix = format!("{prefix}{TASK_INDENT}");
        for child in &task.children {
            render_task_item_plain(lines, child, &child_prefix, now);
        }
    }
}

pub fn task_icon(icon: TaskIcon, state: &TaskState, frame_index: usize) -> &'static str {
    match icon {
        TaskIcon::Box => box_task_icon(state, frame_index),
        TaskIcon::State => state_task_icon(state, frame_index),
    }
}

fn box_task_icon(state: &TaskState, frame_index: usize) -> &'static str {
    match state {
        TaskState::Pending => "□",
        TaskState::Running { .. } => SPINNER_TICKS[frame_index % SPINNER_TICKS.len()],
        TaskState::Succeeded { .. } | TaskState::Failed { .. } => "■",
        TaskState::Skipped { .. } | TaskState::Cancelled { .. } => "□",
    }
}

fn state_task_icon(state: &TaskState, frame_index: usize) -> &'static str {
    match state {
        TaskState::Pending => "○",
        TaskState::Running { .. } => SPINNER_TICKS[frame_index % SPINNER_TICKS.len()],
        TaskState::Succeeded { .. } => "✔",
        TaskState::Failed { .. } => "✘",
        TaskState::Skipped { .. } | TaskState::Cancelled { .. } => "○",
    }
}

pub fn pending_task_label(label: &str, state: &TaskState) -> String {
    match state {
        TaskState::Pending => format!("{label}…"),
        TaskState::Running { .. } | TaskState::Skipped { .. } | TaskState::Cancelled { .. } => {
            format!("{label}…")
        }
        _ => label.to_string(),
    }
}

pub fn format_task_detail(task: &TaskItemState) -> Option<String> {
    if matches!(task.state, TaskState::Failed { .. }) {
        return None;
    }
    task.detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(str::to_string)
}

pub fn format_task_elapsed(task: &TaskItemState, now: Instant) -> Option<String> {
    match &task.state {
        TaskState::Pending => None,
        TaskState::Running { started_at } => {
            let value = format_elapsed(now.saturating_duration_since(*started_at));
            (!value.is_empty()).then_some(value)
        }
        TaskState::Succeeded { elapsed }
        | TaskState::Failed { elapsed }
        | TaskState::Skipped { elapsed }
        | TaskState::Cancelled { elapsed } => elapsed.and_then(|e| {
            let value = format_elapsed_always(e);
            (!value.is_empty()).then_some(value)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_pending_running_and_finished_shapes() {
        let tree = vec![
            TreeNode::Task(TaskItemState {
                id: "group".into(),
                label: "Checks".into(),
                state: TaskState::Pending,
                icon: TaskIcon::State,
                detail: None,
                progress: None,
                children: vec![
                    TaskItemState {
                        id: "a".into(),
                        label: "prod-a".into(),
                        state: TaskState::Succeeded {
                            elapsed: Some(Duration::from_secs(2)),
                        },
                        icon: TaskIcon::State,
                        detail: None,
                        progress: None,
                        children: vec![],
                    },
                    TaskItemState {
                        id: "b".into(),
                        label: "prod-b".into(),
                        state: TaskState::Failed {
                            elapsed: Some(Duration::from_secs(1)),
                        },
                        icon: TaskIcon::State,
                        detail: Some("boom".into()),
                        progress: None,
                        children: vec![],
                    },
                    TaskItemState {
                        id: "c".into(),
                        label: "prod-c".into(),
                        state: TaskState::Skipped { elapsed: None },
                        icon: TaskIcon::State,
                        detail: Some("skipped".into()),
                        progress: None,
                        children: vec![],
                    },
                ],
            }),
            TreeNode::Spacer,
            TreeNode::Text {
                text: "failed".into(),
                tone: TreeTextTone::Error,
            },
            TreeNode::LabeledText {
                label: "Env".into(),
                value: "prod".into(),
            },
        ];

        let lines = render_plain_lines(&tree);
        assert_eq!(
            lines,
            vec![
                "Checks…",
                "  ✔ prod-a  2.0s",
                "  ✘ prod-b  1.0s",
                "    boom",
                "  ○ prod-c… skipped",
                "",
                "failed",
                "Env prod",
            ]
        );
    }

    #[test]
    fn interrupt_cancels_running_tasks_and_adds_message() {
        let mut tree = vec![TreeNode::Task(TaskItemState {
            id: "deploy".into(),
            label: "Deploying".into(),
            state: TaskState::Running {
                started_at: Instant::now() - Duration::from_secs(5),
            },
            icon: TaskIcon::State,
            detail: None,
            progress: None,
            children: vec![TaskItemState {
                id: "starting".into(),
                label: "Starting".into(),
                state: TaskState::Running {
                    started_at: Instant::now() - Duration::from_secs(2),
                },
                icon: TaskIcon::State,
                detail: None,
                progress: None,
                children: vec![],
            }],
        })];
        append_interrupt_message(&mut tree, "Operation cancelled");

        let lines = render_plain_lines(&tree);
        assert_eq!(
            lines.last().map(String::as_str),
            Some("Operation cancelled")
        );
        assert!(lines.iter().any(|line| line.contains("○ Starting…")));
    }
}
