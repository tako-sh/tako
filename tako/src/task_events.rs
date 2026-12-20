//! Task controllers own the state. Interactive terminals redraw a tree.
//! Other reporters receive only the tasks that have changed.

use std::sync::Arc;

use tako_ui::{
    PrettyReporter, Reporter, TaskEvent, TaskItemState, TaskState, TaskUpdate, TreeNode,
    mode::Progress,
};

use crate::context::Ui;
use crate::ui::TaskTreeSession;

#[derive(Clone)]
pub(crate) enum TaskDisplay {
    Live(TaskTreeSession),
    Events(Arc<dyn Reporter>),
    Silent,
}

impl Ui {
    pub(crate) fn tasks(&self, tree: impl FnOnce() -> Vec<TreeNode>) -> TaskDisplay {
        let plain = || TaskDisplay::reporting(Arc::new(PrettyReporter::new(std::io::stderr())));
        match self.mode.progress() {
            Progress::Live => TaskTreeSession::new(tree())
                .map(TaskDisplay::Live)
                .unwrap_or_else(|_| plain()),
            Progress::Trace => TaskDisplay::reporting(Arc::new(TraceReporter)),
            Progress::Plain => plain(),
            Progress::Silent => TaskDisplay::Silent,
        }
    }
}

impl TaskDisplay {
    pub(crate) fn reporting(reporter: Arc<dyn Reporter>) -> Self {
        Self::Events(reporter)
    }

    pub(crate) fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    pub(crate) fn send(&self, task: &mut TaskItemState, target: Option<&str>, update: TaskUpdate) {
        let reporter = match self {
            Self::Events(reporter) => Some(reporter.as_ref()),
            _ => None,
        };
        update.apply(task, target, reporter);
    }

    pub(crate) fn redraw(&self, tree: impl FnOnce() -> Vec<TreeNode>) {
        if let Self::Live(session) = self {
            session.set_tree(tree());
        }
    }

    pub(crate) fn cancel_children(
        &self,
        task: &mut TaskItemState,
        target: &str,
        pending_only: bool,
    ) {
        for child in &mut task.children {
            self.cancel_children(child, target, pending_only);
            if !pending_only || matches!(child.state, TaskState::Pending) {
                self.send(
                    child,
                    Some(target),
                    TaskUpdate::finish(tako_ui::Outcome::Cancelled, None),
                );
            }
        }
    }

    pub(crate) fn finalize(&self) {
        if let Self::Live(session) = self {
            session.finalize();
        }
    }
}

struct TraceReporter;

impl Reporter for TraceReporter {
    fn emit(&self, event: TaskEvent<'_>) {
        // The caller reports failures with their full error chain. Progress
        // fractions and pending work don't belong in a line-oriented log.
        if event.task.children.is_empty()
            && let TaskState::Succeeded { elapsed } = event.task.state
        {
            let label = &event.task.label;
            // ScopeFormat emits only the innermost scope, including when
            // the worker already runs inside its server's span.
            let _scope = event
                .target
                .map(|name| crate::output::scope(name).entered());
            crate::output::success_with_elapsed(label, elapsed.unwrap_or_default());
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct RecordingReporter {
        events: Mutex<Vec<TaskItemState>>,
    }

    impl RecordingReporter {
        pub(crate) fn take(&self) -> Vec<TaskItemState> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    impl Reporter for RecordingReporter {
        fn emit(&self, event: TaskEvent<'_>) {
            self.events.lock().unwrap().push(event.task.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::RecordingReporter;
    use super::*;
    use tako_ui::Outcome;

    #[test]
    fn repeated_progress_and_late_success_cannot_overwrite_failure() {
        let recorder = Arc::new(RecordingReporter::default());
        let display = TaskDisplay::reporting(recorder.clone());
        let mut task = TaskItemState::pending("build", "Build");
        for _ in 0..2 {
            display.send(&mut task, None, TaskUpdate::Start);
            display.send(
                &mut task,
                None,
                TaskUpdate::Progress {
                    fraction: 0.5,
                    detail: Some("compiling".into()),
                },
            );
        }
        let events = recorder.take();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].progress, Some(0.5));
        display.send(&mut task, None, TaskUpdate::finish(Outcome::Failed, None));
        display.send(
            &mut task,
            None,
            TaskUpdate::finish(Outcome::Succeeded, None),
        );
        assert!(matches!(task.state, TaskState::Failed { .. }));
        assert_eq!(recorder.take(), vec![task]);
    }
}
