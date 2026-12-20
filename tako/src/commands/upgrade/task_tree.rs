use std::sync::{Arc, Mutex};
use tako_ui::{Outcome, TaskUpdate};

use crate::context::Ctx;
use crate::task_events::TaskDisplay;
use crate::ui::{TaskIcon, TaskItemState, TreeNode};

const UPGRADE_TASK_ID: &str = "cli-upgrade";

#[derive(Debug, Clone)]
pub(super) struct LocalUpgradeTaskState {
    pub(super) task: TaskItemState,
}

#[derive(Clone)]
pub(super) struct LocalUpgradeTask {
    state: Arc<Mutex<LocalUpgradeTaskState>>,
    display: TaskDisplay,
}

impl LocalUpgradeTask {
    pub(super) fn for_ctx(ctx: &Ctx, label: &str) -> Self {
        Self::build(label, |state| ctx.ui.tasks(|| build_tree(state)))
    }

    fn build(label: &str, display: impl FnOnce(&LocalUpgradeTaskState) -> TaskDisplay) -> Self {
        let task = TaskItemState::pending(UPGRADE_TASK_ID, label).with_icon(TaskIcon::State);
        let mut state = LocalUpgradeTaskState { task };
        let display = display(&state);
        display.send(&mut state.task, None, TaskUpdate::Start);
        display.redraw(|| build_tree(&state));
        Self {
            state: Arc::new(Mutex::new(state)),
            display,
        }
    }

    pub(super) fn succeed(&self, label: impl Into<String>) {
        self.finish(Outcome::Succeeded, label.into(), None);
    }

    pub(super) fn fail(&self, label: impl Into<String>, detail: impl Into<String>) {
        self.finish(Outcome::Failed, label.into(), Some(detail.into()));
    }

    fn finish(&self, outcome: Outcome, label: String, detail: Option<String>) {
        let mut state = self.state.lock().unwrap();
        self.display.send(
            &mut state.task,
            None,
            TaskUpdate::Finish {
                outcome,
                label: Some(label),
                detail,
            },
        );
        self.display.redraw(|| build_tree(&state));
        self.display.finalize();
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> LocalUpgradeTaskState {
        self.state.lock().unwrap().clone()
    }
}

pub(super) fn build_tree(state: &LocalUpgradeTaskState) -> Vec<TreeNode> {
    vec![TreeNode::Spacer, TreeNode::AccentTask(state.task.clone())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::TaskState;

    #[test]
    fn starts_with_blank_line_then_running_upgrade_task() {
        let task = LocalUpgradeTask::build("Upgrading", |_| TaskDisplay::Silent);
        let lines = crate::ui::render_plain_lines(&build_tree(&task.snapshot()));

        assert_eq!(lines.first().map(String::as_str), Some(""));
        assert_eq!(lines.get(1).map(String::as_str), Some("◧ Upgrading…"));
    }

    #[test]
    fn success_renames_upgrade_task() {
        let task = LocalUpgradeTask::build("Upgrading", |_| TaskDisplay::Silent);
        task.succeed("Upgraded to 0.0.0-258982c");

        let lines = crate::ui::render_plain_lines(&build_tree(&task.snapshot()));

        assert_eq!(lines.first().map(String::as_str), Some(""));
        assert!(
            lines
                .get(1)
                .is_some_and(|line| line.starts_with("✔ Upgraded to 0.0.0-258982c"))
        );
    }

    #[test]
    fn failure_keeps_detail_under_failed_task() {
        let task = LocalUpgradeTask::build("Upgrading", |_| TaskDisplay::Silent);
        task.fail("Upgrade failed", "download failed");

        let lines = crate::ui::render_plain_lines(&build_tree(&task.snapshot()));

        assert_eq!(lines.first().map(String::as_str), Some(""));
        assert!(
            lines
                .get(1)
                .is_some_and(|line| line.starts_with("✘ Upgrade failed"))
        );
        assert_eq!(lines.get(2).map(String::as_str), Some("  download failed"));
    }

    #[test]
    fn reports_renamed_failure_with_detail_in_one_event() {
        use crate::task_events::test_support::RecordingReporter;
        let recorder = Arc::new(RecordingReporter::default());
        let task =
            LocalUpgradeTask::build("Upgrading", |_| TaskDisplay::reporting(recorder.clone()));
        task.fail("Upgrade failed", "download failed");
        let events = recorder.take();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].label, "Upgrading");
        assert_eq!(events[1].label, "Upgrade failed");
        assert_eq!(events[1].detail.as_deref(), Some("download failed"));
        assert!(matches!(events[1].state, TaskState::Failed { .. }));
    }
}
