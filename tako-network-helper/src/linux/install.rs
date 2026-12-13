//! Installer-only operations. None are reachable through the helper socket.
use super::{
    DATA, MAX_BYTES, Result, SSH, STATE, WIREGUARD,
    files::{Directory, bounded, text},
    require, root, service_user,
};
use nix::unistd::{Gid, Uid, User, fchown, setgid, setgroups, setuid};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

pub fn pairing_file(path: &str, args: &[&str]) -> Result<()> {
    root()?;
    let path = Path::new(path);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid token path")?;
    let dir = Directory::open(path.parent().ok_or("invalid token path")?, &[0], false)?;
    dir.create_exclusive(name, |file| {
        let status = Command::new("runuser")
            .args([
                "-u",
                "tako",
                "--",
                "/usr/local/bin/tako-server",
                "pairing",
                "issue",
            ])
            .args(args)
            .arg("--token-only")
            .stdout(file.try_clone()?)
            .status()?;
        require(status.success(), "failed to issue pairing token")
    })
    .map_err(|_| {
        "failed to write pairing token, provide a new file in a protected root-owned directory"
            .into()
    })
}
pub fn setup(args: &[&str]) -> Result<()> {
    let validation_key = match args {
        [] | [""] => None,
        [key] => Some(*key),
        _ => return Err("expected at most one validation key".into()),
    };
    root()?;
    let user = service_user()?;
    for path in [STATE, SSH, WIREGUARD] {
        Directory::open(path.as_ref(), &[0], true)?.set_owner_mode(
            Uid::from_raw(0),
            Gid::from_raw(0),
            if path == SSH { 0o755 } else { 0o700 },
        )?;
    }
    Directory::open(
        Path::new("/opt/tako/networks"),
        &[0, user.uid.as_raw()],
        true,
    )?
    .set_owner_mode(user.uid, user.gid, 0o700)?;
    ssh_policy(
        Path::new("/etc/ssh"),
        &Directory::root("/etc/ssh")?,
        |config| {
            let mut sshd = Command::new("/usr/sbin/sshd");
            if let Some(key) = validation_key {
                sshd.args(["-h", key]);
            }
            sshd.args(["-t", "-f"])
                .arg(config)
                .output()
                .is_ok_and(|o| o.status.success())
        },
    )
}

// These are separate short-lived installer processes. Discard root permanently
// before writing any file under the service account's control.
fn as_service(user: &User) -> Result<()> {
    setgroups(&[])?;
    setgid(user.gid)?;
    setuid(user.uid)?;
    Ok(())
}

pub fn enroll() -> Result<()> {
    root()?;
    let user = service_user()?;
    let owners = &[0, user.uid.as_raw()];
    let data = Directory::open(DATA.as_ref(), owners, false)?;
    let home = Directory::open(&user.dir, owners, false)?;
    let key = bounded(io::stdin(), 16384)?;
    as_service(&user)?;
    append_key(&data, &home, user.uid, &key).map_err(|_| {
        "unsafe or unavailable SSH enrollment files; existing files must belong to the service user"
            .into()
    })
}

fn append_key(data: &Directory, home: &Directory, uid: Uid, key: &[u8]) -> Result<()> {
    require(
        !key.is_empty()
            && key.len() <= 16384
            && !key.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)),
        "enrollment requires one public key line",
    )?;
    let ssh = home.ssh(uid)?;
    // Validate and lock both destinations before changing either one.
    let management = data.locked("management-authorized-keys", uid.as_raw(), false)?;
    let authorized = ssh.locked("authorized_keys", uid.as_raw(), false)?;
    let pending = [
        pending_key(&management, key)?,
        pending_key(&authorized, key)?,
    ];
    for (mut file, suffix) in [management, authorized].into_iter().zip(pending) {
        fchown(&file, None, Some(Gid::effective()))?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(&suffix)?;
        file.sync_all()?;
    }
    ssh.set_owner_mode(uid, Gid::effective(), 0o700)
}

fn pending_key(file: &File, key: &[u8]) -> Result<Vec<u8>> {
    let content = bounded(file, MAX_BYTES)?;
    if content
        .split(|b| *b == b'\n')
        .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == key)
    {
        return Ok(vec![]);
    }
    let mut suffix = Vec::new();
    if !content.is_empty() && !content.ends_with(b"\n") {
        suffix.push(b'\n');
    }
    suffix.extend_from_slice(key);
    suffix.push(b'\n');
    require(
        content.len() + suffix.len() <= MAX_BYTES,
        "enrollment file too large",
    )?;
    Ok(suffix)
}

