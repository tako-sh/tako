//! A bounded, on-demand sample for an administrator reviewing network inventory.
//! Match tasks against installed deployments before reading any counters.
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tako_core::{Response, ServiceKind, ServiceSample, compose::ComposeServiceKind};

#[derive(Default)]
struct Inventory {
    projects: BTreeMap<String, String>,
    standalone: BTreeMap<String, String>,
    services: BTreeMap<String, BTreeMap<String, Workload>>,
}

struct Workload {
    kind: ServiceKind,
    tasks: Vec<Option<PathBuf>>,
}

impl Inventory {
    fn service(&mut self, app: String, name: String, kind: ServiceKind) -> &mut Workload {
        self.services
            .entry(app)
            .or_default()
            .entry(name)
            .or_insert_with(|| Workload {
                kind,
                tasks: vec![],
            })
    }

    fn observe(&mut self, task: &Value) -> Option<()> {
        let labels = &task["labels"];
        let workload = match labels["sh.tako.kind"].as_str()? {
            "compose" => {
                let id = self
                    .projects
                    .get(labels["sh.tako.compose.project"].as_str()?)?
                    .clone();
                let name = labels["sh.tako.compose.service"].as_str()?;
                // Dependencies without x-tako only appear in the runtime.
                self.service(id, name.to_owned(), ServiceKind::Dependency)
            }
            "http" | "worker" => {
                let id = self.standalone.get(labels["sh.tako.data"].as_str()?)?;
                self.services.get_mut(id)?.values_mut().next()?
            }
            _ => return None,
        };
        if task["running"] == true {
            workload.tasks.push(task_scope(task));
        }
        Some(())
    }

    fn sample(self) -> BTreeMap<String, Vec<ServiceSample>> {
        // All services share a sampling window, independent of replica count.
        let starts: BTreeMap<_, _> = self
            .services
            .values()
            .flat_map(|group| group.values())
            .flat_map(|workload| workload.tasks.iter().flatten())
            .filter_map(|path| Some((path.clone(), (usage(path)?, Instant::now()))))
            .collect();
        if !starts.is_empty() {
            std::thread::sleep(Duration::from_millis(500));
        }
        self.services
            .into_iter()
            .map(|(id, group)| {
                let items = group
                    .into_iter()
                    .map(|(name, workload)| {
                        let cpu_millis = total(&workload.tasks, |path| {
                            let (start, instant) = starts.get(path)?;
                            millicores(*start, usage(path)?, instant.elapsed())
                        });
                        let memory_bytes = total(&workload.tasks, |path| {
                            fs::read_to_string(path.join("memory.current"))
                                .ok()?
                                .trim()
                                .parse()
                                .ok()
                        });
                        ServiceSample {
                            name,
                            kind: workload.kind,
                            instances: workload.tasks.len() as u32,
                            cpu_millis,
                            memory_bytes,
                        }
                    })
                    .collect();
                (id, items)
            })
            .collect()
    }
}

fn total(tasks: &[Option<PathBuf>], read: impl Fn(&Path) -> Option<u64>) -> Option<u64> {
    if tasks.is_empty() {
        return None;
    }
    tasks
        .iter()
        .try_fold(0u64, |sum, path| sum.checked_add(read(path.as_deref()?)?))
}

fn usage(path: &Path) -> Option<u64> {
    fs::read_to_string(path.join("cpu.stat"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

fn millicores(start: u64, end: u64, elapsed: Duration) -> Option<u64> {
    (u128::from(end.checked_sub(start)?) * 1000)
        .checked_div(elapsed.as_micros())?
        .try_into()
        .ok()
}

fn task_scope(task: &Value) -> Option<PathBuf> {
    let pid = u32::try_from(task["pid"].as_u64()?).ok()?;
    scope(
        &fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?,
        task["id"].as_str()?,
    )
}

fn scope(membership: &str, id: &str) -> Option<PathBuf> {
    // A reused PID must never attribute another task's usage to this one.
    let groups = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))?;
    let expected = format!("tako-{id}.scope");
    let mut path = PathBuf::from("/sys/fs/cgroup");
    for part in groups.split('/') {
        if matches!(part, "" | "." | "..") {
            return None;
        }
        path.push(part);
        if part == expected {
            return Some(path);
        }
    }
    None
}

impl crate::ServerState {
    pub(crate) async fn service_inventory(&self) -> Response {
        let mut inventory = Inventory::default();
        for id in self.app_manager.list_apps() {
            let Some(app) = self.app_manager.get_app(&id) else {
                continue;
            };
            let Some((name, _)) = tako_core::split_deployment_app_id(&id) else {
                continue;
            };
            let data =
                crate::release::app_runtime_data_paths(&self.runtime_config().data_dir, &id).app;
            let config = app.config.read();
            if let Some(group) = &config.compose {
                inventory
                    .projects
                    .insert(tako_compose::production_project(&data), id.clone());
                for (name, service) in &group.services {
                    let kind = match service.kind() {
                        ComposeServiceKind::Http => ServiceKind::Http,
                        ComposeServiceKind::Tcp => ServiceKind::Tcp,
                        ComposeServiceKind::Worker => ServiceKind::Worker,
                    };
                    inventory.service(id.clone(), name.clone(), kind);
                }
            } else {
                inventory
                    .standalone
                    .insert(data.to_string_lossy().into_owned(), id.clone());
                inventory.service(id.clone(), name.into(), ServiceKind::Standalone);
            }
        }
        if inventory.services.is_empty() {
            return Response::ok(serde_json::json!({}));
        }
        let Ok(tasks) = tako_oci::client::list(&["sh.tako.managed=true".into()]).await else {
            return Response::error("Service inventory unavailable");
        };
        match tokio::task::spawn_blocking(move || {
            for task in tasks {
                inventory.observe(&task);
            }
            inventory.sample()
        })
        .await
        {
            Ok(samples) => Response::ok(samples),
            Err(_) => Response::error("Could not sample services"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requires_exact_task_scope_and_sums_only_complete_counters() {
        assert_eq!(
            scope("0::/user.slice/tako-a.scope/child", "a"),
            Some("/sys/fs/cgroup/user.slice/tako-a.scope".into())
        );
        assert!(scope("0::/tako-ab.scope", "a").is_none());
        assert!(scope("0::/../tako-a.scope", "a").is_none());
        assert_eq!(
            millicores(500, 750500, Duration::from_millis(500)),
            Some(1500)
        );
        assert_eq!(millicores(500, 40, Duration::from_millis(500)), None);
        assert_eq!(total(&[Some("x".into()), None], |_| Some(42)), None);
        assert_eq!(
            total(&[Some("x".into()), Some("y".into())], |_| Some(42)),
            Some(84)
        );
    }

    #[test]
    fn matches_known_projects_and_keeps_dependencies_and_idle_services() {
        let mut inventory = Inventory::default();
        inventory.projects.insert("p".into(), "web/dev".into());
        inventory.service("web/dev".into(), "api".into(), ServiceKind::Http);
        let mut task = json!({"running":true,"labels":{"sh.tako.kind":"compose","sh.tako.compose.project":"p","sh.tako.compose.service":"cache"}});
        inventory.observe(&task);
        task["labels"]["sh.tako.compose.project"] = json!("another");
        inventory.observe(&task);
        let samples = inventory.sample();
        let services = &samples["web/dev"];
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].instances, 0);
        assert_eq!(services[1].instances, 1);
        assert_eq!(services[1].kind, ServiceKind::Dependency);
        assert_eq!(services[1].memory_bytes, None);
    }
}
