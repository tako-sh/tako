use crate::socket::{AppState, InstanceState};
use dashmap::DashMap;
use parking_lot::RwLock;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

use super::{
    App, AppConfig, InstanceError, InstanceEvent, Spawner, register_app_logger, spawn_app_logger,
    unregister_app_logger,
};

/// Manages all apps
pub struct AppManager {
    /// All registered apps
    apps: DashMap<String, Arc<App>>,
    /// Instance spawner
    spawner: Arc<Spawner>,
    /// Event channel sender
    event_tx: mpsc::Sender<InstanceEvent>,
    /// Event channel receiver (for the manager loop)
    event_rx: RwLock<Option<mpsc::Receiver<InstanceEvent>>>,
    /// Server data directory (for app log paths)
    data_dir: PathBuf,
}

impl AppManager {
    pub fn new(data_dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        Self {
            apps: DashMap::new(),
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

    /// Register a new app
    pub fn register_app(&self, config: AppConfig) -> Arc<App> {
        let app = self.prepare_app(config);
        self.publish_app(&app);
        app
    }

    pub(crate) fn prepare_app(&self, config: AppConfig) -> Arc<App> {
        let name = config.deployment_id();
        let log_dir = self.data_dir.join("apps").join(&name).join("logs");
        let log_handle = spawn_app_logger(&name, log_dir);
        Arc::new(App::new(config, self.event_tx.clone(), log_handle))
    }

    pub(crate) fn publish_app(&self, app: &Arc<App>) {
        let name = app.name();
        register_app_logger(&name, app.log_handle.clone());
        self.apps.insert(name, app.clone());
    }

    /// Get an app by name
    pub fn get_app(&self, name: &str) -> Option<Arc<App>> {
        self.apps.get(name).map(|entry| entry.value().clone())
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// Remove an app
    pub fn remove_app(&self, name: &str) -> Option<Arc<App>> {
        let removed = self.apps.remove(name).map(|(_, v)| v);
        if removed.is_some() {
            unregister_app_logger(name);
        }
        removed
    }

    /// List all app names
    pub fn list_apps(&self) -> Vec<String> {
        self.apps.iter().map(|entry| entry.key().clone()).collect()
    }

    /// Start an app (spawn minimum instances)
    pub async fn restore_app(&self, name: &str, cold_start: bool) -> Result<(), InstanceError> {
        let app = self
            .get_app(name)
            .ok_or_else(|| InstanceError::AppNotFound(name.to_string()))?;

        let _lifecycle = app.lifecycle_gate.write().await;
        let config = app.config.read().clone();
        if matches!(config.launch, super::AppLaunch::Container { .. }) {
            self.spawner.adopt_http(&app, &config, cold_start).await?;
        }
        self.start_locked(&app, cold_start).await
    }

    /// Caller must hold the app's lifecycle write guard.
    pub(crate) async fn start_app_locked(&self, app: &Arc<App>) -> Result<(), InstanceError> {
        self.start_locked(app, false).await
    }

    async fn start_locked(&self, app: &Arc<App>, cold_start: bool) -> Result<(), InstanceError> {
        let min_instances = app.config.read().min_instances;
        app.set_state(if app.config.read().stopped {
            AppState::Stopped
        } else {
            AppState::Running
        });

        if app.config.read().compose.is_some() {
            return self.spawner.reconcile_compose(app, cold_start).await;
        }

        let skip_http = {
            let config = app.config.read();
            config.stopped || config.observe_http
        };
        if skip_http {
            return Ok(());
        }
        for _ in app.get_instances().len() as u32..min_instances {
            let instance = app.allocate_instance();
            self.spawner.spawn(app, instance).await?;
        }

        Ok(())
    }

    /// Stop an app (kill all instances)
    pub async fn stop_app(&self, name: &str) -> Result<(), InstanceError> {
        let app = self
            .get_app(name)
            .ok_or_else(|| InstanceError::AppNotFound(name.to_string()))?;

        let _lifecycle = app.lifecycle_gate.write().await;
        self.stop_app_locked(&app).await
    }

    /// Caller must hold the app's lifecycle write guard.
    pub(crate) async fn stop_app_locked(&self, app: &Arc<App>) -> Result<(), InstanceError> {
        app.set_state(AppState::Stopped);
        app.stop_compose_logs();

        let compose_config = app.config.read().clone();
        let compose = if compose_config.compose.is_some() {
            Some(
                crate::compose_runtime::for_config(&compose_config)
                    .map_err(InstanceError::HealthCheckFailed)?,
            )
        } else {
            None
        };

        // Kill all instances
        let instances = app.get_instances();
        for instance in instances {
            app.set_instance_state(&instance, InstanceState::Draining);
            instance.kill().await.map_err(InstanceError::StopError)?;
            app.remove_instance(&instance.id);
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
        for app in self.apps.iter() {
            for instance in app.get_instances() {
                instance.detach_containers();
            }
        }
    }

    /// Close local observers only after the proxy has finished serving.
    pub async fn shutdown_all(&self) {
        let apps: Vec<(String, Arc<App>)> = self
            .apps
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();

        for (name, app) in apps {
            app.set_state(AppState::Stopped);
            app.stop_compose_logs();
            for instance in app.get_instances() {
                app.set_instance_state(&instance, InstanceState::Draining);
                // Detached replicas belong to the deployment, not this process.
                instance.detach_containers();
                if let Err(error) = instance.kill().await {
                    tracing::warn!(
                        app = %name,
                        instance = %instance.id,
                        "Failed to stop instance during server shutdown: {error}"
                    );
                }
                app.remove_instance(&instance.id);
            }
        }
    }

    /// Get spawner for external use
    pub fn spawner(&self) -> Arc<Spawner> {
        self.spawner.clone()
    }
}
