//! Unprivileged oneshot. The installer and the host helpers are never run
//! from a downloaded release. A durable pending record precedes the switch.
#[path = "updater/download.rs"]
mod download;
#[path = "updater/systemd.rs"]
mod systemd;
#[path = "../../release/trust.rs"]
mod trust;
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tako_broker::rollout::{Attempt, Release};
use tako_server::rollout::{self, Query, ROOT, Reply};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const FILES: [&str; 8] = [
    "tako-image-worker",
    "tako-agent",
    "tako-proxy",
    "tako-runtime",
    "roka",
    "roka-runtime",
    "roka-run",
    "version.json",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    version: String,
    breaking: bool,
    safe_patch: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    automatic: bool,
    pin: Option<String>,
    window_utc: Option<[u8; 2]>,
}

impl Policy {
    fn in_window(&self, hour: u8) -> Result<bool> {
        let Some([start, end]) = self.window_utc else {
            return Ok(true);
        };
        if start >= 24 || end >= 24 || start == end {
            return Err("invalid UTC maintenance window".into());
        }
        Ok(if start < end {
            (start..end).contains(&hour)
        } else {
            hour >= start || hour < end
        })
    }

    fn should_poll(&self, installed: &Version, mode: Mode) -> bool {
        self.pin.as_deref() != Some(&installed.version)
            && (mode != Mode::Automatic || self.automatic && !installed.version.contains('-'))
    }

    fn permits(&self, old: &Version, new: &Version, mode: Mode) -> Result<bool> {
        if self.pin.as_deref().is_some_and(|v| v != new.version) {
            return Ok(false);
        }
        let (a, b) = (numbers(&old.version)?, numbers(&new.version)?);
        if mode == Mode::Automatic {
            return Ok(self.automatic
                && new.safe_patch
                && !new.breaking
                && !new.version.contains('-')
                && !old.version.contains('-')
                && a[..2] == b[..2]
                && b[2] > a[2]);
        }
        if mode != Mode::Approved && (new.breaking || a[0] != b[0] || b < a) {
            return Err("release needs explicit approval with --allow-breaking".into());
        }
        Ok(true)
    }
}
fn numbers(s: &str) -> Result<[u32; 3]> {
    let base = s.split_once('-').map_or(s, |v| v.0);
    let ns: Vec<u32> = base
        .split('.')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    ns.try_into().map_err(|_| "invalid release version".into())
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Automatic,
    Manual,
    Approved,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Component {
    Runtime,
    Agent,
    Proxy,
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}
fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}
fn link(root: &Path, name: &str, id: &str) -> Result<()> {
    if !valid_id(id) {
        return Err("invalid release identity".into());
    }
    let staging = root.join(format!(".{name}.new"));
    match fs::remove_file(&staging) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    symlink(id, &staging)?;
    fs::rename(staging, root.join(name))?;
    sync(root)
}
fn current(root: &Path) -> Result<String> {
    let id = fs::read_link(root.join("current"))?
        .into_os_string()
        .into_string()
        .map_err(|_| "invalid release link")?;
    if !valid_id(&id) {
        return Err("invalid release identity".into());
    }
    Ok(id)
}

fn version(path: &Path) -> Result<Version> {
    let meta: Version = serde_json::from_reader(File::open(path.join("version.json"))?)?;
    numbers(&meta.version)?;
    Ok(meta)
}

fn stage(root: &Path, source: &Path, id: &str) -> Result<PathBuf> {
    if !valid_id(id) {
        return Err("invalid release identity".into());
    }
    let release = root.join(id);
    version(source)?;
    if release.exists() {
        for name in FILES {
            if digest(&release.join(name))? != digest(&source.join(name))? {
                return Err("installed release does not match verified bundle".into());
            }
        }
        return Ok(release);
    }
    let previous = current(root).ok().map(|id| root.join(id));
    let temp = tempfile::Builder::new()
        .prefix("install-")
        .tempdir_in(root)?;
    for name in FILES {
        let file = source.join(name);
        let meta = fs::symlink_metadata(&file)?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(format!("missing regular artifact: {name}").into());
        }
        let target = temp.path().join(name);
        let mode = if name == "version.json" { 0o444 } else { 0o555 };
        // Releases are immutable. Keep an unchanged executable's identity so
        // lazy image workers can stay warm across unrelated releases. Never
        // follow a symlink or change an existing inode's permissions.
        if let Some(path) = previous.as_ref().map(|dir| dir.join(name))
            && let Ok(old) = path.symlink_metadata()
            && old.is_file()
            && old.mode() & 0o7777 == mode
            && old.len() == meta.len()
            && digest(&path)? == digest(&file)?
            && fs::hard_link(path, &target).is_ok()
        {
            continue;
        }
        fs::copy(file, &target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
        File::open(target)?.sync_all()?;
    }
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
    sync(temp.path())?;
    fs::rename(temp.path(), &release)?;
    sync(root)?;
    Ok(release)
}

