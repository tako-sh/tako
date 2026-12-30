//! The runtime, its namespace owner and the reverse proxy have separate lifetimes.
//! Only the runtime holds image leases, controls the launcher and reconciles task bundles.
mod monitor;

use crate::{
    data_dir,
    images::{self, Image},
    network::{NetworkManager, NetworkState, PublishedPort},
    protocol::{self, Reply, Request},
    run_dir,
    spec::{self, Spec, install},
    task::Task,
    valid_id, volume_root,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    sync::{Mutex as Gate, RwLock, watch},
};

type Result<T> = std::result::Result<T, String>;
fn error(e: io::Error) -> String {
    e.to_string()
}

#[derive(Default)]
struct Inventory {
    tasks: HashMap<String, Arc<Instance>>,
    names: HashMap<String, String>,
    // Do not recycle a task slot or collect any image while its ownership
    // is uncertain. Other verified tasks can still be inspected and stopped.
    quarantine: HashMap<String, Quarantine>,
}

enum Quarantine {
    // A stopped or never-started task can still have mounts to clean up.
    Cleanup,
    Unrecovered(Option<BTreeMap<String, String>>),
}

fn matches_labels(labels: &BTreeMap<String, String>, filters: &[String]) -> bool {
    filters.iter().all(|filter| {
        filter
            .split_once('=')
            .is_some_and(|(key, value)| labels.get(key).is_some_and(|v| v == value))
    })
}

impl Inventory {
    // Reconciliation treats an empty list as permission to start a writer.
    // An unreadable record could own any of the requested volumes.
    fn matching(&self, filters: &[String]) -> Result<Vec<Arc<Instance>>> {
        if self.quarantine.values().any(|reason| match reason {
            Quarantine::Cleanup => false,
            Quarantine::Unrecovered(labels) => labels
                .as_ref()
                .is_none_or(|known| matches_labels(known, filters)),
        }) {
            return Err("Task inventory incomplete: reconcile quarantined tasks first".into());
        }
        Ok(self
            .tasks
            .values()
            .filter(|item| matches_labels(&item.record.spec.labels, filters))
            .cloned()
            .collect())
    }
}

struct Runtime {
    network: NetworkManager,
    inventory: Mutex<Inventory>,
    // A mount is protected first by this gate and then by its inventory record.
    installs: RwLock<()>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    spec: Spec,
    job: bool,
    image_id: String,
}

struct Instance {
    id: String,
    bundle: PathBuf,
    record: Record,
    image: Image,
    ip: std::net::Ipv4Addr,
    ports: Vec<PublishedPort>,
    task: Task,
    control: Gate<()>,
    lifecycle: watch::Sender<u64>,
    monitor: Mutex<monitor::State>,
}

// The runtime is already inside the rootless network namespace. Use the
// exact task IP and port from the forwarding lease, never a caller's address.
async fn probe_published_port(
    ip: std::net::Ipv4Addr,
    ports: &[PublishedPort],
    host_port: u16,
) -> bool {
    let Some(port) = ports.iter().find(|p| p.host == host_port && host_port != 0) else {
        return false;
    };
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect((ip, port.target))
        )
        .await,
        Ok(Ok(_))
    )
}

