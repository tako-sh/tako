//! Construct private task bundles from Tako's typed subset of the service renderer.
//! No option, annotation, hook or host path passes through to crun verbatim.
use crate::{
    images::Image,
    network::{NetworkSpec, NetworkState},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

mod files;
pub(crate) mod install;
pub(crate) mod limits;
mod parse;
mod process;
mod procfs;
mod seccomp;
#[cfg(test)]
mod tests;

pub(crate) fn seccomp_profile() -> Value {
    seccomp::profile()
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Spec {
    pub name: String,
    pub image: String,
    pub labels: BTreeMap<String, String>,
    pub network: NetworkSpec,
    pub options: BTreeMap<String, String>,
    pub mounts: Vec<Mount>,
    pub env: BTreeMap<String, String>,
    pub secrets: Vec<Secret>,
    entrypoint: Option<Vec<String>>,
    command: Vec<String>,
    cap_drop: Vec<String>,
}

impl std::fmt::Debug for Spec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spec")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Mount {
    pub kind: String,
    pub source: String,
    pub target: String,
    pub read_only: bool,
    nocopy: bool,
    tmpfs: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Secret {
    pub name: String,
    target: String,
    value: String,
    uid: u32,
    gid: u32,
    mode: u32,
}

impl Spec {
    pub(crate) fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }
}

fn config(
    spec: &Spec,
    id: &str,
    bundle: &Path,
    image: &Image,
    network: &NetworkState,
    native: bool,
) -> Result<Value, String> {
    let hostname = spec.network.hostname.as_deref().unwrap_or(&id[..12]);
    let process = process::process(spec, &image.rootfs, &image.config, hostname)?;
    let shm = spec
        .option("shm-size")
        .map(limits::bytes)
        .transpose()?
        .unwrap_or(64 * 1024 * 1024);
    let custom = files::mounts(spec, bundle, image, network, hostname, &process["user"])?;
    let resources = limits::resources(spec)?;
    let readonly = spec.options.contains_key("read-only");
    let keep_groups = spec.option("group-add") == Some("keep-groups");
    if native {
        // Same resolved image account, limits, network and approved mounts as
        // crun. The Rust helper owns the fixed namespace and device setup.
        if network.namespace != crate::run_dir().join("networks").join(id).join("netns") {
            return Err("Unexpected task network namespace".into());
        }
        return Ok(json!({
            "version": 0, "id": id, "hostname": hostname, "process": process,
            "resources": resources, "keep_groups": keep_groups, "readonly": readonly,
            "shm": shm, "mounts": custom, "seccomp": seccomp::profile()
        }));
    }
    let mut mounts = files::system_mounts(shm);
    mounts.extend(custom);
    let mut annotations = BTreeMap::new();
    if keep_groups {
        // Retain the service's supplementary tako-app GID for managed data.
        annotations.insert("run.oci.keep_original_groups", "1");
    }
    Ok(json!({
        "ociVersion":"1.1.0",
        "root":{"path":"rootfs","readonly":readonly},
        "process":process,
        "annotations":annotations,
        "hostname":hostname,
        "mounts":mounts,
        "linux":{
            "cgroupsPath":format!("user.slice:tako:{id}"),
            "resources":resources,
            // crun is already inside the service's subordinate-ID user
            // namespace. The per-task network is pinned by its manager.
            "namespaces":[{"type":"pid"},{"type":"ipc"},{"type":"uts"},{"type":"mount"},
                {"type":"cgroup"},{"type":"network","path":network.namespace}],
            "rootfsPropagation":"private",
            "maskedPaths":["/proc/acpi","/proc/asound","/proc/interrupts","/proc/kcore",
               "/proc/keys","/proc/latency_stats","/proc/sched_debug","/proc/scsi",
               "/proc/timer_list","/proc/timer_stats","/sys/firmware","/sys/devices/virtual/powercap"],
            "readonlyPaths":procfs::READ_ONLY,
            "seccomp":seccomp::profile()
        }
    }))
}

pub fn prepare(
    spec: &Spec,
    id: &str,
    bundle: &Path,
    image: &Image,
    network: &NetworkState,
) -> Result<(), String> {
    files::check_bundle(bundle, id)?;
    let native = crate::task::use_tako_run()?;
    let root = crate::data_dir();
    let prepared = install::lower(&root, spec, &image.id)?;
    files::overlay(&root, bundle, id, &image.rootfs, prepared.as_deref())?;
    let result = config(spec, id, bundle, image, network, native).and_then(|config| {
        files::write(
            bundle,
            if native { "run.json" } else { "config.json" },
            &serde_json::to_vec(&config).map_err(|e| e.to_string())?,
            0,
            0,
            0o600,
        )?;
        Ok(())
    });
    if let Err(error) = result {
        cleanup(bundle).map_err(|e| format!("{error} (cleanup: {e})"))?;
        return Err(error);
    }
    Ok(())
}

pub fn cleanup(bundle: &Path) -> Result<(), String> {
    files::cleanup(bundle)
}
