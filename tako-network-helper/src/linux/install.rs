//! Installer-only operations. None are reachable through the helper socket.
use super::{
    MAX_BYTES, Result, SSH, STATE, WIREGUARD,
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
                "/usr/local/libexec/tako/tako-agent",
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
    configure_ssh(Policy::Install, validation_key)
}

pub fn uninstall_ssh() -> Result<()> {
    root()?;
    configure_ssh(Policy::Remove, None)
}

enum Policy {
    Install,
    Remove,
}

fn configure_ssh(action: Policy, validation_key: Option<&str>) -> Result<()> {
    ssh_policy(
        action,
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
    let home = Directory::open(&user.dir, owners, false)?;
    let key = bounded(io::stdin(), 16384)?;
    as_service(&user)?;
    append_key(&home, user.uid, &key).map_err(|_| {
        "unsafe or unavailable SSH enrollment files; existing files must belong to the service user"
            .into()
    })
}

fn append_key(home: &Directory, uid: Uid, key: &[u8]) -> Result<()> {
    require(
        !key.is_empty()
            && key.len() <= 16384
            && !key.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)),
        "enrollment requires one public key line",
    )?;
    let ssh = home.ssh(uid)?;
    let authorized = ssh.locked("authorized_keys", uid.as_raw(), false)?;
    let suffix = pending_key(&authorized, key)?;
    let mut authorized = authorized;
    fchown(&authorized, None, Some(Gid::effective()))?;
    authorized.set_permissions(Permissions::from_mode(0o600))?;
    authorized.write_all(&suffix)?;
    authorized.sync_all()?;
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
    "    AuthorizedKeysCommand /usr/local/libexec/tako/tako-network --authorized-keys %u\n",
    "    AuthorizedKeysCommandUser tako\n",
    "Match all\n",
);
const POLICY_FILE: &str = "00-tako-network.conf";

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
    action: Policy,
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
    if matches!(action, Policy::Remove) && existing.is_none() {
        return Ok(());
    }
    let mode = if let Some((old, mode)) = &existing {
        require(
            old == POLICY,
            "refusing to replace an administrator-owned network SSH policy",
        )?;
        *mode
    } else {
        0o644
    };
    let (original, config_mode) = read_config(&path, false)?.ok_or("missing sshd_config")?;
    let include = format!("Include {}\n", policy.display());
    let updated = match action {
        Policy::Install => {
            inspect(ssh, &policy, &original, &mut BTreeSet::from([path.clone()]))?;
            format!(
                "{include}{}",
                original.strip_prefix(&include).unwrap_or(&original)
            )
        }
        // Only undo the directive that setup prepends. Preserve all other
        // host configuration, including later administrator changes.
        Policy::Remove => original
            .strip_prefix(&include)
            .unwrap_or(&original)
            .to_owned(),
    };
    let save_config =
        |contents: &str| config_dir.replace("sshd_config", contents.as_bytes(), config_mode);
    let save_policy = |contents: &str| policy_dir.replace(POLICY_FILE, contents.as_bytes(), mode);
    let change = match action {
        Policy::Install => save_policy(POLICY).and_then(|_| save_config(&updated)),
        Policy::Remove => save_config(&updated).and_then(|_| policy_dir.remove(POLICY_FILE)),
    };
    if change.is_err() || !validate(&path) {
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