const POLICY: &str = concat!(
    "Match User tako\n",
    "    AuthorizedKeysCommand /usr/local/libexec/tako/tako-network-helper --authorized-keys %u\n",
    "    AuthorizedKeysCommandUser tako\n",
    "Match all\n",
);
const POLICY_FILE: &str = "00-tako-network.conf";

fn managed(policy: &str) -> bool {
    policy == POLICY
        || policy
            == POLICY.replace(
                "tako-network-helper --authorized-keys",
                "network-authorized-keys",
            )
        || policy
            .strip_prefix("Match User tako\n    AuthorizedKeysFile ")
            .and_then(|s| s.strip_suffix(" /etc/ssh/tako-network/authorized_keys\nMatch all\n"))
            .is_some_and(|s| !s.contains('\n'))
}

fn read_config(path: &Path, included: bool) -> Result<Option<(String, u32)>> {
    let uid = Uid::effective().as_raw();
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !included => return Ok(None),
        other => other?,
    };
    // AlmaLinux symlinks its distribution crypto policy, which may also be
    // hard-linked. Never follow links on files that we replace.
    let mut flags = nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW;
    if included && meta.is_symlink() {
        require(meta.uid() == uid, "unsafe SSH configuration symlink")?;
        flags &= !nix::libc::O_NOFOLLOW;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let info = file.metadata()?;
    require(
        info.is_file()
            && (included || info.nlink() == 1)
            && info.uid() == uid
            && info.mode() & 0o022 == 0
            && info.len() <= MAX_BYTES as u64,
        "unsafe SSH configuration file",
    )?;
    Ok(Some((text(&file)?, info.mode() & 0o777)))
}

fn inspect(ssh: &Path, policy: &Path, content: &str, seen: &mut BTreeSet<PathBuf>) -> Result<()> {
    for line in content
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        let end = line
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(line.len());
        let (keyword, rest) = line.split_at(end);
        require(!keyword.is_empty(), "unsupported SSH configuration syntax")?;
        let rest = rest.trim_start();
        let args = shlex::split(rest.strip_prefix('=').unwrap_or(rest))
            .ok_or("unsupported SSH configuration syntax")?;
        if keyword.eq_ignore_ascii_case("AuthorizedKeysCommand") {
            require(
                args == ["none"],
                "existing AuthorizedKeysCommand requires administrator integration",
            )?;
        } else if keyword.eq_ignore_ascii_case("Include") {
            for arg in args {
                let pattern = ssh.join(arg);
                let paths = glob::glob(pattern.to_str().ok_or("invalid SSH include")?)
                    .map_err(|_| "invalid SSH include")?;
                for entry in paths {
                    let path = entry.map_err(|_| "unreadable SSH include")?;
                    if path == policy || !seen.insert(path.clone()) {
                        continue;
                    }
                    require(seen.len() <= 256, "too many SSH configuration includes")?;
                    let (contents, _) = read_config(&path, true)?.ok_or("missing SSH include")?;
                    inspect(ssh, policy, &contents, seen)?;
                }
            }
        }
    }
    Ok(())
}

fn ssh_policy(
    ssh: &Path,
    config_dir: &Directory,
    validate: impl FnOnce(&Path) -> bool,
) -> Result<()> {
    let path = ssh.join("sshd_config");
    let parts = ssh.join("sshd_config.d");
    let policy = parts.join(POLICY_FILE);
    let uid = Uid::effective().as_raw();
    let policy_dir = config_dir.child(Path::new("sshd_config.d"), &[uid], false)?;
    let existing = read_config(&policy, false)?;
    let mode = if let Some((old, mode)) = &existing {
        require(
            managed(old),
            "refusing to replace an administrator-owned network SSH policy",
        )?;
        *mode
    } else {
        0o644
    };
    let (original, config_mode) = read_config(&path, false)?.ok_or("missing sshd_config")?;
    inspect(ssh, &policy, &original, &mut BTreeSet::from([path.clone()]))?;
    let include = format!("Include {}\n", policy.display());
    let updated = if original.starts_with(&include) {
        original.clone()
    } else {
        include + &original
    };
    let save_config =
        |contents: &str| config_dir.replace("sshd_config", contents.as_bytes(), config_mode);
    let save_policy = |contents: &str| policy_dir.replace(POLICY_FILE, contents.as_bytes(), mode);
    if save_policy(POLICY).is_err() || save_config(&updated).is_err() || !validate(&path) {
        let restored = save_config(&original);
        let restored_policy = match existing {
            Some((old, _)) => save_policy(&old),
            None => policy_dir.remove(POLICY_FILE),
        };
        require(
            restored.is_ok() && restored_policy.is_ok(),
            "SSH configuration rollback incomplete",
        )?;
        return Err("SSH configuration validation failed; original policy restored".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
