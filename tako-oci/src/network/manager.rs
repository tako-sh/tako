use super::{
    NetworkSpec, owner,
    plan::{self, Lease, NetworkState},
    ports,
};
use crate::namespaces;
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    net::SocketAddrV4,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixDatagram},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use tokio::{sync::Mutex, task::JoinSet};

/// One writer serializes shared bridge, nftables and Aardvark mutations.
/// Blocking namespace helpers run outside the async executor.
#[derive(Clone)]
pub struct NetworkManager(Arc<Mutex<Manager>>);

struct Manager {
    root: PathBuf,
    leases: HashMap<String, Lease>,
    active: HashMap<String, JoinSet<()>>,
}

fn err(e: io::Error) -> String {
    e.to_string()
}

fn check_id(id: &str) -> Result<(), String> {
    if id.len() != 64 || !id.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')) {
        return Err("Invalid network task ID".into());
    }
    Ok(())
}

fn mounted(path: &Path) -> bool {
    rustix::fs::statfs(path).is_ok_and(|s| s.f_type == libc::NSFS_MAGIC)
}

// Netavark 1.x errors if teardown runs before the first veth was created,
// or if the previous teardown removed it just before a supervisor crash.
// An incomplete journal can be discarded only after establishing that the
// namespace is empty and no DNS entry can direct traffic to its address.
fn detached(root: &Path, ns: &Path, id: &str) -> Result<bool, String> {
    let mut command = Command::new("ip");
    namespaces::attach(
        &mut command,
        namespaces::NamespaceSet::net_path(ns).map_err(err)?,
    );
    let output = command.args(["-j", "link", "show"]).output().map_err(err)?;
    if !output.status.success() {
        return Ok(false);
    }
    let links: Vec<serde_json::Value> =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    if links.len() != 1 || links[0]["ifname"] != "lo" {
        return Ok(false);
    }
    no_dns_entry(root.join("netavark/aardvark-dns"), id)
}

fn no_dns_entry(dir: PathBuf, id: &str) -> Result<bool, String> {
    if !dir.try_exists().map_err(err)? {
        return Ok(true);
    }
    for entry in fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        if !entry.file_type().map_err(err)?.is_file()
            || fs::read_to_string(entry.path())
                .map_err(err)?
                .lines()
                .any(|line| line.split_ascii_whitespace().next() == Some(id))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn relay(lease: &Lease) -> Result<(), String> {
    if let Some(id) = &lease.native {
        let addr = SocketAddr::from_abstract_name(format!("tako-private-{id}")).map_err(err)?;
        UnixDatagram::unbound()
            .and_then(|s| s.connect_addr(&addr))
            .map_err(|e| format!("Private service relay unavailable: {e}"))?;
    }
    Ok(())
}

fn command(command: &mut Command) -> Result<Vec<u8>, String> {
    let output = command.output().map_err(err)?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let detail = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "Network helper failed ({}): {} {}",
            output.status,
            message.trim(),
            detail.trim()
        ));
    }
    Ok(output.stdout)
}

fn helper(name: &str) -> Result<PathBuf, String> {
    [
        "/usr/lib/podman",
        "/usr/libexec/podman",
        "/usr/bin",
        "/usr/local/bin",
    ]
    .iter()
    .map(|base| Path::new(base).join(name))
    .find(|exe| exe.is_file())
    .ok_or_else(|| format!("Missing {name} executable"))
}

fn netavark(root: &Path, action: &str, lease: &Lease) -> Result<(), String> {
    if lease.request.is_null() {
        // Use the same short-lived namespace creator as a connected task.
        // Never attach a veth or register an isolated worker with DNS.
        if action == "setup" {
            let mut child = Command::new("/usr/bin/true");
            namespaces::attach_new_net(&mut child, &lease.state.namespace).map_err(err)?;
            command(&mut child)?;
        }
        return Ok(());
    }
    // Keep the same serialized request for setup and teardown, even after
    // recovery. No image settings, container environment or secrets enter it.
    let dir = lease
        .state
        .namespace
        .parent()
        .ok_or("Invalid task namespace")?;
    let mut process = Command::new("timeout");
    if action == "setup" {
        namespaces::attach_new_net(&mut process, &lease.state.namespace).map_err(err)?;
    }
    let output = command(
        process
            .args(["-k", "5", "30"])
            .arg(helper("netavark")?)
            .args(["--rootless=true", "--firewall-driver=nftables", "--config"])
            .arg(root.join("netavark"))
            .arg("--aardvark-binary")
            .arg(helper("aardvark-dns")?)
            .arg("--file")
            .arg(dir.join("request.json"))
            .arg(action)
            .arg(&lease.state.namespace),
    )?;
    if action == "setup" {
        lease.verify_setup(&output)?;
    }
    Ok(())
}

