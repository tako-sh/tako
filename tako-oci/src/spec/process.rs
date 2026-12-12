use super::{Spec, limits, parse};
use crate::images::open_in_root;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read},
    path::Path,
};

fn database(rootfs: &Path, name: &str) -> Result<String, String> {
    const MAX: u64 = 4 * 1024 * 1024;
    let mut text = String::new();
    match open_in_root(rootfs, Path::new(name)) {
        Ok(file) => {
            file.take(MAX + 1)
                .read_to_string(&mut text)
                .map_err(|e| format!("Reading image {name}: {e}"))?;
            if text.len() as u64 > MAX || text.contains('\0') {
                return Err(format!("Invalid image {name}"));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(format!("Opening image {name}: {e}")),
    }
    Ok(text)
}

fn user(spec: &Spec, rootfs: &Path, requested: &str) -> Result<(Value, String), String> {
    let (name, group) = requested.split_once(':').unwrap_or((requested, ""));
    let mut uid = name.parse::<u32>().ok();
    let mut gid = 0;
    let mut username = None;
    let mut home = None;
    let passwd = database(rootfs, "/etc/passwd")?;
    for line in passwd.lines() {
        let fields: Vec<_> = line.split(':').collect();
        if let [login, _, id, pgid, _, dir, ..] = fields.as_slice()
            && let (Ok(id), Ok(pgid)) = (id.parse::<u32>(), pgid.parse::<u32>())
            && uid.map_or(*login == name, |n| n == id)
        {
            uid = Some(id);
            gid = pgid;
            username = Some(*login);
            home = dir.starts_with('/').then(|| dir.to_string());
            break;
        }
    }
    let uid = uid.ok_or("Unknown image user")?;
    let mut additional = Vec::new();
    if !group.is_empty() {
        gid = if let Ok(number) = group.parse::<u32>() {
            number
        } else {
            database(rootfs, "/etc/group")?
                .lines()
                .find_map(|line| {
                    let mut fields = line.split(':');
                    if fields.next()? != group {
                        return None;
                    }
                    fields.nth(1)?.parse::<u32>().ok()
                })
                .ok_or("Unknown image group")?
        }
    } else if spec.option("group-add").is_none()
        && let Some(username) = username
    {
        for line in database(rootfs, "/etc/group")?.lines() {
            let fields: Vec<_> = line.split(':').collect();
            if let [_, _, id, members] = fields.as_slice()
                && let Ok(id) = id.parse::<u32>()
                && id != gid
                && members.split(',').any(|v| v == username)
            {
                additional.push(id);
            }
        }
    }
    if uid == u32::MAX || gid == u32::MAX || additional.contains(&u32::MAX) {
        return Err("Invalid process identity".into());
    }
    let mut user = json!({"uid":uid,"gid":gid});
    if !additional.is_empty() {
        user["additionalGids"] = additional.into()
    }
    if let Some(mode) = spec.option("umask") {
        user["umask"] = parse::octal(mode, 0o777)?.into()
    }
    Ok((user, home.unwrap_or_else(|| "/".into())))
}

fn values(config: &Value, key: &str) -> Result<Vec<String>, String> {
    if config[key].is_null() {
        return Ok(Vec::new());
    }
    serde_json::from_value(config[key].clone()).map_err(|_| format!("Invalid image {key}"))
}

const ROOT_CAPS: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "NET_BIND_SERVICE",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_CHROOT",
];

pub(super) fn drop_capability(name: &str) -> Result<String, String> {
    // Also accept dropping a Linux capability which we never grant. Reject
    // misspelled names rather than silently retaining a requested privilege.
    const NEVER_GRANTED: &str = "
        DAC_READ_SEARCH LINUX_IMMUTABLE NET_BROADCAST NET_ADMIN NET_RAW
        IPC_LOCK IPC_OWNER SYS_MODULE SYS_RAWIO SYS_PTRACE SYS_PACCT SYS_ADMIN
        SYS_BOOT SYS_NICE SYS_RESOURCE SYS_TIME SYS_TTY_CONFIG MKNOD LEASE
        AUDIT_WRITE AUDIT_CONTROL MAC_OVERRIDE MAC_ADMIN SYSLOG WAKE_ALARM
        BLOCK_SUSPEND AUDIT_READ PERFMON BPF CHECKPOINT_RESTORE";
    let name = name.to_ascii_uppercase();
    let name = name.strip_prefix("CAP_").unwrap_or(&name);
    if name == "ALL"
        || ROOT_CAPS.contains(&name)
        || NEVER_GRANTED.split_ascii_whitespace().any(|v| v == name)
    {
        return Ok(name.to_owned());
    }
    Err("Unknown capability in cap_drop".into())
}

fn capabilities(spec: &Spec, root: bool) -> Value {
    let caps: Vec<_> = ROOT_CAPS
        .iter()
        .filter(|name| {
            root && !spec
                .cap_drop
                .iter()
                .any(|cap| cap == "ALL" || cap == **name)
        })
        .map(|cap| format!("CAP_{cap}"))
        .collect();
    json!({"bounding":caps,"effective":caps,"permitted":caps,"inheritable":[],"ambient":[]})
}

pub(super) fn process(
    spec: &Spec,
    rootfs: &Path,
    config: &Value,
    hostname: &str,
) -> Result<Value, String> {
    let option = |key: &str, field: &str, default: &'static str| {
        spec.option(key)
            .or_else(|| config[field].as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
    };
    let (user, home) = user(spec, rootfs, option("user", "User", "0"))?;
    let cwd = option("workdir", "WorkingDir", "/");
    if !cwd.starts_with('/') || cwd.contains('\0') {
        return Err("Invalid container working directory".into());
    }
    let mut args = match &spec.entrypoint {
        Some(entrypoint) => entrypoint.clone(),
        None => values(config, "Entrypoint")?,
    };
    if spec.command.is_empty() && spec.entrypoint.is_none() {
        args.extend(values(config, "Cmd")?)
    } else {
        args.extend_from_slice(&spec.command)
    }
    if args.first().is_none_or(String::is_empty) || args.iter().any(|v| v.contains('\0')) {
        return Err("Container image has no valid command".into());
    }
    let mut env: BTreeMap<String, String> = BTreeMap::from([
        (
            "PATH".into(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        ),
        ("HOME".into(), home),
        ("HOSTNAME".into(), hostname.into()),
    ]);
    for pair in values(config, "Env")? {
        let (key, value) = pair.split_once('=').ok_or("Invalid image environment")?;
        if key.is_empty() || pair.contains('\0') {
            return Err("Invalid image environment".into());
        }
        env.insert(key.into(), value.into());
    }
    env.extend(spec.env.clone());
    let env: Vec<_> = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut process = json!({"terminal":false,"args":args,"user":user,
        "capabilities":capabilities(spec,user["uid"]==0),"env":env,"cwd":cwd,
        "noNewPrivileges":true});
    limits::apply(&mut process, spec)?;
    Ok(process)
}
