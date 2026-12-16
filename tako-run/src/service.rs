//! Consume only the service-private, version 0 output of tako-oci's renderer.
//! Never interpret user OCI hooks, annotations, flags or seccomp programs.
use crate::plan::{Plan, Strings, private_input};
use crate::volumes::Volume;
use rustix::thread::{CapabilitySet as Caps, Gid};
use serde::Deserialize;
use std::{
    ffi::CString,
    io::{Error, Result},
    sync::OnceLock,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    version: u32,
    id: String,
    hostname: String,
    process: Process,
    resources: Resources,
    keep_groups: bool,
    readonly: bool,
    shm: u64,
    mounts: Vec<Volume>,
    seccomp: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Process {
    terminal: bool,
    args: Vec<String>,
    user: User,
    capabilities: Capabilities,
    env: Vec<String>,
    cwd: String,
    no_new_privileges: bool,
    #[serde(default)]
    rlimits: Vec<Limit>,
    oom_score_adj: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    #[serde(rename = "type")]
    kind: String,
    soft: u64,
    hard: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct User {
    uid: u32,
    gid: u32,
    umask: Option<u32>,
    #[serde(default)]
    additional_gids: Vec<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capabilities {
    bounding: Vec<String>,
    effective: Vec<String>,
    permitted: Vec<String>,
    inheritable: Vec<String>,
    ambient: Vec<String>,
}
impl Capabilities {
    fn approved(&self, uid: u32) -> Result<Caps> {
        if self.effective != self.permitted
            || self.effective != self.bounding
            || !self.inheritable.is_empty()
            || !self.ambient.is_empty()
            || uid != 0 && !self.effective.is_empty()
        {
            return Err(Error::other("invalid capability sets"));
        }
        let mut caps = Caps::empty();
        for cap in &self.effective {
            caps |= match cap.as_str() {
                "CAP_CHOWN" => Caps::CHOWN,
                "CAP_DAC_OVERRIDE" => Caps::DAC_OVERRIDE,
                "CAP_FOWNER" => Caps::FOWNER,
                "CAP_FSETID" => Caps::FSETID,
                "CAP_KILL" => Caps::KILL,
                "CAP_NET_BIND_SERVICE" => Caps::NET_BIND_SERVICE,
                "CAP_SETFCAP" => Caps::SETFCAP,
                "CAP_SETGID" => Caps::SETGID,
                "CAP_SETPCAP" => Caps::SETPCAP,
                "CAP_SETUID" => Caps::SETUID,
                "CAP_SYS_CHROOT" => Caps::SYS_CHROOT,
                _ => return Err(Error::other("unapproved root capability")),
            };
        }
        Ok(caps)
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Resources {
    #[serde(default)]
    cpu: Cpu,
    #[serde(default)]
    memory: Memory,
    pids: Option<Pids>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Cpu {
    quota: Option<i64>,
    period: Option<u64>,
    shares: Option<u64>,
    cpus: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Memory {
    limit: Option<u64>,
    reservation: Option<u64>,
    swap: Option<i64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pids {
    limit: i64,
}

impl Resources {
    fn limits(self) -> Result<Vec<(&'static str, String)>> {
        let mut limits = Vec::with_capacity(7);
        let invalid = || Error::other("invalid delegated resources");
        if let Some(n) = self.memory.limit {
            if n == 0 {
                return Err(invalid());
            }
            limits.push(("memory.max", n.to_string()));
        }
        if let Some(n) = self.memory.reservation {
            limits.push(("memory.low", n.to_string()));
        }
        if let Some(swap) = self.memory.swap {
            let ram = self.memory.limit.ok_or_else(invalid)?;
            let value = if swap == -1 {
                "max".into()
            } else {
                u64::try_from(swap)
                    .ok()
                    .and_then(|total| total.checked_sub(ram))
                    .ok_or_else(invalid)?
                    .to_string()
            };
            limits.push(("memory.swap.max", value));
        }
        if let Some(pids) = self.pids {
            let limit = match pids.limit {
                -1 => "max".to_string(),
                n if n > 0 => n.to_string(),
                _ => return Err(invalid()),
            };
            limits.push(("pids.max", limit));
        }
        let cpu = self.cpu;
        if cpu.period.is_some() || cpu.quota.is_some() {
            let period = cpu.period.unwrap_or(100000);
            let quota = match cpu.quota.unwrap_or(-1) {
                -1 => "max".to_string(),
                n if n >= 1000 => n.to_string(),
                _ => return Err(invalid()),
            };
            if !(1000..=1_000_000).contains(&period) {
                return Err(invalid());
            }
            limits.push(("cpu.max", format!("{quota} {period}")));
        }
        if let Some(shares) = cpu.shares {
            if !(2..=262144).contains(&shares) {
                return Err(invalid());
            }
            limits.push(("cpu.weight", (1 + (shares - 2) * 9999 / 262142).to_string()));
        }
        if let Some(cpus) = cpu.cpus {
            if cpus.is_empty()
                || !cpus
                    .bytes()
                    .all(|c| c.is_ascii_digit() || matches!(c, b',' | b'-'))
            {
                return Err(invalid());
            }
            limits.push(("cpuset.cpus", cpus));
        }
        Ok(limits)
    }
}

pub struct Settings {
    pub keep_groups: bool,
    pub groups: Vec<Gid>,
    pub caps: Caps,
    pub nofile: Option<(u64, u64)>,
    pub oom: Option<String>,
    pub shm: CString,
    pub mounts: Vec<Volume>,
    pub programs: Vec<CString>,
}

fn programs(command: &str, env: &[String]) -> Result<Vec<CString>> {
    if command.contains('/') {
        return Ok(vec![CString::new(command)?]);
    }
    let path = env
        .iter()
        .find_map(|entry| entry.strip_prefix("PATH="))
        .ok_or(Error::other("missing PATH"))?;
    // Expand only strings here. File lookup happens in the confined child
    // after chdir, descriptor closure and the complete credential drop.
    let mut candidates = vec![];
    for dir in path.split(':') {
        if candidates.len() >= 256 || command.len() > 4096 {
            return Err(Error::other("oversized search path"));
        }
        candidates.push(CString::new(if dir.is_empty() {
            command.into()
        } else {
            format!("{dir}/{command}")
        })?);
    }
    Ok(candidates)
}

pub fn read(id: &str, exec: Option<&str>, job: bool) -> Result<Plan> {
    let mut task: Service = serde_json::from_slice(&private_input("run.json", 8 << 20)?)
        .map_err(|_| Error::other("invalid service plan"))?;
    if let Some(dir) = exec {
        task.process.args =
            serde_json::from_slice(&private_input(&format!("{dir}/process.json"), 512 << 10)?)
                .map_err(|_| Error::other("invalid exec arguments"))?;
    }
    compile(task, id, job)
}

fn compile(task: Service, id: &str, job: bool) -> Result<Plan> {
    static POLICY: OnceLock<serde_json::Value> = OnceLock::new();
    let expected = POLICY.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/seccomp.json"))).unwrap()
    });
    let p = task.process;
    let user = p.user;
    let umask = user.umask.unwrap_or(0o022);
    if task.version != 0
        || task.id != id
        || task.shm == 0
        || &task.seccomp != expected
        || task.hostname.is_empty()
        || task.hostname.len() > 64
        || task.hostname.contains('\0')
        || p.terminal
        || !p.no_new_privileges
        || !p.cwd.starts_with('/')
        || p.args.first().is_none_or(String::is_empty)
        || p.args.len() > 1024
        || user.uid == u32::MAX
        || user.gid == u32::MAX
        || umask > 0o777
        || user.additional_gids.contains(&u32::MAX)
        || task.keep_groups && !user.additional_gids.is_empty()
        || p.env
            .iter()
            .any(|s| s.split_once('=').is_none_or(|(k, _)| k.is_empty()))
        || p.oom_score_adj
            .is_some_and(|n| !(-1000..=1000).contains(&n))
    {
        return Err(Error::other("incompatible service plan"));
    }
    let nofile = match p.rlimits.as_slice() {
        [] => None,
        [limit] if limit.kind == "RLIMIT_NOFILE" && limit.soft <= limit.hard => {
            Some((limit.soft, limit.hard))
        }
        _ => return Err(Error::other("unsupported rlimit")),
    };
    crate::volumes::validate(&task.mounts, job.then_some((user.uid, user.gid)))?;
    let settings = Settings {
        keep_groups: task.keep_groups,
        groups: user
            .additional_gids
            .into_iter()
            .map(Gid::from_raw)
            .collect(),
        caps: p.capabilities.approved(user.uid)?,
        nofile,
        oom: p.oom_score_adj.map(|n| n.to_string()),
        shm: CString::new(format!("mode=1777,size={}", task.shm))?,
        programs: programs(&p.args[0], &p.env)?,
        mounts: task.mounts,
    };
    Ok(Plan {
        hostname: task.hostname,
        args: Strings::new(p.args)?,
        env: Strings::new(p.env)?,
        cwd: CString::new(p.cwd)?,
        uid: user.uid,
        gid: user.gid,
        umask,
        limits: task.resources.limits()?,
        readonly: task.readonly,
        #[cfg(feature = "fixtures")]
        mounts: vec![],
        service: Some(Box::new(settings)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn plan() -> Value {
        let dir = std::env::current_dir().unwrap();
        let mounts = ["resolv.conf", "hosts", "hostname"].map(|name| {
            json!({
                "type": "bind", "source": dir.join(name), "destination": format!("/etc/{name}"),
                "options": ["bind", "nosuid", "nodev", "ro", "noexec"]
            })
        });
        let seccomp: Value =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/seccomp.json"))).unwrap();
        json!({
            "version":0,"id":"sample","hostname":"worker","resources":{},
            "keep_groups":false,"readonly":true,"shm":65536,"mounts":mounts,"seccomp":seccomp,
            "process": {
                "terminal":false,"noNewPrivileges":true,"cwd":"/","args":["worker"],
                "env":["PATH=/bin:/app"],"user":{"uid":1000,"gid":1000,"additionalGids":[1001]},
                "capabilities":{"bounding":[],"effective":[],"permitted":[],"inheritable":[],"ambient":[]}
            }
        })
    }

    #[test]
    fn reject_modified_policy_or_task_identity() {
        let valid = plan();
        let decode = |value| compile(serde_json::from_value(value)?, "sample", false);
        let settings = decode(valid.clone()).unwrap().service.unwrap();
        assert_eq!(settings.programs[1].as_bytes(), b"/app/worker");
        assert_eq!(settings.groups, [Gid::from_raw(1001)]);
        for (key, replacement) in [
            ("/version", json!(1)),
            ("/id", json!("other")),
            ("/keep_groups", json!(true)),
            ("/process/terminal", json!(true)),
            ("/process/noNewPrivileges", json!(false)),
            ("/process/capabilities/ambient", json!(["CAP_CHOWN"])),
            ("/seccomp/defaultAction", json!("SCMP_ACT_ALLOW")),
            ("/process/args/0", json!("")),
            ("/process/cwd", json!("relative")),
            ("/mounts/0/source", json!("/etc/resolv.conf")),
            (
                "/mounts/1/options",
                json!(["bind", "nosuid", "nodev", "rw"]),
            ),
        ] {
            let mut bad = valid.clone();
            *bad.pointer_mut(key).unwrap() = replacement;
            assert!(decode(bad).is_err(), "{key}");
        }
        for name in ["hooks", "namespaces", "devices"] {
            let mut extension = valid.clone();
            extension[name] = json!([]);
            assert!(decode(extension).is_err(), "{name}");
        }
    }

    #[test]
    fn only_jobs_can_mount_an_isolated_install_cache_for_their_user() {
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let caches = home.join(".local/share/tako-runtime/install-cache");
        let scope = "a".repeat(64);
        let mut value = plan();
        value["mounts"].as_array_mut().unwrap().push(json!({
            "type":"bind", "destination":"/tako/cache",
            "source": caches.join(&scope).join("1000-1000"),
            "options":["bind","nosuid","nodev","rw"]
        }));
        let decode = |value, job| compile(serde_json::from_value(value)?, "sample", job);
        assert!(decode(value.clone(), true).is_ok());
        assert!(decode(value.clone(), false).is_err());
        for (field, replacement) in [
            ("source", json!(caches.join(&scope))),
            ("source", json!(caches.join("other/1000-1000"))),
            ("source", json!(caches.join(&scope).join("0-0"))),
            ("source", json!(caches.join(&scope).join("1000-1000/npm"))),
            ("destination", json!("/app/node_modules")),
            ("options", json!(["bind", "nosuid", "nodev", "ro"])),
        ] {
            let mut bad = value.clone();
            bad["mounts"][3][field] = replacement;
            assert!(decode(bad, true).is_err(), "{field}");
        }
        value["mounts"].as_array_mut().unwrap().push(json!({
            "type":"tmpfs","destination":"/tmp","source":"tmpfs","options":["nosuid","nodev"]
        }));
        assert!(decode(value, true).is_err());
    }

    #[test]
    fn reject_unsafe_mount_destinations_and_options() {
        let check = |destination: &str, option: &str| {
            let mut value = plan();
            value["mounts"].as_array_mut().unwrap().push(json!({
                "type":"tmpfs","destination":destination,"source":"tmpfs",
                "options":["nosuid","nodev",option]
            }));
            compile(serde_json::from_value(value)?, "sample", false)
        };
        assert!(check("/cache", "size=1024").is_ok());
        for path in [
            "/",
            "/dev",
            "/sys/x",
            "/proc/self",
            "/etc",
            "/etc/hosts",
            "/cache/../proc",
            "cache",
            "/cache//a",
        ] {
            assert!(check(path, "size=1024").is_err(), "{path}");
        }
        for option in ["suid", "dev", "size=1,exec", "ro,remount"] {
            assert!(check("/cache", option).is_err(), "{option}");
        }
    }

    #[test]
    fn cgroup_v2_translation() {
        let input = serde_json::json!({"memory":{"limit":1000,"reservation":100,"swap":1200},
            "pids":{"limit":4},"cpu":{"period":4000,"quota":2000,"shares":262144,"cpus":"0-2"}});
        let resources: Resources = serde_json::from_value(input).unwrap();
        let result = resources.limits().unwrap();
        assert_eq!(
            result.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>(),
            ["1000", "100", "200", "4", "2000 4000", "10000", "0-2"]
        );
        for bad in [
            r#"{"memory":{"swap":1,"limit":2}}"#,
            r#"{"pids":{"limit":0}}"#,
            r#"{"cpu":{"cpus":"0\n1"}}"#,
        ] {
            assert!(
                serde_json::from_str::<Resources>(bad)
                    .unwrap()
                    .limits()
                    .is_err()
            );
        }
    }
    #[test]
    fn caps_are_root_only_and_bounded() {
        let mut set = Capabilities {
            bounding: vec![],
            effective: vec![],
            permitted: vec![],
            inheritable: vec![],
            ambient: vec![],
        };
        assert!(set.approved(1000).unwrap().is_empty());
        for cap in ["CAP_CHOWN", "CAP_SYS_ADMIN"] {
            set.effective = vec![cap.to_owned()];
            set.bounding = set.effective.clone();
            set.permitted = set.effective.clone();
            assert!(set.approved(1000).is_err());
            assert_eq!(set.approved(0).is_ok(), cap == "CAP_CHOWN");
        }
    }
}
