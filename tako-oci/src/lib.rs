//! Tako's rootless OCI service and its local control protocol.
use std::path::PathBuf;

pub mod client;
#[cfg(target_os = "linux")]
mod daemon;
pub mod service;
#[cfg(target_os = "linux")]
pub use daemon::serve;
#[cfg(target_os = "linux")]
pub mod images;
pub mod namespaces;
// Protocol includes network settings on all client platforms.
pub mod network;
#[cfg(target_os = "linux")]
pub mod spec;
#[cfg(target_os = "linux")]
pub mod task;

pub fn run_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
        .join("tako-oci")
}

pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("runtime requires HOME"))
        .join(".local/share/tako-runtime")
}

pub fn volume_root() -> PathBuf {
    data_dir().join("volumes")
}

pub mod control;
mod protocol;