fn digest(path: &Path) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let mut f = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().to_vec())
}

#[derive(Serialize, Deserialize)]
struct Pending {
    previous: String,
    changed: Vec<Component>,
}
fn finish(root: &Path) -> Result<()> {
    fs::remove_file(root.join("pending.json"))?;
    sync(root)
}

fn recover(root: &Path, mut activate: impl FnMut(Component) -> Result<()>) -> Result<bool> {
    let path = root.join("pending.json");
    if !path.try_exists()? {
        return Ok(false);
    }
    let record: Pending = serde_json::from_reader(File::open(path)?)?;
    if !valid_id(&record.previous) {
        return Err("invalid recovery record".into());
    }
    version(&root.join(&record.previous))?;
    link(root, "current", &record.previous)?;
    let mut failures = Vec::new();
    for c in record.changed {
        if let Err(error) = activate(c) {
            failures.push(format!("{c:?}: {error}"));
        }
    }
    if !failures.is_empty() {
        return Err(format!("rollback incomplete: {}", failures.join(", ")).into());
    }
    finish(root)?;
    Ok(true)
}

#[cfg(test)]
fn apply(root: &Path, id: &str, activate: impl FnMut(Component) -> Result<()>) -> Result<()> {
    apply_checked(root, id, activate, || Ok(()))
}

fn apply_checked(
    root: &Path,
    id: &str,
    mut activate: impl FnMut(Component) -> Result<()>,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let old = current(root)?;
    if id == old {
        return Ok(());
    }
    if !valid_id(id) {
        return Err("invalid release identity".into());
    }
    let different = |name: &str| -> Result<bool> {
        let before = root.join(&old).join(name);
        let after = root.join(id).join(name);
        let a = before.metadata()?;
        let b = after.metadata()?;
        if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
            return Ok(false);
        }
        Ok(digest(&before)? != digest(&after)?)
    };
    let mut changed = Vec::new();
    if different("roka-runtime")? || different("roka-run")? {
        changed.push(Component::Runtime)
    }
    if different("tako-agent")? {
        changed.push(Component::Agent)
    }
    if different("tako-proxy")? {
        changed.push(Component::Proxy)
    }
    let record = Pending {
        previous: old,
        changed,
    };
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    tmp.write_all(&serde_json::to_vec(&record)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(root.join("pending.json"))?;
    sync(root)?;
    let result: Result<()> = (|| {
        link(root, "current", id)?;
        for &component in &record.changed {
            activate(component)?;
        }
        // Keep the rollback journal until the new agent has rejoined the
        // control log and checked the proxy, runtime and system workloads.
        verify()?;
        link(root, "previous", &record.previous)?;
        Ok(())
    })();
    if let Err(error) = result {
        recover(root, activate)?;
        return Err(format!("{error}. Reverted to previous release").into());
    }
    finish(root)?;
    // Retain exactly one verified rollback target, including after a power cut.
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if valid_id(&s) && s != id && s != record.previous && entry.file_type()?.is_dir() {
            if let Err(error) = fs::remove_dir_all(entry.path()) {
                eprintln!("Old release cleanup: {error}");
            }
        }
    }
    Ok(())
}

fn policy() -> Result<Policy> {
    match File::open("/etc/tako/updates.json") {
        Ok(file) => Ok(serde_json::from_reader(file)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Policy::default()),
        Err(e) => Err(e.into()),
    }
}

// A timeout can abandon this attempt, never grant it. Agents retry their
// current observations on the control transport until the log advances.
fn authorize(attempt: Attempt) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        match rollout::consult(Query::Request(attempt))? {
            Reply::Granted => return Ok(Instant::now() < deadline),
            Reply::Retry => {
                eprintln!("Network readiness changed. Retrying at the next scheduled check.");
                return Ok(false);
            }
            Reply::Blocked => {
                eprintln!("Automatic rollout suspended or superseded. Check the updater journal.");
                return Ok(false);
            }
            Reply::Wait => std::thread::sleep(Duration::from_secs(1)),
            Reply::Healthy => return Err("unexpected rollout response".into()),
        }
    }
    eprintln!("No committed update turn. Retrying at the next scheduled check.");
    Ok(false)
}

fn verify_rollout(attempt: Option<Attempt>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut healthy = false;
    while Instant::now() < deadline {
        // Agent replacement closes the local connection and may require
        // another leader election. Require two consecutive healthy samples.
        let ready = matches!(
            rollout::consult(attempt.map_or(Query::Manual, Query::Verify)),
            Ok(Reply::Healthy)
        );
        if healthy && ready {
            return Ok(());
        }
        healthy = ready;
        std::thread::sleep(Duration::from_secs(2));
    }
    Err("server failed post-update health checks".into())
}