impl Instance {
    pub(super) fn bump_lifecycle(&self) {
        self.lifecycle
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn new(
        id: String,
        bundle: PathBuf,
        record: Record,
        image: Image,
        network: &NetworkState,
    ) -> Result<Arc<Self>> {
        let mut task = Task::new(
            bundle.clone(),
            id.clone(),
            record.job,
            record.spec.options.get("log-opt").map(String::as_str),
        )?;
        if record
            .spec
            .options
            .get("log-driver")
            .is_some_and(|v| v == "none")
        {
            task = task.with_disabled_logs();
        }
        if let Some(signal) = record
            .spec
            .options
            .get("stop-signal")
            .map(String::as_str)
            .or_else(|| image.config["StopSignal"].as_str())
            .filter(|s| !s.is_empty())
        {
            task = task.with_stop_signal(signal)?;
        }
        let (lifecycle, _) = watch::channel(0);
        Ok(Arc::new(Self {
            id,
            bundle,
            record,
            image,
            ip: network.ip,
            ports: network.ports.clone(),
            task,
            control: Gate::new(()),
            lifecycle,
            monitor: Mutex::default(),
        }))
    }

    fn inspect(&self) -> Value {
        let spec = &self.record.spec;
        let status = self.task.inspect();
        let backend = self.task.backend();
        let monitor = self.monitor.lock().unwrap();
        let state = if status.running {
            "running"
        } else if monitor.restarting {
            "restarting"
        } else if status.exit_code.is_some() {
            "exited"
        } else {
            "created"
        };
        let mounts=spec.mounts.iter().map(|m|json!({"kind":m.kind,"source":m.source,"target":m.target,"read_only":m.read_only})).collect::<Vec<_>>();
        json!({
            "id":self.id,"name":spec.name,"image":self.image.id,"labels":spec.labels,
            "pid":status.pid,"running":status.running,"started_at":status.started_at,
            "exit_code":status.exit_code.unwrap_or_default(),"state":state,
            "restart":spec.options.get("restart").map_or("no",String::as_str),"health":monitor.health,"restart_count":monitor.restarts,
            "stop_timeout":spec.options.get("stop-timeout").and_then(|s|s.parse::<u64>().ok()).unwrap_or(10),
            "mounts":mounts,"ports":self.ports,"runtime":backend,
        })
    }

    async fn start(self: &Arc<Self>) -> Result<()> {
        let _control = self.control.lock().await;
        if !self.bundle.join("record.json").is_file() {
            return Err("Task is being removed".into());
        }
        self.bump_lifecycle();
        self.start_monitored().await
    }

    async fn stop(&self, grace: u64) -> Result<()> {
        let _control = self.control.lock().await;
        self.bump_lifecycle();
        self.cancel_monitor()?;
        self.task.stop(Duration::from_secs(grace)).await
    }
}

fn private(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(error)?;
    let stat = path.symlink_metadata().map_err(error)?;
    if !stat.is_dir()
        || stat.uid() != rustix::process::geteuid().as_raw()
        || stat.mode() & 0o077 != 0
    {
        return Err(format!("Insecure runtime directory {}", path.display()));
    }
    Ok(())
}

fn save(bundle: &Path, record: &Record) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(bundle).map_err(error)?;
    file.write_all(&serde_json::to_vec(record).map_err(|_| "Invalid service record")?)
        .map_err(error)?;
    file.persist(bundle.join("record.json"))
        .map_err(|e| error(e.error))?;
    Ok(())
}

impl Runtime {
    fn find(&self, id: &str) -> Option<Arc<Instance>> {
        self.inventory.lock().unwrap().tasks.get(id).cloned()
    }

    fn task(&self, id: &str) -> Result<Arc<Instance>> {
        self.find(id).ok_or_else(|| "No such task".to_string())
    }

    fn snapshot(&self) -> Vec<Arc<Instance>> {
        self.inventory
            .lock()
            .unwrap()
            .tasks
            .values()
            .cloned()
            .collect()
    }

