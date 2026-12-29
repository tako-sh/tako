//! A bounded, on-demand sample for an administrator reviewing network inventory.
//! Match tasks against installed deployments before reading any counters.
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tako_core::{
    Response, ServiceInventory, ServiceKind, ServiceSample, SystemSample, SystemService,
    compose::ComposeServiceKind,
};

#[derive(Default)]
struct Inventory {
    projects: BTreeMap<String, String>,
    standalone: BTreeMap<String, String>,
    services: BTreeMap<String, BTreeMap<String, Workload>>,
    system: BTreeMap<SystemService, Vec<Option<PathBuf>>>,
}

struct Workload {
    dependencies: BTreeSet<String>,
    kind: ServiceKind,
    tasks: Vec<Option<PathBuf>>,
}

impl Inventory {
    fn service(&mut self, project: String, name: String, kind: ServiceKind) -> &mut Workload {
        self.services
            .entry(project)
            .or_default()
            .entry(name)
            .or_insert_with(|| Workload {
                dependencies: BTreeSet::new(),
                kind,
                tasks: vec![],
            })
    }

    fn observe(&mut self, task: &Value) -> Option<()> {
        let labels = &task["labels"];
        let workload = match labels["sh.tako.kind"].as_str()? {
            "system" => {
                let service = match labels["sh.tako.service"].as_str()? {
                    "postgres" => SystemService::Postgres,
                    "etcd" => SystemService::Etcd,
                    "broker" => SystemService::Broker,
                    _ => return None,
                };
                let tasks = self.system.entry(service).or_default();
                if task["running"] == true {
                    tasks.push(task_scope(task));
                }
                return Some(());
            }
            "compose" => {
                let id = self
                    .projects
                    .get(labels["sh.tako.compose.project"].as_str()?)?
                    .clone();
                let name = labels["sh.tako.compose.service"].as_str()?;
                // Dependencies without x-tako only appear in the runtime.
                let service = self.service(id, name.to_owned(), ServiceKind::Dependency);
                if task["running"] == true
                    && let Some(raw) = labels["sh.tako.compose.dependencies"].as_str()
                    && let Ok(deps) = serde_json::from_str::<BTreeMap<String, Value>>(raw)
                {
                    service.dependencies.extend(deps.into_keys());
                }
                service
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

    // The external HA profile runs on the host's Docker engine. Never give
    // tako-server access to the privileged Docker socket. Its root-owned
    // timer exports only the three known role / container / PID triples.
    fn observe_database_cluster(&mut self) {
        if std::env::var_os("TAKO_POSTGRES_URL").is_none() {
            return;
        }
        let file = Path::new("/run/tako-postgres/containers");
        let Ok(meta) = fs::symlink_metadata(file) else {
            return;
        };
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file()
            || meta.uid() != 0
            || meta.mode() & 0o022 != 0
            || meta.len() > 1024
            || !meta
                .modified()
                .ok()
                .and_then(|stamp| stamp.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(150))
        {
            return;
        }
        let Ok(snapshot) = fs::read_to_string(file) else {
            return;
        };
        for row in snapshot.lines() {
            let mut parts = row.split_whitespace();
            let role = match parts.next() {
                Some("postgres") => SystemService::Postgres,
                Some("etcd") => SystemService::Etcd,
                Some("router") => SystemService::PostgresRouter,
                _ => continue,
            };
            let Some(id) = parts.next() else { continue };
            let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if id.len() != 64
                || !id.bytes().all(|b| b.is_ascii_hexdigit())
                || parts.next().is_some()
            {
                continue;
            }
            let tasks = self.system.entry(role).or_default();
            if pid != 0
                && let Ok(membership) = fs::read_to_string(format!("/proc/{pid}/cgroup"))
                && let Some(path) = docker_scope(&membership, id)
            {
                tasks.push(Some(path));
            }
        }
    }

    fn sample(self) -> ServiceInventory {
        // All services share a sampling window, independent of replica count.
        let starts: BTreeMap<_, _> = self
            .services
            .values()
            .flat_map(|group| group.values())
            .map(|workload| &workload.tasks)
            .chain(self.system.values())
            .flat_map(|tasks| tasks.iter().flatten())
            .filter_map(|path| Some((path.clone(), (usage(path)?, Instant::now()))))
            .collect();
        if !starts.is_empty() {
            std::thread::sleep(Duration::from_millis(500));
        }
        let measure = |tasks: &[Option<PathBuf>]| {
            let cpu_millis = total(tasks, |path| {
                let (start, instant) = starts.get(path)?;
                millicores(*start, usage(path)?, instant.elapsed())
            });
            let memory_bytes = total(tasks, |path| {
                fs::read_to_string(path.join("memory.current"))
                    .ok()?
                    .trim()
                    .parse()
                    .ok()
            });
            (tasks.len() as u32, cpu_millis, memory_bytes)
        };
        let system = Some({
            self.system
                .into_iter()
                .map(|(name, tasks)| {
                    let (instances, cpu_millis, memory_bytes) = measure(&tasks);
                    SystemSample {
                        name,
                        instances,
                        cpu_millis,
                        memory_bytes,
                    }
                })
                .collect()
        });
        let projects = self
            .services
            .into_iter()
            .map(|(id, group)| {
                // Never export an unrelated name from a stale task label.
                let names: BTreeSet<_> = group.keys().cloned().collect();
                let items = group
                    .into_iter()
                    .map(|(name, workload)| {
                        let (instances, cpu_millis, memory_bytes) = measure(&workload.tasks);
                        ServiceSample {
                            kind: workload.kind,
                            depends_on: workload
                                .dependencies
                                .into_iter()
                                .filter(|dep| dep != &name && names.contains(dep))
                                .collect(),
                            name,
                            instances,
                            cpu_millis,
                            memory_bytes,
                        }
                    })
                    .collect();
                (id, items)
            })
            .collect();
        ServiceInventory { projects, system }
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

fn docker_scope(membership: &str, id: &str) -> Option<PathBuf> {
    match_scope(membership, &[format!("docker-{id}.scope"), id.to_owned()])
}

fn scope(membership: &str, id: &str) -> Option<PathBuf> {
    match_scope(membership, &[format!("tako-{id}.scope")])
}

fn match_scope(membership: &str, expected: &[String]) -> Option<PathBuf> {
    // A reused PID must never attribute another task's usage to this one.
    let groups = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))?;
    let mut path = PathBuf::from("/sys/fs/cgroup");
    for part in groups.split('/') {
        if matches!(part, "" | "." | "..") {
            return None;
        }
        path.push(part);
        if expected.iter().any(|scope| scope == part) {
            return Some(path);
        }
    }
    None
}

impl crate::ServerState {
    pub(crate) async fn service_inventory(&self) -> Response {
        let mut inventory = Inventory::default();
        for id in self.project_manager.list_projects() {
            let Some(project) = self.project_manager.get_project(&id) else {
                continue;
            };
            let Some((name, _)) = tako_core::split_project_deployment_id(&id) else {
                continue;
            };
            let data =
                crate::release::app_runtime_data_paths(&self.runtime_config().data_dir, &id).app;
            let config = project.config.read();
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
        let Ok(tasks) = tako_oci::client::list(&["sh.tako.managed=true".into()]).await else {
            return Response::error("Service inventory unavailable");
        };
        match tokio::task::spawn_blocking(move || {
            for task in tasks {
                inventory.observe(&task);
            }
            inventory.observe_database_cluster();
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
        assert_eq!(
            docker_scope("0::/system.slice/docker-abc.scope", "abc"),
            Some("/sys/fs/cgroup/system.slice/docker-abc.scope".into())
        );
        assert!(docker_scope("0::/docker/abc", "ab").is_none());
        assert!(docker_scope("0::/docker/abc", "abc").is_some());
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
    fn reads_cgroup_v2_counters_for_all_instances() {
        let mut inventory = Inventory::default();
        let workload = inventory.service("web/dev".into(), "web".into(), ServiceKind::Standalone);
        let root = tempfile::tempdir().unwrap();
        for (name, memory) in [("first", "40"), ("second", "60")] {
            let path = root.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("cpu.stat"), "usage_usec 7000\nuser_usec 2000\n").unwrap();
            fs::write(path.join("memory.current"), memory).unwrap();
            workload.tasks.push(Some(path));
        }
        let samples = inventory.sample().projects;
        let web = &samples["web/dev"][0];
        assert_eq!(web.instances, 2);
        assert_eq!(web.cpu_millis, Some(0));
        assert_eq!(web.memory_bytes, Some(100));
    }

    #[test]
    fn system_only_hosts_report_local_writers_and_skip_jobs() {
        let mut inventory = Inventory::default();
        for role in [
            "postgres",
            "initdb",
            "pg_dump",
            "etcd",
            "broker",
            "broker-source",
        ] {
            inventory.observe(
                &json!({"running":true,"labels":{"sh.tako.kind":"system","sh.tako.service":role}}),
            );
        }
        let report = inventory.sample();
        assert!(report.projects.is_empty());
        let services = report.system.unwrap();
        assert_eq!(services.len(), 3);
        assert_eq!(services[0].name, SystemService::Postgres);
        assert_eq!(services[1].name, SystemService::Etcd);
        assert_eq!(services[2].name, SystemService::Broker);
        assert!(
            services
                .iter()
                .all(|s| s.instances == 1 && s.cpu_millis.is_none())
        );
        assert!(Inventory::default().sample().system.unwrap().is_empty());
    }

    #[test]
    fn matches_known_projects_and_keeps_dependencies_and_idle_services() {
        let mut inventory = Inventory::default();
        inventory.projects.insert("p".into(), "web/dev".into());
        inventory.service("web/dev".into(), "api".into(), ServiceKind::Http);
        let mut task = json!({"running":true,"labels":{"sh.tako.kind":"compose","sh.tako.compose.project":"p","sh.tako.compose.service":"cache"}});
        task["labels"]["sh.tako.compose.dependencies"] =
            json!(r#"{"api":"started","stale":"started","cache":"started"}"#);
        inventory.observe(&task);
        task["labels"]["sh.tako.compose.project"] = json!("another");
        inventory.observe(&task);
        let samples = inventory.sample().projects;
        let services = &samples["web/dev"];
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].instances, 0);
        assert_eq!(services[1].instances, 1);
        assert_eq!(services[1].kind, ServiceKind::Dependency);
        assert_eq!(services[1].depends_on, ["api"]);
        assert_eq!(services[1].memory_bytes, None);
    }
}
