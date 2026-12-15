//! Owned launch arguments and settings. The synthetic input format is
//! available only in builds with the fixture driver.
#[cfg(feature = "fixtures")]
use serde::Deserialize;
use std::{
    ffi::{CString, c_char},
    fs::File,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    ptr,
};

#[cfg(feature = "fixtures")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    version: u32,
    hostname: String,
    args: Vec<String>,
    env: Vec<String>,
    cwd: String,
    uid: u32,
    gid: u32,
    umask: u32,
    memory: u64,
    pids: u32,
    cpu_quota: u64,
    readonly: bool,
    mounts: Vec<Mount>,
}

// Only controller-staged slots inside the generation directory may be
// bound. Neither the caller nor the image supplies a host path.
#[cfg(feature = "fixtures")]
#[derive(Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Mount {
    Endpoint,
    Sdk,
    Secret,
    Data,
}

// Pointers into owned, immutable CString allocations. Build before clone.
pub struct Strings {
    _values: Vec<CString>,
    pub pointers: Vec<*const c_char>,
}

impl Strings {
    pub fn new(values: Vec<String>) -> io::Result<Self> {
        let values = values
            .into_iter()
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let mut pointers: Vec<_> = values.iter().map(|s| s.as_ptr()).collect();
        pointers.push(ptr::null());
        Ok(Self {
            _values: values,
            pointers,
        })
    }
}

pub struct Plan {
    pub hostname: String,
    pub args: Strings,
    pub env: Strings,
    pub cwd: CString,
    pub uid: u32,
    pub gid: u32,
    pub umask: u32,

    pub limits: Vec<(&'static str, String)>,
    pub service: Option<Box<crate::service::Settings>>,
    pub readonly: bool,
    #[cfg(feature = "fixtures")]
    pub mounts: Vec<Mount>,
}

pub fn private_input(name: &str, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(name)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 || meta.uid() != 0 {
        return Err(io::Error::other("insecure launch plan"));
    }
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("oversized launch plan"));
    }
    Ok(bytes)
}

#[cfg(feature = "fixtures")]
impl Plan {
    pub fn read(exec: bool) -> io::Result<Self> {
        let mut input: Input = serde_json::from_slice(&private_input("launch.json", 2 << 20)?)
            .map_err(|_| io::Error::other("invalid launch plan"))?;
        if exec {
            // The supervisor serializes exec requests per generation. Keep
            // private argv out of the host process list and consume it once.
            let command = private_input("exec.json", 64 << 10)?;
            std::fs::remove_file("exec.json")?;
            input.args = serde_json::from_slice(&command)
                .map_err(|_| io::Error::other("invalid exec request"))?;
        }
        Self::compile(input)
    }

    fn compile(input: Input) -> io::Result<Self> {
        if input.version != 0
            || input.hostname.is_empty()
            || input.hostname.len() > 64
            || !input
                .hostname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            || input.args.first().is_none_or(|s| !s.starts_with('/'))
            || !input.cwd.starts_with('/')
            || input.args.len() > 1024
            || input
                .env
                .iter()
                .any(|pair| pair.split_once('=').is_none_or(|(k, _)| k.is_empty()))
            || input.uid > 65535
            || input.gid > 65535
            || input.umask > 0o777
            || input.memory == 0
            || input.pids == 0
            || input.cpu_quota < 1000
            || input.mounts.len() > 4
            || input
                .mounts
                .iter()
                .enumerate()
                .any(|(i, slot)| input.mounts[..i].contains(slot))
        {
            return Err(io::Error::other("unsupported launch plan"));
        }
        Ok(Self {
            hostname: input.hostname,
            args: Strings::new(input.args)?,
            env: Strings::new(input.env)?,
            cwd: CString::new(input.cwd)?,
            uid: input.uid,
            gid: input.gid,
            umask: input.umask,
            service: None,
            limits: vec![
                ("memory.max", input.memory.to_string()),
                ("cpu.max", format!("{} 100000", input.cpu_quota)),
                ("pids.max", input.pids.to_string()),
            ],
            readonly: input.readonly,
            mounts: input.mounts,
        })
    }
}

#[cfg(all(test, feature = "fixtures"))]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn example() -> Value {
        json!({
            "version": 0, "hostname": "worker-1", "args": ["/app"],
            "env": ["ROLE=worker"], "cwd": "/", "uid": 123, "gid": 456,
            "umask": 18, "memory": 134217728, "pids": 64, "cpu_quota": 100000,
            "readonly": true, "mounts": ["endpoint", "sdk", "secret", "data"]
        })
    }

    fn compile(value: Value) -> io::Result<Plan> {
        Plan::compile(serde_json::from_value(value)?)
    }

    #[test]
    fn private_contract_requires_every_field_and_rejects_extensions() {
        let valid = example();
        let plan = compile(valid.clone()).unwrap();
        assert_eq!(plan.limits[1], ("cpu.max", "100000 100000".to_owned()));
        for key in valid.as_object().unwrap().keys() {
            let mut incomplete = valid.clone();
            incomplete.as_object_mut().unwrap().remove(key);
            assert!(compile(incomplete).is_err(), "missing {key}");
        }
        for key in ["hooks", "capabilities", "seccomp", "namespace", "rootfs"] {
            let mut extension = valid.clone();
            extension[key] = json!([]);
            assert!(compile(extension).is_err(), "accepted {key}");
        }
    }

    #[test]
    fn reject_invalid_limits_credentials_and_paths() {
        for (key, value) in [
            ("version", json!(1)),
            ("hostname", json!("a/b")),
            ("args", json!([])),
            ("args", json!(["relative"])),
            ("args", json!(["/ok", "bad\0value"])),
            ("cwd", json!("relative")),
            ("cwd", json!("/bad\0value")),
            ("uid", json!(65536)),
            ("gid", json!(65536)),
            ("umask", json!(512)),
            ("env", json!(["=bad"])),
            ("env", json!(["SECRET=bad\0env"])),
            ("mounts", json!(["sdk", "sdk"])),
            ("mounts", json!(["/tmp"])),
            ("memory", json!(0)),
            ("pids", json!(0)),
            ("cpu_quota", json!(999)),
        ] {
            let mut invalid = example();
            invalid[key] = value;
            assert!(compile(invalid).is_err(), "accepted invalid {key}");
        }
    }
}
