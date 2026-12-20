use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tako_ui::{Outcome, TaskUpdate};

use crate::context::Ctx;
use crate::task_events::TaskDisplay;
use crate::ui::{TaskIcon, TaskItemState, TaskState, TreeNode, TreeTextTone};

use super::format::{
    SummaryLine, format_build_plan_target_label, format_deploy_summary_lines_with_https_port,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ImageBuildGroup {
    pub(super) build_target_label: String,
    pub(super) target_labels: Vec<String>,
    pub(super) display_target_label: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct DeployTaskTreeState {
    pub(super) builds: Vec<TaskItemState>,
    pub(super) deploys: Vec<TaskItemState>,
    pub(super) success_lines: Vec<SummaryLine>,
    pub(super) summary_line: Option<(String, TreeTextTone)>,
}

#[derive(Clone)]
pub(super) struct DeployTaskTreeController {
    state: Arc<Mutex<DeployTaskTreeState>>,
    display: TaskDisplay,
}

/// The coordinator may return early between preflight and dispatch, for
/// example when provisioning a database. Workers do not own this guard.
pub(super) struct SetupGuard<'a>(Option<&'a DeployTaskTreeController>);

impl SetupGuard<'_> {
    pub(super) fn finish(mut self) {
        self.0 = None;
    }
}

impl Drop for SetupGuard<'_> {
    fn drop(&mut self) {
        if let Some(tree) = self.0 {
            tree.abort_incomplete();
        }
    }
}