    async fn clean(&self, id: &str, bundle: &Path) -> Result<()> {
        self.network.remove(id).await?;
        let dir = bundle.to_owned();
        tokio::task::spawn_blocking(move || spec::cleanup(&dir))
            .await
            .map_err(|_| "OCI writable layer cleanup failed")??;
        // Never recurse into a live rootfs mount. Only tear down our own bundle.
        if bundle.join("rootfs").exists() {
            fs::remove_dir(bundle.join("rootfs")).map_err(error)?;
        }
        let logs = data_dir().join("logs").join(id);
        if let Err(e) = fs::remove_dir_all(logs)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(error(e));
        }
        fs::remove_dir_all(bundle).map_err(error)
    }

    fn release_name(inv: &mut Inventory, name: &str, id: &str) {
        if inv.names.get(name).is_some_and(|owner| owner == id) {
            inv.names.remove(name);
        }
    }

    fn quarantine(&self, id: &str, bundle: &Path, reason: Quarantine) {
        let name = fs::read_to_string(bundle.join("name")).ok();
        let mut inv = self.inventory.lock().unwrap();
        if let Some(name) = name {
            inv.names.entry(name).or_insert_with(|| id.to_owned());
        }
        inv.quarantine.insert(id.to_owned(), reason);
    }

    async fn remove(&self, id: &str) -> Result<()> {
        let Some(item) = self.find(id) else {
            return Ok(());
        };
        let _control = item.control.lock().await;
        if self.find(id).is_none() {
            return Ok(());
        }
        item.bump_lifecycle();
        item.cancel_monitor()?;
        item.task.remove().await?;
        let record = item.bundle.join("record.json");
        if record.exists() {
            fs::remove_file(record).map_err(error)?;
        }
        if let Err(error) = self.clean(id, &item.bundle).await {
            self.quarantine(id, &item.bundle, Quarantine::Cleanup);
            return Err(error);
        }
        let mut inv = self.inventory.lock().unwrap();
        inv.tasks.remove(id);
        Self::release_name(&mut inv, &item.record.spec.name, id);
        inv.quarantine.remove(id);
        Ok(())
    }

    async fn commit_install(&self, id: &str) -> Result<()> {
        let item = self.task(id)?;
        let _control = item.control.lock().await;
        let scope = item
            .record
            .spec
            .option("tako-install-cache")
            .ok_or("Not an installer")?;
        let status = item.task.inspect();
        if !item.record.job || status.running || status.exit_code != Some(0) {
            return Err("Installation did not finish successfully".into());
        }
        item.bump_lifecycle();
        item.cancel_monitor()?;
        item.task.remove().await?;
        // After this point recovery can discard the bundle, never restart it.
        // The normal Remove request still owns network, logs and name cleanup.
        fs::remove_file(item.bundle.join("record.json")).map_err(error)?;
        let _guard = self.installs.read().await;
        let service = item.clone();
        let scope = scope.to_owned();
        tokio::task::spawn_blocking(move || {
            install::commit(&service.bundle, &service.id, &service.image.id, &scope)
        })
        .await
        .map_err(|_| "OCI installation failed")?
    }

    async fn gc_installs(&self, keys: Vec<String>) -> Result<tempfile::TempDir> {
        let _guard = self.installs.write().await;
        let mut pins = install::Pins::default();
        pins.prepared.extend(keys);
        {
            let inventory = self.inventory.lock().unwrap();
            if !inventory.quarantine.is_empty() {
                return Err("Installation collection suspended for unreconciled tasks".into());
            }
            for item in inventory.tasks.values() {
                pins.pin(&item.id, &item.record.spec);
            }
        }
        tokio::task::spawn_blocking(move || pins.retire(&data_dir()))
            .await
            .map_err(|_| "OCI installation collection failed")?
    }

    // An installer can outlive a crashed proxy. Its usual deadline is ten
    // minutes. Bound each sweep and leave other one-shot commands alone.
    async fn reap_installers(&self) {
        let expired: Vec<_> = self
            .snapshot()
            .into_iter()
            .filter(|item| item.record.job && install::abandoned(&item.bundle, &item.record.spec))
            .take(4)
            .map(|item| item.id.clone())
            .collect();
        for id in expired {
            if let Err(e) = self.remove(&id).await {
                tracing::warn!(%id,%e,"Could not remove abandoned installation job");
            }
        }
    }

    async fn create(&self, service: crate::service::Service) -> Result<String> {
        let job = service.job;
        let spec = spec::Spec::try_from(service)?;
        if spec.labels.get("sh.tako.managed").map(String::as_str) != Some("true") {
            return Err("Unmanaged container request".into());
        }
        let installer = spec.option("tako-install-cache").is_some();
        let mut _mount_guard = None;
        let image = images::resolve(&spec.image)?;
        let mut entropy = [0; 32];
        io::Read::read_exact(
            &mut fs::File::open("/dev/urandom").map_err(error)?,
            &mut entropy,
        )
        .map_err(error)?;
        let id = hex::encode(entropy);
        let name = spec.name.clone();
        let bundle = run_dir().join("tasks").join(&id);
        {
            let mut inv = self.inventory.lock().unwrap();
            if inv.names.contains_key(&name) {
                return Err("Container name already in use".into());
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&bundle)
                .map_err(error)?;
            inv.names.insert(name.clone(), id.clone());
        }
        let result = async {
            // Store the reservation independently of the record. Even a
            // damaged record cannot make a live worker name available again.
            fs::write(bundle.join("name"), &name).map_err(error)?;
            let network = self.network.setup(&id, &spec.network).await?;
            if installer || spec.option("tako-prepared").is_some() {
                _mount_guard = Some(self.installs.read().await);
            }
            let record = Record {
                spec,
                job,
                image_id: image.id.clone(),
            };
            let item = Instance::new(id.clone(), bundle.clone(), record, image, &network)?;
            let service = item.clone();
            tokio::task::spawn_blocking(move || {
                spec::prepare(
                    &service.record.spec,
                    &service.id,
                    &service.bundle,
                    &service.image,
                    &network,
                )?;
                save(&service.bundle, &service.record)
            })
            .await
            .map_err(|_| "OCI preparation failed")??;
            self.inventory
                .lock()
                .unwrap()
                .tasks
                .insert(id.clone(), item);
            Ok(id.clone())
        }
        .await;
        if result.is_err() {
            match self.clean(&id, &bundle).await {
                Ok(()) => {
                    let mut inv = self.inventory.lock().unwrap();
                    Self::release_name(&mut inv, &name, &id);
                }
                Err(e) => {
                    tracing::error!(%id,%e,"Incomplete OCI rollback");
                    self.quarantine(&id, &bundle, Quarantine::Cleanup);
                }
            }
        }
        result
    }

    async fn recover_task(&self, id: &str, bundle: &Path) -> Result<()> {
        private(bundle)?;
        let bytes = match fs::read(bundle.join("record.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if bundle.join("states").join(id).try_exists().map_err(error)?
                    || bundle.join("pid").try_exists().map_err(error)?
                {
                    return Err("Task state without an ownership record".into());
                }
                if let Err(err) = self.clean(id, bundle).await {
                    tracing::error!(%id,%err,"Incomplete OCI cleanup");
                    self.quarantine(id, bundle, Quarantine::Cleanup);
                }
                return Ok(());
            }
            Err(e) => return Err(error(e)),
        };
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| "Invalid task record")?;
        {
            let mut inv = self.inventory.lock().unwrap();
            if inv.names.contains_key(&record.spec.name) {
                return Err("Duplicate task name".into());
            }
            inv.names.insert(record.spec.name.clone(), id.to_owned());
        }
        let image = images::resolve(&record.image_id)?;
        let network = self.network.restore(id).await?;
        let item = Instance::new(id.to_owned(), bundle.to_owned(), record, image, &network)?;
        let status = item.task.adopt().await?;
        item.recover_monitor(&status)?;

        self.inventory
            .lock()
            .unwrap()
            .tasks
            .insert(id.to_owned(), item);
        Ok(())
    }

    async fn recover(&self) -> Result<()> {
        let tasks = run_dir().join("tasks");
        for entry in fs::read_dir(&tasks).map_err(error)? {
            let dir = entry.map_err(error)?;
            let Some(id) = dir.file_name().into_string().ok().filter(|s| valid_id(s)) else {
                tracing::error!("Unexpected entry in runtime task directory");
                continue;
            };
            if !dir.file_type().map_err(error)?.is_dir() {
                continue;
            }
            let bundle = dir.path();
            if let Err(err) = self.recover_task(&id, &bundle).await {
                tracing::error!(%id,%err,"Quarantined task. Inspect its state before retrying recovery");
                let labels = fs::read(bundle.join("record.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
                    .map(|record| record.spec.labels);
                self.quarantine(&id, &bundle, Quarantine::Unrecovered(labels));
            }
        }
        // XDG_RUNTIME_DIR disappears on host reboot. Never sweep persistent volumes.
        for kind in ["writable", "logs"] {
            for dir in fs::read_dir(data_dir().join(kind)).map_err(error)? {
                let dir = dir.map_err(error)?;
                let name = dir.file_name();
                if name.to_str().is_some_and(|id| {
                    valid_id(id) || kind == "writable" && id.starts_with(".retired-")
                }) && !tasks.join(name).try_exists().map_err(error)?
                    && let Err(e) = fs::remove_dir_all(dir.path())
                {
                    tracing::warn!(%e,"Could not reclaim stale task directory");
                }
            }
        }
        Ok(())
    }

    async fn handle(&self, request: Request) -> Reply {
        {
            let inventory = self.inventory.lock().unwrap();
            match &request {
                Request::Evict(_) | Request::Gc(_) if !inventory.quarantine.is_empty() => {
                    return Err("Image collection suspended for unreconciled tasks".into());
                }
                Request::Inspect(id) | Request::Remove(id) | Request::Stop(id, _)
                    if inventory.quarantine.contains_key(id) =>
                {
                    return Err("Task recovery incomplete".into());
                }
                _ => (),
            }
        }
        match request {
            Request::CheckRuntimeWithTcp => {
                return Ok(Value::String("tako-run".into()));
            }
            Request::Create(service) => {
                return self.create(*service).await.map(Value::String);
            }
            Request::Start(id) => self.task(&id)?.start().await?,
            Request::Wait(id) => return self.task(&id)?.task.wait().await.map(Value::from),
            Request::Terminate(id) => self.task(&id)?.task.terminate()?,
            Request::Stop(id, grace) => {
                if let Some(item) = self.find(&id) {
                    item.stop(grace).await?
                }
            }
            Request::Remove(id) => self.remove(&id).await?,
            Request::Inspect(id) => {
                return Ok(self.find(&id).map_or(Value::Null, |item| item.inspect()));
            }
            Request::ProbeTcp { id, host_port } => {
                let item = self.task(&id)?;
                let (ip, ports, pid, mut lifecycle) = {
                    let _control = item.control.lock().await;
                    if !self
                        .find(&id)
                        .is_some_and(|current| Arc::ptr_eq(&current, &item))
                    {
                        return Ok(Value::Bool(false));
                    }
                    let status = item.task.inspect();
                    if !status.running {
                        return Ok(Value::Bool(false));
                    }
                    (
                        item.ip,
                        item.ports.clone(),
                        status.pid,
                        item.lifecycle.subscribe(),
                    )
                };
                let version = *lifecycle.borrow();
                let ready = tokio::select! {
                    ready = probe_published_port(ip, &ports, host_port) => ready,
                    _ = lifecycle.changed() => false,
                };
                if !ready {
                    return Ok(Value::Bool(false));
                }
                let _control = item.control.lock().await;
                let current = self
                    .find(&id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &item));
                let status = item.task.inspect();
                return Ok(Value::Bool(
                    current
                        && *lifecycle.borrow() == version
                        && status.running
                        && status.pid == pid,
                ));
            }
            Request::List(labels) => {
                let tasks = self.inventory.lock().unwrap().matching(&labels)?;
                return Ok(Value::Array(
                    tasks.iter().map(|item| item.inspect()).collect(),
                ));
            }
            Request::Import(path, id) => {
                return images::import_archive(&path, &id).await.map(Value::String);
            }
            Request::Pull(reference, platform) => {
                return images::pull(&reference, platform.as_deref())
                    .await
                    .map(Value::String);
            }
            Request::Tag(source, alias) => images::tag(&source, &alias).await?,
            Request::Image(reference) => return images::inspect(&reference).await,
            Request::Evict(reference) => images::remove(&reference, &self.pins()).await?,
            Request::Gc(mut pins) => {
                pins.extend(self.pins());
                images::gc(&pins).await?
            }
            Request::CommitInstall(id) => self.commit_install(&id).await?,
            Request::HasInstall { key, image, scope } => {
                let image = images::resolve(&image)?;
                let _guard = self.installs.read().await;
                return install::present(&data_dir(), &key, &image.id, &scope).map(Value::Bool);
            }
            Request::Exec(id, args, input, seconds) => {
                if !(1..=6 * 3600).contains(&seconds) {
                    return Err("Invalid exec deadline".into());
                }
                let result = self
                    .task(&id)?
                    .task
                    .run_exec(&args, input, Duration::from_secs(seconds))
                    .await?;
                return Ok(
                    json!({"exit_code":result.status.code().unwrap_or(-1),"stdout":String::from_utf8_lossy(&result.stdout),"stderr":String::from_utf8_lossy(&result.stderr)}),
                );
            }
            Request::Assets(..) | Request::GcInstalls(_) => unreachable!(),
        }
        Ok(Value::Null)
    }

    fn pins(&self) -> Vec<String> {
        self.snapshot()
            .iter()
            .flat_map(|i| [i.image.id.clone(), i.record.spec.image.clone()])
            .collect()
    }

    async fn connection(&self, mut stream: UnixStream) -> io::Result<()> {
        protocol::check_peer(&stream)?;
        let request = tokio::time::timeout(
            Duration::from_secs(10),
            protocol::receive::<Request>(&mut stream),
        )
        .await??;
        if let Request::GcInstalls(pins) = request {
            let trash = match self.gc_installs(pins).await {
                Ok(trash) => trash,
                Err(e) => return protocol::send(&mut stream, &Reply::Err(e)).await,
            };
            // The proxy holds its publication lock until the reply. Unlink
            // retired contents after releasing it, even if the proxy exits.
            let sent = protocol::send(&mut stream, &Reply::Ok(Value::Null)).await;
            if let Err(e) = tokio::task::spawn_blocking(move || trash.close()).await? {
                tracing::warn!(%e, "Could not reclaim retired installation files");
            }
            self.reap_installers().await;
            return sent;
        }
        if let Request::Assets(reference, source) = request {
            match images::copy_assets(&reference, &source).await {
                Ok(file) => {
                    protocol::send(&mut stream, &Reply::Ok(json!(file.metadata()?.len()))).await?;
                    tokio::io::copy(&mut tokio::fs::File::from_std(file), &mut stream).await?;
                }
                Err(e) => protocol::send(&mut stream, &Reply::Err(e)).await?,
            }
            return Ok(());
        }
        // Drop abandoned observers promptly. Mutations run to completion even
        // if the proxy is upgraded while writing the reply.
        let response = if matches!(request, Request::Wait(_)) {
            tokio::select! {response=self.handle(request)=>response,_=stream.read_u8()=>return Ok(())}
        } else {
            self.handle(request).await
        };
        protocol::send(&mut stream, &response).await
    }
}

