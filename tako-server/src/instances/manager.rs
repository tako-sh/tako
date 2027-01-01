use crate::socket::{InstanceState, ProjectState};
use dashmap::DashMap;
use parking_lot::RwLock;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

use super::{
    InstanceError, InstanceEvent, Project, ProjectConfig, Spawner, register_app_logger,
    spawn_app_logger, unregister_app_logger,
};

/// Manages all projects
pub struct ProjectManager {
    pub(crate) agent: Option<PathBuf>,
    /// All registered projects
    projects: DashMap<String, Arc<Project>>,
    /// Instance spawner
    spawner: Arc<Spawner>,
    /// Event channel sender
    event_tx: mpsc::Sender<InstanceEvent>,
    /// Event channel receiver (for the manager loop)
    event_rx: RwLock<Option<mpsc::Receiver<InstanceEvent>>>,
    /// Server data directory (for project log paths)
    data_dir: PathBuf,
}

impl ProjectManager {
    pub fn new(data_dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        Self {
            projects: DashMap::new(),
            agent: None,
            spawner: Arc::new(Spawner::new().with_data_dir(data_dir.clone())),
            event_tx: tx,
            event_rx: RwLock::new(Some(rx)),
            data_dir,
        }
    }

    /// Take the event receiver (can only be called once)
    pub fn take_event_receiver(&self) -> Option<mpsc::Receiver<InstanceEvent>> {
        self.event_rx.write().take()
    }

    /// Register a new project
    pub fn register_project(&self, config: ProjectConfig) -> Arc<Project> {
        let project = self.prepare_project(config);
        self.publish_project(&project);
        project
    }

    pub(crate) fn prepare_project(&self, config: ProjectConfig) -> Arc<Project> {
        let name = config.deployment_id();
        let log_dir = self.data_dir.join("apps").join(&name).join("logs");
        let log_handle = if self.agent.is_some() {
            super::logger::noop_log_handle()
        } else {
            spawn_app_logger(&name, log_dir)
        };
        Arc::new(Project::new(config, self.event_tx.clone(), log_handle))
    }

    pub(crate) fn publish_project(&self, project: &Arc<Project>) {
        let name = project.name();
        register_app_logger(&name, project.log_handle.clone());
        self.projects.insert(name, project.clone());
    }

    /// Get a project by name
    pub fn get_project(&self, name: &str) -> Option<Arc<Project>> {
        self.projects.get(name).map(|entry| entry.value().clone())
    }

    /// Remove a project
    pub fn remove_project(&self, name: &str) -> Option<Arc<Project>> {
        let removed = self.projects.remove(name).map(|(_, v)| v);
        if removed.is_some() {
            unregister_app_logger(name);
        }
        removed
    }

    /// List all project names
    pub fn list_projects(&self) -> Vec<String> {
        self.projects
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Start a project (spawn minimum instances)
    pub async fn restore_project(&self, name: &str, cold_start: bool) -> Result<(), InstanceError> {
        let project = self
            .get_project(name)
            .ok_or_else(|| InstanceError::AppNotFound(name.to_string()))?;

        let _lifecycle = project.lifecycle_gate.write().await;
        let config = project.config.read().clone();
        if matches!(config.launch, super::ProjectLaunch::Container { .. }) {
            self.spawner
                .adopt_http(&project, &config, cold_start)
                .await?;
        }
        self.start_locked(&project, cold_start).await
    }

    /// Caller must hold the project's lifecycle write guard.
    pub(crate) async fn start_project_locked(
        &self,
        project: &Arc<Project>,
    ) -> Result<(), InstanceError> {
        self.start_locked(project, false).await
    }

    async fn start_locked(
        &self,
        project: &Arc<Project>,
        cold_start: bool,
    ) -> Result<(), InstanceError> {
        let min_instances = project.config.read().min_instances;
        project.set_state(if project.config.read().stopped {
            ProjectState::Stopped
        } else {
            ProjectState::Running
        });

        if project.config.read().compose.is_some() {
            return self.spawner.reconcile_compose(project, cold_start).await;
        }

        let skip_http = {
            let config = project.config.read();
            config.stopped || config.observe_http
        };
        if skip_http {
            return Ok(());
        }
        for _ in project.get_instances().len() as u32..min_instances {
            let instance = project.allocate_instance();
            if let Err(error) = self.spawner.spawn(project, instance.clone()).await {
                let _ = instance.kill().await;
                project.remove_instance(&instance.id);
                return Err(error);
            }
        }

        Ok(())
    }

    /// Stop a project (kill all instances)
    pub async fn stop_project(&self, name: &str) -> Result<(), InstanceError> {
        let project = self
            .get_project(name)
            .ok_or_else(|| InstanceError::AppNotFound(name.to_string()))?;

        let _lifecycle = project.lifecycle_gate.write().await;
        self.stop_project_locked(&project).await
    }

    /// Caller must hold the project's lifecycle write guard.
    pub(crate) async fn stop_project_locked(
        &self,
        project: &Arc<Project>,
    ) -> Result<(), InstanceError> {
        project.set_state(ProjectState::Stopped);
        project.stop_compose_logs();

        let compose_config = project.config.read().clone();
        let compose = if compose_config.compose.is_some() {
            Some(
                crate::compose_runtime::for_config(&compose_config)
                    .map_err(InstanceError::HealthCheckFailed)?,
            )
        } else {
            None
        };

        // Kill all instances
        let instances = project.get_instances();
        for instance in instances {
            project.set_instance_state(&instance, InstanceState::Draining);
            instance.kill().await.map_err(InstanceError::StopError)?;
            project.remove_instance(&instance.id);
        }

        if let Some(compose) = compose {
            compose
                .stop()
                .await
                .map_err(InstanceError::HealthCheckFailed)?;
        }

        Ok(())
    }

    /// Relinquish ownership without changing the retiring proxy's routing.
    pub(crate) fn detach_containers(&self) {
        for project in self.projects.iter() {
            for instance in project.get_instances() {
                instance.detach_containers();
            }
        }
    }

    /// Close local observers only after the proxy has finished serving.
    #[cfg(test)]
    pub async fn shutdown_all(&self) {
        let projects: Vec<(String, Arc<Project>)> = self
            .projects
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();

        for (name, project) in projects {
            project.set_state(ProjectState::Stopped);
            project.stop_compose_logs();
            for instance in project.get_instances() {
                project.set_instance_state(&instance, InstanceState::Draining);
                // Detached replicas belong to the deployment, not this process.
                instance.detach_containers();
                if let Err(error) = instance.kill().await {
                    tracing::warn!(
                        project = %name,
                        instance = %instance.id,
                        "Failed to stop instance during server shutdown: {error}"
                    );
                }
                project.remove_instance(&instance.id);
            }
        }
    }

    /// Get spawner for external use
    pub fn spawner(&self) -> Arc<Spawner> {
        self.spawner.clone()
    }
}