impl DeployTaskTreeController {
    pub(super) fn guard_setup(&self) -> SetupGuard<'_> {
        SetupGuard(Some(self))
    }

    pub(super) fn is_live(&self) -> bool {
        self.display.is_live()
    }

    pub(super) fn for_ctx(
        ctx: &Ctx,
        server_names: &[String],
        build_groups: &[ImageBuildGroup],
    ) -> Self {
        Self::build(server_names, build_groups, |state| {
            ctx.ui.tasks(|| build_deploy_tree(state))
        })
    }

    #[cfg(test)]
    pub(super) fn new(server_names: &[String], build_groups: &[ImageBuildGroup]) -> Self {
        Self::build(server_names, build_groups, |_| TaskDisplay::Silent)
    }

    fn build(
        server_names: &[String],
        build_groups: &[ImageBuildGroup],
        display: impl FnOnce(&DeployTaskTreeState) -> TaskDisplay,
    ) -> Self {
        let state = DeployTaskTreeState {
            builds: build_groups
                .iter()
                .map(|group| {
                    let label = format_build_plan_target_label(group);
                    TaskItemState::pending(build_target_task_id(&label), label.clone())
                        .with_children(vec![
                            boxed_task(build_task_step_id(&label, "build-image"), "Build image"),
                            boxed_task(
                                build_task_step_id(&label, "package-image"),
                                "Prepare image transfer",
                            ),
                        ])
                })
                .collect(),
            deploys: server_names
                .iter()
                .map(|server_name| {
                    TaskItemState::pending(deploy_target_task_id(server_name), server_name.clone())
                        .with_children(vec![
                            boxed_task(deploy_task_step_id(server_name, "connecting"), "Preflight"),
                            boxed_task(deploy_task_step_id(server_name, "uploading"), "Uploading"),
                            boxed_task(deploy_task_step_id(server_name, "preparing"), "Preparing"),
                            boxed_task(deploy_task_step_id(server_name, "starting"), "Starting"),
                            boxed_task(
                                deploy_task_step_id(server_name, "finalizing"),
                                "Finalizing",
                            ),
                        ])
                })
                .collect(),
            success_lines: Vec::new(),
            summary_line: None,
        };
        Self {
            display: display(&state),
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub(super) fn fail_preflight_check(&self, server_name: &str, detail: impl Into<String>) {
        self.rename_deploy_step(server_name, "connecting", "Preflight failed");
        self.fail_deploy_step(server_name, "connecting", detail);
        self.fail_deploy_target_without_detail(server_name);
        self.cancel_pending_deploy_children(server_name);
    }

    pub(super) fn mark_build_step_running(&self, target_label: &str, step: &str) {
        self.mark_running_by_id(&build_target_task_id(target_label));
        self.mark_running_by_id(&build_task_step_id(target_label, step));
    }

    pub(super) fn succeed_build_step(
        &self,
        target_label: &str,
        step: &str,
        detail: Option<String>,
    ) {
        self.complete_by_id(
            &build_task_step_id(target_label, step),
            detail,
            Outcome::Succeeded,
        );
    }

    pub(super) fn fail_build_step(
        &self,
        target_label: &str,
        step: &str,
        detail: impl Into<String>,
    ) {
        self.complete_by_id(
            &build_task_step_id(target_label, step),
            Some(detail.into()),
            Outcome::Failed,
        );
    }

    pub(super) fn succeed_build_target(&self, target_label: &str, detail: Option<String>) {
        self.complete_by_id(
            &build_target_task_id(target_label),
            detail,
            Outcome::Succeeded,
        );
    }

    pub(super) fn mark_build_target_running(&self, target_label: &str) {
        self.mark_running_by_id(&build_target_task_id(target_label));
    }

    pub(super) fn fail_build_target(&self, target_label: &str, detail: impl Into<String>) {
        self.complete_by_id(
            &build_target_task_id(target_label),
            Some(detail.into()),
            Outcome::Failed,
        );
    }

    pub(super) fn fail_current_build_target(&self, detail: impl Into<String>) {
        let detail = detail.into();
        let mut state = self.state.lock().unwrap();
        // A step that already reported its own failure must not cause the
        // enclosing build error to mark a second target failed.
        if state
            .builds
            .iter()
            .any(|task| matches!(task.state, TaskState::Failed { .. }))
        {
            return;
        }
        let builds = &mut state.builds;
        let active = builds
            .iter()
            .position(|task| {
                task.children
                    .iter()
                    .any(|child| matches!(child.state, TaskState::Running { .. }))
            })
            .or_else(|| {
                builds.iter().position(|task| {
                    matches!(task.state, TaskState::Running { .. } | TaskState::Pending)
                })
            });
        if let Some(index) = active {
            let task = &mut builds[index];
            self.display
                .cancel_children(task, &task.label.clone(), false);
            self.display.send(
                task,
                None,
                TaskUpdate::finish(Outcome::Failed, Some(detail)),
            );
        }
        self.refresh_locked(&state);
    }

    pub(super) fn cancel_pending_build_children(&self, target_label: &str) {
        self.cancel_pending_children(&build_target_task_id(target_label));
    }

    pub(super) fn mark_deploy_step_running(&self, server_name: &str, step: &str) {
        self.mark_running_by_id(&deploy_target_task_id(server_name));
        self.mark_running_by_id(&deploy_task_step_id(server_name, step));
    }

    pub(super) fn succeed_deploy_step(
        &self,
        server_name: &str,
        step: &str,
        detail: Option<String>,
    ) {
        self.complete_by_id(
            &deploy_task_step_id(server_name, step),
            detail,
            Outcome::Succeeded,
        );
    }

    pub(super) fn skip_deploy_step(
        &self,
        server_name: &str,
        step: &str,
        detail: impl Into<String>,
    ) {
        self.complete_by_id(
            &deploy_task_step_id(server_name, step),
            Some(detail.into()),
            Outcome::Skipped,
        );
    }

    pub(super) fn fail_deploy_step(
        &self,
        server_name: &str,
        step: &str,
        detail: impl Into<String>,
    ) {
        self.complete_by_id(
            &deploy_task_step_id(server_name, step),
            Some(detail.into()),
            Outcome::Failed,
        );
    }

    /// Add a release-command sub-step under a server's `Preparing` task.
    /// `is_leader = true` shows the active "Running release command" row;
    /// `is_leader = false` shows the muted "Waiting for release command" row.
    pub(super) fn add_release_step(&self, server_name: &str, is_leader: bool) {
        let parent_id = deploy_task_step_id(server_name, "preparing");
        let child_id = deploy_task_step_id(server_name, "release");
        let label = if is_leader {
            "Running release command"
        } else {
            "Waiting for release command"
        };
        let mut state = self.state.lock().unwrap();
        let parent = find_task_mut(&mut state.deploys, &parent_id)
            .unwrap_or_else(|| panic!("missing preparing step for {server_name}"));
        if parent.find(&child_id).is_none() {
            parent.append_child(boxed_task(child_id, label));
        }
        self.refresh_locked(&state);
    }

    pub(super) fn mark_release_step_running(&self, server_name: &str) {
        self.mark_running_by_id(&deploy_task_step_id(server_name, "release"));
    }

    pub(super) fn succeed_release_step(&self, server_name: &str, is_leader: bool) {
        let label = if is_leader {
            "Release command completed"
        } else {
            "Waited for release command"
        };
        self.update_by_id(
            &deploy_task_step_id(server_name, "release"),
            TaskUpdate::Finish {
                outcome: Outcome::Succeeded,
                label: Some(label.into()),
                detail: None,
            },
        );
    }

    pub(super) fn fail_release_step(&self, server_name: &str, detail: impl Into<String>) {
        self.complete_by_id(
            &deploy_task_step_id(server_name, "release"),
            Some(detail.into()),
            Outcome::Failed,
        );
    }

    pub(super) fn cancel_release_step(&self, server_name: &str, reason: impl Into<String>) {
        self.complete_by_id(
            &deploy_task_step_id(server_name, "release"),
            Some(reason.into()),
            Outcome::Cancelled,
        );
    }

    pub(super) fn rename_deploy_step(&self, server_name: &str, step: &str, new_label: &str) {
        self.update_by_id(
            &deploy_task_step_id(server_name, step),
            TaskUpdate::Rename(new_label.into()),
        );
    }

    pub(super) fn succeed_deploy_target(&self, server_name: &str, detail: Option<String>) {
        self.complete_by_id(
            &deploy_target_task_id(server_name),
            detail,
            Outcome::Succeeded,
        );
    }

    /// Some failures (e.g. upload planning) happen outside a tracked step.
    pub(super) fn fail_unfinished_target(&self, server: &str, message: &str) {
        let mut state = self.state.lock().unwrap();
        let task = find_task_mut(&mut state.deploys, &deploy_target_task_id(server))
            .expect("known deploy target");
        if !matches!(task.state, TaskState::Running { .. } | TaskState::Pending) {
            return;
        }
        self.display.cancel_children(task, server, false);
        let detail = (!task.children.iter().any(has_failure)).then(|| message.to_owned());
        self.display
            .send(task, None, TaskUpdate::finish(Outcome::Failed, detail));
        self.refresh_locked(&state);
    }

    pub(super) fn fail_deploy_target_without_detail(&self, server_name: &str) {
        self.complete_by_id(&deploy_target_task_id(server_name), None, Outcome::Failed);
    }

    pub(super) fn cancel_pending_deploy_children(&self, server_name: &str) {
        self.cancel_pending_children(&deploy_target_task_id(server_name));
    }

    pub(super) fn abort_incomplete(&self) {
        let mut state = self.state.lock().unwrap();
        let DeployTaskTreeState {
            builds, deploys, ..
        } = &mut *state;
        for task in builds.iter_mut().chain(deploys) {
            self.display
                .cancel_children(task, &task.label.clone(), false);
            self.display
                .send(task, None, TaskUpdate::finish(Outcome::Cancelled, None));
        }
        self.refresh_locked(&state);
    }

    pub(super) fn set_success_summary(
        &self,
        version: &str,
        routes: &[String],
        https_port: Option<u16>,
    ) {
        let mut state = self.state.lock().unwrap();
        state.success_lines =
            format_deploy_summary_lines_with_https_port("Release", version, routes, https_port);
        self.refresh_locked(&state);
    }

    pub(super) fn set_error_summary(&self, summary: String) {
        let mut state = self.state.lock().unwrap();
        state.summary_line = Some((summary, TreeTextTone::Error));
        self.refresh_locked(&state);
    }

    pub(super) fn finalize(&self) {
        self.display.finalize();
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> DeployTaskTreeState {
        self.state.lock().unwrap().clone()
    }

    fn mark_running_by_id(&self, id: &str) {
        self.update_by_id(id, TaskUpdate::Start);
    }

    fn complete_by_id(&self, id: &str, detail: Option<String>, kind: Outcome) {
        self.update_by_id(id, TaskUpdate::finish(kind, detail));
    }

    fn cancel_pending_children(&self, parent_id: &str) {
        let mut state = self.state.lock().unwrap();
        let parent = find_task_mut_in_state(&mut state, parent_id)
            .unwrap_or_else(|| panic!("missing parent task {parent_id}"));
        self.display
            .cancel_children(parent, &parent.label.clone(), true);
        self.refresh_locked(&state);
    }

    fn update_by_id(&self, id: &str, update: TaskUpdate) {
        let mut state = self.state.lock().unwrap();
        let DeployTaskTreeState {
            builds, deploys, ..
        } = &mut *state;
        for root in builds.iter_mut().chain(deploys) {
            if root.id == id {
                self.display.send(root, None, update);
            } else if let Some(child) = find_task_mut(&mut root.children, id) {
                self.display.send(child, Some(&root.label), update);
            } else {
                continue;
            }
            self.refresh_locked(&state);
            return;
        }
        panic!("missing task {id}");
    }

    fn refresh_locked(&self, state: &DeployTaskTreeState) {
        self.display.redraw(|| build_deploy_tree(state));
    }
}

fn has_failure(task: &TaskItemState) -> bool {
    matches!(task.state, TaskState::Failed { .. }) || task.children.iter().any(has_failure)
}

pub(super) fn build_target_task_id(target_label: &str) -> String {
    format!("build:{target_label}")
}

pub(super) fn build_task_step_id(target_label: &str, step: &str) -> String {
    format!("build:{target_label}:{step}")
}

pub(super) fn deploy_target_task_id(server_name: &str) -> String {
    format!("deploy:{server_name}")
}

pub(super) fn deploy_task_step_id(server_name: &str, step: &str) -> String {
    format!("deploy:{server_name}:{step}")
}

/// Build the render tree from deploy state. This replaces the old UiNode-based
/// `build_deploy_task_tree_root`. Controllers call this via `refresh_locked()`.
pub(super) fn build_deploy_tree(state: &DeployTaskTreeState) -> Vec<TreeNode> {
    let mut tree = Vec::new();
    let has_deploys = !state.deploys.is_empty();

    // Build reporter
    match state.builds.as_slice() {
        [] => {}
        [build] => {
            let label = if matches!(build.state, TaskState::Succeeded { .. }) {
                "Built"
            } else {
                "Building"
            };
            tree.push(TreeNode::AccentTask(TaskItemState {
                id: build.id.clone(),
                label: label.to_string(),
                state: build.state.clone(),
                icon: TaskIcon::Box,
                detail: build.detail.clone(),
                progress: None,
                children: vec![],
            }));
            if has_deploys {
                tree.push(TreeNode::Spacer);
            }
        }
        builds => {
            let group_state = aggregate_group_state(builds);
            tree.push(TreeNode::Task(TaskItemState {
                id: "build-group".into(),
                label: "Building".into(),
                state: group_state,
                icon: TaskIcon::State,
                detail: None,
                progress: None,
                children: builds
                    .iter()
                    .map(|b| TaskItemState {
                        id: b.id.clone(),
                        label: b.label.clone(),
                        state: b.state.clone(),
                        icon: TaskIcon::Box,
                        detail: b.detail.clone(),
                        progress: None,
                        children: vec![],
                    })
                    .collect(),
            }));
            if has_deploys {
                tree.push(TreeNode::Spacer);
            }
        }
    }

    // Deploy groups
    for (index, deploy) in state.deploys.iter().enumerate() {
        let label = match &deploy.state {
            TaskState::Succeeded { .. } => format!("Deployed to {}", deploy.label),
            TaskState::Failed { .. } => format!("Deploy to {} failed", deploy.label),
            _ => format!("Deploying to {}", deploy.label),
        };
        tree.push(TreeNode::Task(TaskItemState {
            id: deploy.id.clone(),
            label,
            state: deploy.state.clone(),
            icon: deploy.icon,
            detail: deploy.detail.clone(),
            progress: None,
            children: deploy.children.clone(),
        }));
        if index + 1 < state.deploys.len() {
            tree.push(TreeNode::Spacer);
        }
    }

    if !state.success_lines.is_empty() {
        if !tree.is_empty() && !matches!(tree.last(), Some(TreeNode::Spacer)) {
            tree.push(TreeNode::Spacer);
        }
        let max_label_width = state
            .success_lines
            .iter()
            .map(|l| l.label.len())
            .max()
            .unwrap_or(0);
        for line in &state.success_lines {
            let padded_label = if line.label.is_empty() {
                " ".repeat(max_label_width)
            } else {
                format!("{:<width$}", line.label, width = max_label_width)
            };
            tree.push(TreeNode::LabeledText {
                label: padded_label,
                value: line.value.clone(),
            });
        }
    }

    if let Some((summary, tone)) = &state.summary_line {
        if !tree.is_empty() && !matches!(tree.last(), Some(TreeNode::Spacer)) {
            tree.push(TreeNode::Spacer);
        }
        tree.push(TreeNode::Text {
            text: summary.clone(),
            tone: tone.clone(),
        });
    }

    tree
}

fn boxed_task(id: impl Into<String>, label: impl Into<String>) -> TaskItemState {
    TaskItemState::pending(id, label).with_icon(TaskIcon::Box)
}

fn aggregate_group_state(tasks: &[TaskItemState]) -> TaskState {
    if let Some(started_at) = tasks.iter().find_map(|task| match &task.state {
        TaskState::Running { started_at } => Some(*started_at),
        _ => None,
    }) {
        return TaskState::Running { started_at };
    }

    if tasks
        .iter()
        .any(|task| matches!(task.state, TaskState::Failed { .. }))
    {
        return TaskState::Failed { elapsed: None };
    }

    let all_succeeded = tasks
        .iter()
        .all(|task| matches!(task.state, TaskState::Succeeded { .. }));

    if all_succeeded {
        TaskState::Succeeded { elapsed: None }
    } else {
        TaskState::Pending
    }
}

fn find_task_mut<'a>(tasks: &'a mut [TaskItemState], id: &str) -> Option<&'a mut TaskItemState> {
    tasks.iter_mut().find_map(|task| task.find_mut(id))
}

fn find_task_mut_in_state<'a>(
    state: &'a mut DeployTaskTreeState,
    id: &str,
) -> Option<&'a mut TaskItemState> {
    find_task_mut(&mut state.builds, id).or_else(|| find_task_mut(&mut state.deploys, id))
}

pub(super) fn build_image_target_groups(
    server_targets: &[(String, String)],
    shared_image: bool,
) -> Vec<ImageBuildGroup> {
    let unique_targets: Vec<String> = server_targets
        .iter()
        .map(|(_, target)| target.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if unique_targets.is_empty() {
        return Vec::new();
    }

    if shared_image {
        let build_target_label = unique_targets[0].clone();
        return vec![ImageBuildGroup {
            build_target_label,
            target_labels: unique_targets,
            display_target_label: None,
        }];
    }

    unique_targets
        .into_iter()
        .map(|label| ImageBuildGroup {
            build_target_label: label.clone(),
            target_labels: vec![label.clone()],
            display_target_label: Some(label),
        })
        .collect()
}

#[cfg(test)]
mod tests;