pub async fn serve() -> Result<()> {
    let root = run_dir();
    let mapping = fs::read_to_string("/proc/self/uid_map").map_err(error)?;
    let mut fields = mapping.split_whitespace();
    if !rustix::process::geteuid().is_root()
        || fields.next() != Some("0")
        || fields.next().is_none_or(|s| s == "0")
        || fields.next() != Some("1")
    {
        return Err("Runtime requires a mapped rootless user namespace".into());
    }
    private(&root)?;
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("control.lock"))
        .map_err(error)?;
    lock.try_lock().map_err(|_| "Runtime is already running")?;
    for path in [
        root.join("tasks"),
        data_dir(),
        volume_root(),
        data_dir().join("writable"),
        data_dir().join("prepared"),
        data_dir().join("install-cache"),
        data_dir().join("logs"),
    ] {
        private(&path)?
    }
    crate::task::preflight().await?;
    let runtime = Arc::new(Runtime {
        network: NetworkManager::new(root.clone())?,
        inventory: Mutex::default(),
        installs: RwLock::new(()),
    });
    runtime.recover().await?;
    let path = root.join("control.sock");
    if path.exists() {
        fs::remove_file(&path).map_err(error)?;
    }
    let listener = UnixListener::bind(&path).map_err(error)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(error)?;
    loop {
        let (stream, _) = listener.accept().await.map_err(error)?;
        let runtime = runtime.clone();
        tokio::spawn(async move {
            let _ = runtime.connection(stream).await;
        });
    }
}

