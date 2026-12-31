use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tako_network::{
    DeviceKind, EnrollmentRequest, LocalDeviceKeys, NetworkPublicProfile, PendingApprovalProfile,
    RegistrySnapshot, RequestId,
};

use crate::config::{LocalNetwork, LocalNetworks};

pub(crate) mod client;
pub(crate) mod databases;
pub(crate) mod diagnose;
pub(crate) mod identity;
pub(crate) mod local_access;
pub(crate) mod records;
pub(crate) mod revocation;
pub(crate) mod secrets;
pub(crate) mod server_access;
pub(crate) mod ssh_session;
pub(crate) mod ssh_tunnel;
pub(crate) mod state;
pub(crate) mod transport;
pub(crate) mod wireguard;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Profile {
    Created {
        request: EnrollmentRequest,
        snapshot: RegistrySnapshot,
    },
    Pending {
        profile: PendingApprovalProfile,
    },
    Active {
        profile: NetworkPublicProfile,
    },
}

impl Profile {
    pub fn request(&self) -> &EnrollmentRequest {
        match self {
            Self::Created { request, .. } => request,
            Self::Pending { profile } => &profile.request,
            Self::Active { profile } => &profile.request,
        }
    }

    pub fn snapshot(&self) -> &RegistrySnapshot {
        match self {
            Self::Created { snapshot, .. } => snapshot,
            Self::Pending { profile } => &profile.snapshot,
            Self::Active { profile } => &profile.snapshot,
        }
    }

    fn normalize_trusted_servers(&mut self) -> Result<()> {
        let (snapshot, pins) = match self {
            Self::Active { profile } => (&profile.snapshot, &mut profile.trusted_servers),
            Self::Pending { profile } => (&profile.snapshot, &mut profile.trusted_servers),
            Self::Created { .. } => return Ok(()),
        };
        *pins = current_server_pins(snapshot, pins, now()?)?;
        Ok(())
    }

    fn validate_for_storage(&self, keys: &LocalDeviceKeys) -> Result<()> {
        let Self::Active { profile } = self else {
            return self.validate(keys);
        };
        profile.request.verify()?;
        let id = profile
            .request
            .device_id_for(&profile.snapshot.network.id)?;
        if profile.request.wg_public_key != keys.wg_public_key()?
            || profile.request.ssh_public_key != keys.ssh_public_key()?
            || profile.request.signing_public_key != keys.signing_public_key()?
            || profile.request.encryption_public_key != keys.encryption_public_key()?
            || !profile
                .snapshot
                .members
                .iter()
                .any(|member| member.device_id == id && member.request == profile.request)
        {
            return Err("Network profile does not match this device".into());
        }
        let servers = server_members_from_snapshot(&profile.snapshot)?;
        if servers != profile.trusted_servers {
            return Err("Network profile server pins do not match its membership".into());
        }
        Ok(())
    }