fn mark_attempt(mut lock: &File, attempt: Attempt) -> Result<()> {
    // After a crash, the agent can distinguish a cancelled wait from an
    // attempted activation. The same inode stays locked through rollback.
    lock.set_len(0)?;
    lock.write_all(&attempt.nonce)?;
    lock.sync_all()?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let root = Path::new(ROOT);
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(root.join("lock"))?;
    lock.try_lock()
        .map_err(|_| "another update is in progress")?;
    // Agents can observe flock and the nonce, but cannot change either file.
    lock.set_permissions(fs::Permissions::from_mode(0o644))?;
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args == ["recover"] {
        // Ordered before every component at boot. No controller is running yet.
        recover(root, |_| Ok(()))?;
        return Ok(());
    }
    if let [command, source, id] = args.as_slice()
        && command == "seed"
    {
        recover(root, |_| Ok(()))?;
        stage(root, Path::new(source), id)?;
        if let Ok(previous) = current(root)
            && previous != *id
        {
            link(root, "previous", &previous)?;
        }
        return link(root, "current", id);
    }
    if recover(root, systemd::activate)? {
        return Err("recovered an interrupted update".into());
    }
    let mode = match args.first().map(String::as_str) {
        Some("automatic") => Mode::Automatic,
        Some("approved") => Mode::Approved,
        Some("manual") => Mode::Manual,
        _ => return Err("expected automatic, manual, approved or recover".into()),
    };
    let settings = policy()?;
    let automatic = mode == Mode::Automatic;
    if automatic
        && (!settings.automatic || !settings.in_window(time::OffsetDateTime::now_utc().hour())?)
    {
        return Ok(());
    }
    let old = current(root)?;
    let base = version(&root.join(&old))?;
    if !settings.should_poll(&base, mode) {
        println!("Keeping installed version {}", base.version);
        return Ok(());
    }
    let Some(download::Download {
        bundle,
        id,
        manifest,
    }) = download::verified(root, &old, &base, mode).await?
    else {
        return Ok(());
    };
    let candidate = version(bundle.path())?;
    if !settings.permits(&base, &candidate, mode)? {
        if automatic {
            return Ok(());
        }
        return Err("release blocked by the local version pin".into());
    }
    stage(root, bundle.path(), &id)?;
    drop(bundle);
    if automatic {
        // The CLI holds this directory lock on every host during an attended
        // rollout. It is independent of the agent and the release symlink.
        let maintenance = File::open("/etc/tako")?;
        match maintenance.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock) => return Ok(()),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
        let attempt = Attempt {
            release: Release {
                version: numbers(&candidate.version)?,
                manifest,
            },
            archive: hex::decode(&id)?
                .try_into()
                .map_err(|_| "invalid archive digest")?,
            nonce,
        };
        if !authorize(attempt)? {
            return Ok(());
        }
        let latest = policy()?;
        if !latest.in_window(time::OffsetDateTime::now_utc().hour())?
            || !latest.permits(&base, &candidate, mode)?
        {
            return Ok(());
        }
        mark_attempt(&lock, attempt)?;
        apply_checked(root, &id, systemd::activate, || {
            verify_rollout(Some(attempt))
        })?;
    } else {
        apply_checked(root, &id, systemd::activate, || verify_rollout(None))?;
    }
    println!("Tako Server {} installed", candidate.version);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn release(root: &Path, i: char, binary: &str) -> String {
        let id = i.to_string().repeat(64);
        let tmp = tempfile::tempdir().unwrap();
        for name in FILES {
            let text = if name == "version.json" {
                r#"{"version":"1.0.0","breaking":false,"safe_patch":false}"#
            } else if name == binary {
                "changed"
            } else {
                "stable"
            };
            fs::write(tmp.path().join(name), text).unwrap();
        }
        stage(root, tmp.path(), &id).unwrap();
        id
    }
    #[test]
    fn unchanged_workers_stay_warm_and_a_worker_update_restarts_no_controller() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let inode = |id: &str| {
            root.join(id)
                .join("tako-image-worker")
                .metadata()
                .unwrap()
                .ino()
        };
        let first = release(root, 'a', "");
        link(root, "current", &first).unwrap();
        let agent = release(root, 'b', "tako-agent");
        assert_eq!(inode(&first), inode(&agent));
        apply(root, &agent, |c| {
            assert_eq!(c, Component::Agent);
            Ok(())
        })
        .unwrap();
        let stable = release(root, 'c', "");
        apply(root, &stable, |c| {
            assert_eq!(c, Component::Agent);
            Ok(())
        })
        .unwrap();
        assert_eq!(inode(&agent), inode(&stable));
        let worker = release(root, 'd', "tako-image-worker");
        apply(root, &worker, |_| unreachable!()).unwrap();
        assert_ne!(inode(&stable), inode(&worker));
    }

    #[test]
    fn rollback_is_idempotent_and_restarts_only_changed_components() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let base = release(root, 'a', "");
        let target = release(root, 'b', "tako-proxy");
        link(root, "current", &base).unwrap();
        let mut calls = Vec::new();
        assert!(
            apply(root, &target, |c| {
                calls.push((c, current(root)?));
                if calls.len() == 1 {
                    Err("failed startup".into())
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        assert_eq!(
            calls,
            [
                (Component::Proxy, target.clone()),
                (Component::Proxy, base.clone())
            ]
        );
        assert_eq!(current(root).unwrap(), base);
        assert!(!recover(root, |_| unreachable!()).unwrap());
        apply(root, &target, |c| {
            assert_eq!(c, Component::Proxy);
            Ok(())
        })
        .unwrap();
        apply(root, &target, |_| unreachable!()).unwrap();
        assert_eq!(current(root).unwrap(), target);
    }
    #[test]
    fn crash_after_switch_and_interrupted_recovery_preserve_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let base = release(root, 'a', "");
        let target = release(root, 'b', "roka-runtime");
        link(root, "current", &base).unwrap();
        assert!(
            std::panic::catch_unwind(|| apply(root, &target, |_| panic!("power cut"))).is_err()
        );
        assert_eq!(current(root).unwrap(), target);
        assert!(recover(root, |_| Err("service unavailable".into())).is_err());
        assert_eq!(current(root).unwrap(), base);
        assert!(
            recover(root, |c| {
                assert_eq!(c, Component::Runtime);
                Ok(())
            })
            .unwrap()
        );
        assert!(!recover(root, |_| unreachable!()).unwrap());
    }
    #[test]
    fn post_update_failure_rolls_back_before_releasing_the_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let base = release(root, 'a', "");
        let target = release(root, 'b', "tako-agent");
        link(root, "current", &base).unwrap();
        let mut activations = vec![];
        let lock = File::create(root.join("lock")).unwrap();
        lock.try_lock().unwrap();
        let attempt = Attempt {
            nonce: [4; 16],
            archive: [0xbb; 32],
            release: Release {
                version: [1, 0, 1],
                manifest: [7; 32],
            },
        };
        mark_attempt(&lock, attempt).unwrap();
        assert_eq!(fs::read(root.join("lock")).unwrap(), attempt.nonce);
        let result = apply_checked(
            root,
            &target,
            |c| {
                activations.push((c, current(root)?));
                Ok(())
            },
            || {
                assert!(root.join("pending.json").exists());
                assert!(File::open(root.join("lock"))?.try_lock_shared().is_err());
                Err("unhealthy after restart".into())
            },
        );
        assert!(result.is_err());
        assert_eq!(current(root).unwrap(), base);
        assert_eq!(
            activations,
            [(Component::Agent, target), (Component::Agent, base)]
        );
        assert!(!root.join("pending.json").exists());
    }

    #[test]
    fn automation_accepts_only_opted_in_forward_stable_patches() {
        let version = |v: &str| Version {
            version: v.into(),
            breaking: false,
            safe_patch: true,
        };
        let mut policy = Policy {
            window_utc: Some([22, 3]),
            ..Default::default()
        };
        assert!(policy.in_window(0).unwrap() && policy.in_window(22).unwrap());
        assert!(!policy.in_window(3).unwrap());
        let old = version("1.2.3");
        let new = version("1.2.4");
        assert!(!policy.permits(&old, &new, Mode::Automatic).unwrap());
        assert!(!policy.should_poll(&old, Mode::Automatic));
        policy.automatic = true;
        assert!(policy.should_poll(&old, Mode::Automatic));
        assert!(!policy.should_poll(&version("0.0.0-abcdef1"), Mode::Automatic));
        assert!(policy.should_poll(&version("0.0.0-abcdef1"), Mode::Manual));
        assert!(policy.permits(&old, &new, Mode::Automatic).unwrap());
        for v in ["1.2.3", "1.2.2", "1.3.0", "2.0.0", "1.2.4-test"] {
            assert!(!policy.permits(&old, &version(v), Mode::Automatic).unwrap());
        }
        assert!(
            policy
                .permits(&old, &version("2.0.0"), Mode::Manual)
                .is_err()
        );
        policy.pin = Some("1.2.3".into());
        assert!(!policy.should_poll(&old, Mode::Automatic));
        assert!(!policy.should_poll(&old, Mode::Manual));
        assert!(!policy.permits(&old, &new, Mode::Approved).unwrap());
    }
}