#[test]
fn quarantined_writer_is_never_reported_as_absent() {
    let mut inv = Inventory::default();
    let writer = [
        "sh.tako.kind=system".into(),
        "sh.tako.service=postgres".into(),
    ];
    let unrelated = ["sh.tako.service=broker".into()];
    inv.quarantine.insert(
        "writer".into(),
        Quarantine::Unrecovered(Some(BTreeMap::from([
            ("sh.tako.kind".into(), "system".into()),
            ("sh.tako.service".into(), "postgres".into()),
        ]))),
    );
    assert!(inv.matching(&writer).is_err());
    assert!(inv.matching(&[]).is_err());
    assert!(inv.matching(&unrelated).unwrap().is_empty());
    inv.quarantine
        .insert("unknown".into(), Quarantine::Unrecovered(None));
    assert!(inv.matching(&unrelated).is_err());
    inv.quarantine.clear();
    inv.quarantine.insert("stopped".into(), Quarantine::Cleanup);
    assert!(inv.matching(&[]).unwrap().is_empty());
    assert!(inv.matching(&writer).unwrap().is_empty());
}

#[cfg(test)]
mod tcp_readiness_tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn readiness_tracks_the_task_even_while_the_host_listener_stays_open() {
        let ip = Ipv4Addr::LOCALHOST;
        let forwarder = TcpListener::bind((ip, 0)).await.unwrap();
        let task = TcpListener::bind((ip, 0)).await.unwrap();
        let host = forwarder.local_addr().unwrap().port();
        let target = task.local_addr().unwrap().port();
        let ports = [PublishedPort {
            host,
            target,
            peer_address: None,
        }];
        assert!(probe_published_port(ip, &ports, host).await);
        assert!(!probe_published_port(ip, &ports, target).await);
        drop(task);
        assert!(TcpStream::connect((ip, host)).await.is_ok());
        assert!(!probe_published_port(ip, &ports, host).await);
    }
}