    pub fn validate(&self, keys: &LocalDeviceKeys) -> Result<()> {
        let now = now()?;
        match self {
            Self::Active { profile } => {
                let mut current = profile.clone();
                current.trusted_servers =
                    current_server_pins(&profile.snapshot, &profile.trusted_servers, now)?;
                current.validate_for(keys, now)?;
            }
            Self::Pending { profile } => {
                let mut current = profile.clone();
                current.trusted_servers =
                    current_server_pins(&profile.snapshot, &profile.trusted_servers, now)?;
                current.validate_connection_for(keys, now)?;
            }
            Self::Created { request, snapshot } => {
                request.verify()?;
                snapshot.validate()?;
                if request.kind != DeviceKind::Laptop
                    || request.wg_public_key != keys.wg_public_key()?
                    || request.ssh_public_key != keys.ssh_public_key()?
                    || request.signing_public_key != keys.signing_public_key()?
                    || request.encryption_public_key != keys.encryption_public_key()?
                    || request.device_id_for(&snapshot.network.id)?
                        != snapshot.network.initial_admin
                    || snapshot.members.len() != 1
                    || snapshot.effective_members(now)?.len() != 1
                {
                    return Err("Network creation profile does not match this device".into());
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub(crate) fn keys_path(request: &RequestId) -> Result<PathBuf> {
    Ok(crate::paths::network_state_dir()?
        .join("network-keys")
        .join(format!("{request}.json")))
}

pub(crate) fn store_keys(request: &RequestId, keys: &LocalDeviceKeys) -> Result<()> {
    let path = keys_path(request)?;
    private_directory(path.parent().unwrap())?;
    keys.save_new(&path)?;
    Ok(())
}

pub(crate) fn load_profile(network: &LocalNetwork) -> Result<Profile> {
    let mut profile: Profile = read_json(&network.profile_path()?)?;
    if profile.snapshot().network.id.to_string() != network.id
        || profile
            .request()
            .device_id_for(&profile.snapshot().network.id)?
            .to_string()
            != network.device
    {
        return Err("Saved network alias does not match its profile".into());
    }
    profile.normalize_trusted_servers()?;
    let keys = LocalDeviceKeys::load(&keys_path(&profile.request().request_id)?)?;
    profile.validate(&keys)?;
    Ok(profile)
}

/// Save a profile under the alias this machine already uses for its network,
/// or, for a new network, under a free alias derived from its name.
pub(crate) fn save_profile(profile: &Profile) -> Result<LocalNetwork> {
    save_profile_as(profile, None)
}

/// Save a profile, naming its network `alias` on this machine.
pub(crate) fn save_profile_as(profile: &Profile, alias: Option<&str>) -> Result<LocalNetwork> {
    let mut profile = profile.clone();
    profile.normalize_trusted_servers()?;
    let keys = LocalDeviceKeys::load(&keys_path(&profile.request().request_id)?)?;
    profile.validate_for_storage(&keys)?;
    let name = profile.snapshot().network.name.as_str();
    let id = profile.snapshot().network.id.to_string();
    let alias = match alias {
        Some(alias) => alias.to_string(),
        None => {
            let networks = LocalNetworks::load()?;
            match networks.networks.get(&id) {
                Some(existing) => existing.alias.clone(),
                None => networks.free_alias(name),
            }
        }
    };
    let alias = LocalNetwork {
        alias,
        name: name.into(),
        id: profile.snapshot().network.id.to_string(),
        device: profile
            .request()
            .device_id_for(&profile.snapshot().network.id)?
            .to_string(),
    };
    alias.validate()?;
    let profile = persist_profile(&alias, profile)?;
    profile.validate(&keys)?;
    LocalNetworks::save_identity(&alias)?;
    Ok(alias)
}

pub(crate) fn record_revocation(
    alias: &LocalNetwork,
    revocation: tako_network::Revocation,
) -> Result<()> {
    let mut profile: Profile = read_json(&alias.profile_path()?)?;
    let Profile::Active { profile: active } = &mut profile else {
        return Err("Revocation requires an active network profile".into());
    };
    if !active.snapshot.revocations.contains(&revocation) {
        active.snapshot.revocations.push(revocation);
    }
    persist_profile(alias, profile)?;
    Ok(())
}

fn persist_profile(alias: &LocalNetwork, mut profile: Profile) -> Result<Profile> {
    alias.validate()?;
    if profile.snapshot().network.id.to_string() != alias.id
        || profile
            .request()
            .device_id_for(&profile.snapshot().network.id)?
            .to_string()
            != alias.device
    {
        return Err("Saved network alias does not match its profile".into());
    }
    profile.normalize_trusted_servers()?;
    let keys = LocalDeviceKeys::load(&keys_path(&profile.request().request_id)?)?;
    profile.validate_for_storage(&keys)?;
    let path = alias.profile_path()?;
    private_directory(path.parent().unwrap())?;
    let lock = private_file(&path.with_file_name("profile.lock"), true)?;
    lock.lock()?;
    match read_json::<Profile>(&path) {
        Ok(previous) => {
            previous.snapshot().validate()?;
            if let Profile::Active { profile: active } = &previous {
                current_server_pins(&active.snapshot, &active.trusted_servers, now()?)?;
            }
            if previous.request() != profile.request() {
                return Err("Saved profile belongs to a different enrollment request".into());
            }
            match &mut profile {
                Profile::Active { profile: active } => {
                    merge_snapshot(&mut active.snapshot, previous.snapshot())?;
                    active.trusted_servers = server_members_from_snapshot(&active.snapshot)?;
                }
                Profile::Pending { profile: pending } => {
                    if matches!(previous, Profile::Active { .. }) {
                        return Err(
                            "Cannot replace an active profile with a pending approval".into()
                        );
                    }
                    merge_snapshot(&mut pending.snapshot, previous.snapshot())?;
                    pending.trusted_servers = server_members_from_snapshot(&pending.snapshot)?;
                }
                Profile::Created { snapshot, .. } => merge_snapshot(snapshot, previous.snapshot())?,
            }
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
        Err(error) => return Err(error),
    }
    profile.validate_for_storage(&keys)?;
    write_json(&path, &profile, true)?;
    Ok(profile)
}

fn current_server_pins(
    snapshot: &RegistrySnapshot,
    trusted_servers: &BTreeMap<tako_network::DeviceId, tako_network::ServerInfo>,
    now: u64,
) -> Result<BTreeMap<tako_network::DeviceId, tako_network::ServerInfo>> {
    let effective: BTreeMap<_, _> = snapshot
        .effective_members(now)?
        .into_iter()
        .filter_map(|(id, member)| match &member.kind {
            tako_network::MemberKind::Server(info) => Some((id, info.clone())),
            _ => None,
        })
        .collect();
    if effective.iter().any(|(id, info)| trusted_servers.get(id) != Some(info))
        || trusted_servers.iter().any(|(id, info)| !snapshot.members.iter().any(|member| {
            member.wg_verified && &member.device_id == id && matches!(&member.kind, tako_network::MemberKind::Server(saved) if saved == info)
        }))
    {
        return Err("Network profile server pins do not match its membership".into());
    }
    Ok(effective)
}

fn merge_snapshot(snapshot: &mut RegistrySnapshot, previous: &RegistrySnapshot) -> Result<()> {
    if snapshot.network != previous.network {
        return Err("Server returned a different network identity".into());
    }
    for member in &previous.members {
        if !snapshot.members.contains(member) {
            snapshot.members.push(member.clone());
        }
    }
    for revocation in &previous.revocations {
        if !snapshot.revocations.contains(revocation) {
            snapshot.revocations.push(revocation.clone());
        }
    }
    snapshot.validate()?;
    Ok(())
}

fn server_members_from_snapshot(
    snapshot: &RegistrySnapshot,
) -> Result<BTreeMap<tako_network::DeviceId, tako_network::ServerInfo>> {
    Ok(snapshot
        .effective_members(now()?)?
        .into_iter()
        .filter_map(|(id, member)| match &member.kind {
            tako_network::MemberKind::Server(info) => Some((id, info.clone())),
            _ => None,
        })
        .collect())
}

#[cfg(unix)]
mod persistence {
    use super::{Path, Result};
    use std::ffi::CString;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    use std::path::Component;

    fn name(value: &std::ffi::OsStr) -> Result<CString> {
        Ok(CString::new(value.as_bytes())?)
    }

    fn open_at(dir: &File, name: &CString, flags: i32) -> Result<File> {
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn directory(path: &Path, create: bool) -> Result<File> {
        let mut dir = File::open(if path.is_absolute() { "/" } else { "." })?;
        for component in path.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(part) => {
                    let part = name(part)?;
                    if create {
                        let result =
                            unsafe { libc::mkdirat(dir.as_raw_fd(), part.as_ptr(), 0o700) };
                        if result < 0 {
                            let error = std::io::Error::last_os_error();
                            if error.kind() != std::io::ErrorKind::AlreadyExists {
                                return Err(error.into());
                            }
                        }
                    }
                    dir = open_at(&dir, &part, libc::O_RDONLY | libc::O_DIRECTORY)?;
                }
                _ => return Err("Network paths cannot contain parent traversal".into()),
            }
        }
        Ok(dir)
    }

    fn parent(path: &Path, create: bool) -> Result<(File, CString)> {
        let dir = directory(path.parent().unwrap_or(Path::new(".")), create)?;
        let name = name(path.file_name().ok_or("Network path needs a filename")?)?;
        Ok((dir, name))
    }

    pub(super) fn private_directory(path: &Path) -> Result<()> {
        let dir = directory(path, true)?;
        if dir.metadata()?.uid() != unsafe { libc::geteuid() } {
            return Err("Network directory must be owned by the current user".into());
        }
        if unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn check(file: &File, private: bool) -> Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err("Network file must be regular with exactly one link".into());
        }
        if private
            && (metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7777 != 0o600)
        {
            return Err(
                "Private network file must be owned by the current user with mode 0600".into(),
            );
        }
        Ok(())
    }

    pub(super) fn open(path: &Path, private: bool, create: bool) -> Result<File> {
        let (dir, name) = parent(path, false)?;
        if private {
            let metadata = dir.metadata()?;
            if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
                return Err("Private network directory must be owned by the current user and not writable by others".into());
            }
        }
        let file = if create {
            let flags = libc::O_RDWR | libc::O_NONBLOCK;
            // Elect one creator before opening the shared lock file. Concurrent
            // nonexclusive creates can return ENOENT on macOS.
            match open_at(&dir, &name, flags | libc::O_CREAT | libc::O_EXCL) {
                Ok(file) => file,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    open_at(&dir, &name, flags)?
                }
                Err(error) => return Err(error),
            }
        } else {
            open_at(&dir, &name, libc::O_RDONLY | libc::O_NONBLOCK)?
        };
        check(&file, private)?;
        Ok(file)
    }

    pub(super) fn write(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
        let (dir, destination) = parent(path, true)?;
        match open_at(&dir, &destination, libc::O_RDONLY | libc::O_NONBLOCK) {
            Ok(file) => {
                check(&file, false)?;
                if !replace {
                    return Err("Network output already exists".into());
                }
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        let temporary = CString::new(format!(
            ".tako-network-{}",
            tako_network::RequestId::random()?
        ))?;
        let mut file = open_at(
            &dir,
            &temporary,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        )?;
        let result = (|| -> Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            let result = unsafe {
                if replace {
                    libc::renameat(
                        dir.as_raw_fd(),
                        temporary.as_ptr(),
                        dir.as_raw_fd(),
                        destination.as_ptr(),
                    )
                } else {
                    libc::linkat(
                        dir.as_raw_fd(),
                        temporary.as_ptr(),
                        dir.as_raw_fd(),
                        destination.as_ptr(),
                        0,
                    )
                }
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })();
        let cleanup = unsafe { libc::unlinkat(dir.as_raw_fd(), temporary.as_ptr(), 0) };
        result?;
        if !replace && cleanup < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        dir.sync_all()?;
        Ok(())
    }
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    return persistence::private_directory(path);
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("Native network persistence requires Unix".into())
    }
}

pub(crate) fn private_file(path: &Path, create: bool) -> Result<fs::File> {
    #[cfg(unix)]
    return persistence::open(path, true, create);
    #[cfg(not(unix))]
    {
        let _ = (path, create);
        Err("Native network persistence requires Unix".into())
    }
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    #[cfg(unix)]
    let file = persistence::open(path, false, false)?;
    #[cfg(not(unix))]
    let file = fs::File::open(path)?;
    read_bounded_json(file)
}

/// Responses carry up to the listener's limit, and a profile persists such a
/// snapshot pretty-printed, so files get the same headroom and fall back to
/// compact JSON when pretty printing alone would exceed it.
const MAX_JSON_BYTES: usize = 2 * tako_network::api::MAX_RESPONSE_BYTES;

pub(crate) fn read_bounded_json<T: serde::de::DeserializeOwned>(reader: impl Read) -> Result<T> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_JSON_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JSON_BYTES {
        return Err(format!(
            "Network response or file exceeds {} MiB",
            MAX_JSON_BYTES >> 20
        )
        .into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn write_bytes(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    #[cfg(unix)]
    return persistence::write(path, bytes, replace);
    #[cfg(not(unix))]
    {
        let _ = (path, bytes, replace);
        Err("Native network persistence requires Unix".into())
    }
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize, replace: bool) -> Result<()> {
    write_json_within(path, value, replace, MAX_JSON_BYTES)
}

fn write_json_within(
    path: &Path,
    value: &impl Serialize,
    replace: bool,
    limit: usize,
) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    if bytes.len() >= limit {
        bytes = serde_json::to_vec(value)?;
    }
    bytes.push(b'\n');
    if bytes.len() > limit {
        return Err(format!("Network file exceeds {} MiB", limit >> 20).into());
    }
    write_bytes(path, &bytes, replace)
}

pub(crate) fn server_members(
    profile: &Profile,
) -> Result<BTreeMap<tako_network::DeviceId, tako_network::Member>> {
    Ok(profile
        .snapshot()
        .effective_members(now()?)?
        .into_iter()
        .filter(|(_, member)| matches!(member.kind, tako_network::MemberKind::Server(_)))
        .map(|(id, member)| (id, member.clone()))
        .collect())
}

static NETWORK_FLAG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
/// The network picked interactively in this process, so one command asks once.
static PICKED: std::sync::Mutex<Option<LocalNetwork>> = std::sync::Mutex::new(None);

/// Record the global `--network` value for this process.
pub(crate) fn set_network_flag(value: Option<String>) {
    let _ = NETWORK_FLAG.set(value);
}

/// The alias or ID passed with the global `--network`, if any.
pub(crate) fn network_flag() -> Option<&'static str> {
    NETWORK_FLAG.get().and_then(|value| value.as_deref())
}

/// Select a network for commands that act on one: the network the command
/// names, then `--network`, then the only network on this machine. There is
/// no default network: with several and none named, an interactive terminal
/// asks and anything else fails.
pub(crate) fn resolve_network(ui: crate::context::Ui, value: Option<&str>) -> Result<LocalNetwork> {
    let networks = LocalNetworks::load()?;
    if let (Some(value), Some(flag)) = (value, network_flag())
        && networks.find(value).map(|local| &local.id) != networks.find(flag).map(|local| &local.id)
    {
        return Err(format!("'{value}' and --network {flag} name different networks").into());
    }
    if let Some(value) = value.or(network_flag()) {
        return Ok(networks.select(Some(value))?.clone());
    }
    if networks.networks.len() < 2 {
        return Ok(networks.select(None)?.clone());
    }
    if let Some(picked) = PICKED.lock().unwrap().clone()
        && networks.networks.contains_key(&picked.id)
    {
        return Ok(picked);
    }
    if !ui.mode.interactive {
        return Err(networks.select(None).unwrap_err().into());
    }
    let picked = pick_network(&networks, "Network")?;
    *PICKED.lock().unwrap() = Some(picked.clone());
    Ok(picked)
}

/// The network with this alias or ID, ignoring `--network`.
pub(crate) fn find_network(alias_or_id: &str) -> Result<LocalNetwork> {
    Ok(LocalNetworks::load()?.select(Some(alias_or_id))?.clone())
}

/// Ask which of this machine's networks to use.
pub(crate) fn pick_network(networks: &LocalNetworks, title: &str) -> Result<LocalNetwork> {
    let mut options: Vec<_> = networks
        .networks
        .values()
        .map(|local| (network_label(local), local.clone()))
        .collect();
    options.sort_by(|a, b| a.1.alias.cmp(&b.1.alias));
    Ok(crate::output::select(
        title,
        Some("This machine has several networks. Pass --network to skip this question."),
        options,
    )?)
}

/// A network's alias, with its shared name when the two differ.
pub(crate) fn network_label(local: &LocalNetwork) -> String {
    if local.alias == local.name {
        local.alias.clone()
    } else {
        format!("{} ({})", local.alias, local.name)
    }
}

#[cfg(test)]
pub(crate) mod tests;