impl NetworkManager {
    pub fn new(root: PathBuf) -> Result<Self, String> {
        owner::private_dir(&root).map_err(err)?;
        if owner::owner_netns(&root).map_err(err)?
            != fs::read_link("/proc/self/ns/net").map_err(err)?
            || !rustix::process::geteuid().is_root()
            || fs::read_to_string("/proc/self/uid_map")
                .map_err(err)?
                .split_whitespace()
                .nth(1)
                == Some("0")
        {
            return Err("Runtime must join the managed rootless network namespace".into());
        }
        let dir = root.join("networks");
        owner::private_dir(&dir).map_err(err)?;
        owner::private_dir(&root.join("netavark")).map_err(err)?;
        let mut leases = HashMap::new();
        for entry in fs::read_dir(&dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            let id = entry
                .file_name()
                .into_string()
                .map_err(|_| "Invalid network lease")?;
            check_id(&id)?;
            let task = entry.path();
            owner::private_dir(&task).map_err(err)?;
            let lease = task.join("lease.json");
            if !lease.try_exists().map_err(err)? {
                // The journal is written before any namespace operation.
                if mounted(&task.join("netns")) {
                    return Err(format!("Untracked task network {id}"));
                }
                fs::remove_dir_all(task).map_err(err)?;
                continue;
            }
            let lease: Lease = serde_json::from_reader(File::open(lease).map_err(err)?)
                .map_err(|e| e.to_string())?;
            if lease.state.namespace != task.join("netns") || lease.request["container_id"] != id {
                return Err("Wrong network lease identity".into());
            }
            leases.insert(id, lease);
        }
        Ok(Self(Arc::new(Mutex::new(Manager {
            root,
            leases,
            active: HashMap::new(),
        }))))
    }

    async fn run<T: Send + 'static>(
        &self,
        id: &str,
        op: impl FnOnce(&mut Manager, &str) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        check_id(id)?;
        let id = id.to_owned();
        // Queue concurrent cold starts without consuming a blocking thread per waiter.
        let mut manager = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || op(&mut manager, &id))
            .await
            .map_err(|e| e.to_string())?
    }

    pub async fn setup(&self, id: &str, spec: &NetworkSpec) -> Result<NetworkState, String> {
        let spec = spec.clone();
        self.run(id, move |m, id| m.setup(id, &spec)).await
    }

    pub async fn restore(&self, id: &str) -> Result<NetworkState, String> {
        self.run(id, Manager::restore).await
    }

    pub async fn remove(&self, id: &str) -> Result<(), String> {
        self.run(id, Manager::remove).await
    }
}

fn reserve(root: &Path, id: &str, state: &mut NetworkState) -> Result<Vec<ports::Route>, String> {
    let mut routes = Vec::new();
    for (slot, port) in state.ports.iter_mut().enumerate() {
        if port.target == 0 {
            return Err("Invalid task HTTP port".into());
        }
        let socket = ports::reserve_at(
            root,
            id,
            slot.try_into().map_err(|_| "Too many published ports")?,
            port.host,
            port.peer_address,
        )
        .map_err(err)?;
        port.host = socket.local_addr().map_err(err)?.port();
        routes.push((socket, SocketAddrV4::new(state.ip, port.target)));
    }
    Ok(routes)
}

