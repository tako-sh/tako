use super::WorkflowManager;
use crate::supervisor::detached::{APP, BUILD, remove, scope};
use std::collections::HashMap;
use std::time::Duration;
use tako_compose::detached::{self, Container};

#[derive(Default)]
pub(super) struct Pending {
    pub(super) workers: Vec<Container>,
    pub(super) exclusive: bool,
}

impl WorkflowManager {
    /// Called only by an authoritative server, before restoring its apps.
    /// A standby must never compete with the primary for another observer's workers.
    pub async fn reconcile_workers(
        &self,
        active: &HashMap<String, String>,
        exclusive: bool,
    ) -> Result<(), String> {
        let containers = detached::list(&scope(&self.data_dir)).await?;
        let mut pending = HashMap::<String, Pending>::new();
        for container in containers {
            let Some(app) = container.labels.get(APP) else {
                continue;
            };
            if self.is_running(app) {
                // An in-process promotion may already have installed this app.
                continue;
            }
            if container.running
                && active
                    .get(app)
                    .is_some_and(|build| Some(build) == container.labels.get(BUILD))
            {
                let candidates = pending.entry(app.clone()).or_default();
                candidates.exclusive = exclusive;
                candidates.workers.push(container);
            } else if exclusive {
                remove(container.id, 10).await;
            }
        }
        *self.pending_workers.lock() = pending;
        Ok(())
    }

    pub(super) fn take_workers(&self, app: &str) -> Pending {
        self.pending_workers.lock().remove(app).unwrap_or_default()
    }

    /// Release observation without signalling detached containers. The next
    /// server independently checks the durable revision and launch fingerprint.
    pub fn detach_workers(&self) {
        self.pending_workers.lock().clear();
        self.draining_workers.lock().clear();
        for entry in self.apps.read().values() {
            entry.supervisor.detach();
        }
        for retired in self.retired.lock().iter() {
            retired.supervisor.detach();
        }
    }

    pub async fn detach_all(&self) {
        self.detach_workers();
        self.shutdown_all(Duration::ZERO).await;
    }
}