impl Manager {
    fn setup(&mut self, id: &str, spec: &NetworkSpec) -> Result<NetworkState, String> {
        if self.leases.contains_key(id) {
            return self.restore(id);
        }
        let dir = self.root.join("networks").join(id);
        let mut lease = plan::build(id, spec, dir.join("netns"), &self.leases)?;
        relay(&lease)?;
        owner::private_dir(&dir).map_err(err)?;
        let result = (|| {
            let routes = reserve(&self.root, id, &mut lease.state)?;
            // Serialize each document into one write. The network gate is
            // shared by all starts and File otherwise writes every JSON token.
            let journal = serde_json::to_vec(&lease).map_err(|e| e.to_string())?;
            let request = serde_json::to_vec(&lease.request).map_err(|e| e.to_string())?;
            fs::write(dir.join("lease.tmp"), journal).map_err(err)?;
            fs::write(dir.join("request.json"), request).map_err(err)?;
            fs::rename(dir.join("lease.tmp"), dir.join("lease.json")).map_err(err)?;
            let ns = &lease.state.namespace;
            File::create_new(ns).map_err(err)?;
            netavark(&self.root, "setup", &lease)?;
            if !mounted(ns) {
                return Err("Task namespace did not persist".into());
            }
            let listeners = ports::forward(routes).map_err(err)?;
            fs::write(
                dir.join("ready.tmp"),
                fs::metadata(ns).map_err(err)?.ino().to_string(),
            )
            .map_err(err)?;
            fs::rename(dir.join("ready.tmp"), dir.join("ready")).map_err(err)?;
            self.active.insert(id.to_owned(), listeners);
            Ok(lease.state.clone())
        })();
        self.leases.insert(id.to_owned(), lease);
        if let Err(error) = result {
            return match self.remove(id) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(format!("{error}. Network cleanup: {cleanup}")),
            };
        }
        result
    }

    fn restore(&mut self, id: &str) -> Result<NetworkState, String> {
        let mut state = self
            .leases
            .get(id)
            .ok_or("No task network lease")?
            .state
            .clone();
        if !mounted(&state.namespace)
            || fs::read_to_string(state.namespace.with_file_name("ready")).map_err(err)?
                != fs::metadata(&state.namespace)
                    .map_err(err)?
                    .ino()
                    .to_string()
        {
            return Err("Missing or incomplete task network namespace".into());
        }
        // The private relay is owned by the proxy. It may be restarting while
        // existing tasks are adopted. Isolation rules remain in the owner.
        if !self.active.contains_key(id) {
            let routes = reserve(&self.root, id, &mut state)?;
            self.active
                .insert(id.to_owned(), ports::forward(routes).map_err(err)?);
        }
        Ok(state)
    }

    fn remove(&mut self, id: &str) -> Result<(), String> {
        if let Some(mut listeners) = self.active.remove(id) {
            tokio::runtime::Handle::current().block_on(listeners.shutdown());
        }
        // A crash can happen between the first reservation and publication
        // of the lease. Release is idempotent even for an unknown task.
        if self
            .leases
            .get(id)
            .is_none_or(|l| !l.state.ports.is_empty())
        {
            ports::release(&self.root, id).map_err(err)?;
        }
        let Some(lease) = self.leases.get(id) else {
            return Ok(());
        };
        let ns = &lease.state.namespace;
        if mounted(ns) {
            let marker = ns.with_file_name("ready");
            let complete = marker.try_exists().map_err(err)?;
            if complete {
                let inode = fs::metadata(ns).map_err(err)?.ino();
                if fs::read_to_string(&marker).map_err(err)? != inode.to_string() {
                    return Err("Task namespace identity changed during cleanup".into());
                }
                fs::remove_file(marker).map_err(err)?;
            }
            if let Err(e) = netavark(&self.root, "teardown", lease)
                && (complete || !detached(&self.root, ns, id)?)
            {
                return Err(e);
            }
            rustix::mount::unmount(ns, rustix::mount::UnmountFlags::empty())
                .map_err(|e| e.to_string())?;
        }
        let dir = self.root.join("networks").join(id);
        fs::remove_dir_all(&dir).map_err(err)?;
        self.leases.remove(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_cleanup_must_not_release_an_address_still_in_dns() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("aardvark-dns");
        let id = "e".repeat(64);
        assert!(no_dns_entry(dir.clone(), &id).unwrap());
        fs::create_dir(&dir).unwrap();
        let network = dir.join("test");
        fs::write(&network, format!("10.128.1.1\n{id} 10.128.1.2  web\n")).unwrap();
        assert!(!no_dns_entry(dir.clone(), &id).unwrap());
        fs::write(&network, "10.128.1.1\n").unwrap();
        assert!(no_dns_entry(dir, &id).unwrap());
    }
}
