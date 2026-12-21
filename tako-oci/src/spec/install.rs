//! An installation is the successful job's OverlayFS upper, including whiteouts,
//! links and files written by lifecycle scripts. It is never mounted writable
//! again. Consumers put their own private upper over it and the original image.
use super::{
    Spec,
    files::{directory, private_dir, unmount},
};
use crate::{install_scope, valid_id};
use rustix::fs::{self as sys, Mode, OFlags, RenameFlags};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{self as unix, DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

type Result<T> = std::result::Result<T, String>;
fn error(e: impl std::fmt::Display) -> String {
    format!("OCI install: {e}")
}

fn identity(image: &str, scope: &str) -> Result<Vec<u8>> {
    if !valid_id(scope) {
        return Err("Invalid package cache ID".into());
    }
    // A change of subordinate ID mappings invalidates installed ownership.
    let uid = fs::read_to_string("/proc/self/uid_map").map_err(error)?;
    let gid = fs::read_to_string("/proc/self/gid_map").map_err(error)?;
    serde_json::to_vec(&(image, scope, uid, gid)).map_err(error)
}

pub(crate) fn present(root: &Path, key: &str, image: &str, scope: &str) -> Result<bool> {
    if !valid_id(key) {
        return Err("Invalid installation ID".into());
    }
    let expected = identity(image, scope)?;
    let layer = root.join("prepared").join(key);
    if !layer.try_exists().map_err(error)? {
        return Ok(false);
    }
    private_dir(&layer)?;
    let marker = match sys::open(
        layer.join("install.json"),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(e) => return Err(error(e)),
    };
    let mut actual = Vec::new();
    marker
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut actual)
        .map_err(error)?;
    Ok(actual == expected && directory(&layer.join("upper")).is_ok())
}

pub(super) fn lower(root: &Path, spec: &Spec, image: &str) -> Result<Option<PathBuf>> {
    let Some(key) = spec.option("tako-prepared") else {
        return Ok(None);
    };
    let data = spec
        .labels
        .get("sh.tako.data")
        .ok_or("Missing application identity")?;
    if !present(root, key, image, &install_scope(data))? {
        return Err("Missing installation for this application and image".into());
    }
    Ok(Some(root.join("prepared").join(key).join("upper")))
}

pub(crate) fn commit(bundle: &Path, key: &str, image: &str, scope: &str) -> Result<()> {
    let layer = unmount(bundle)?;
    publish(&crate::data_dir(), &layer, key, image, scope)
}

fn publish(root: &Path, layer: &Path, key: &str, image: &str, scope: &str) -> Result<()> {
    if !valid_id(key) || layer != root.join("writable").join(key) {
        return Err("Invalid installation task".into());
    }
    let prepared = root.join("prepared");
    let parent = private_dir(&prepared)?;
    let stage = private_dir(layer)?;
    directory(&layer.join("upper"))?;
    fs::remove_dir_all(layer.join("work")).map_err(error)?;
    let mut marker = File::create_new(layer.join("install.json")).map_err(error)?;
    marker.write_all(&identity(image, scope)?).map_err(error)?;
    marker.sync_all().map_err(error)?;
    stage.sync_all().map_err(error)?;
    sys::renameat_with(
        sys::CWD,
        layer,
        sys::CWD,
        prepared.join(key),
        RenameFlags::NOREPLACE,
    )
    .map_err(error)?;
    parent.sync_all().map_err(error)
}

fn create(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(error(e)),
    }
}

/// Bind only the leaf. Its parent and inactivity timestamp stay private even
/// when the image runs as root or switches to another UID on the next deploy.
pub(super) fn cache(root: &Path, scope: &str, user: &Value) -> Result<PathBuf> {
    if !valid_id(scope) {
        return Err("Invalid package cache ID".into());
    }
    let uid: u32 = serde_json::from_value(user["uid"].clone()).map_err(error)?;
    let gid: u32 = serde_json::from_value(user["gid"].clone()).map_err(error)?;
    let caches = root.join("install-cache");
    private_dir(&caches)?;
    let app = caches.join(scope);
    create(&app)?;
    let owner = private_dir(&app)?;
    let path = app.join(format!("{uid}-{gid}"));
    create(&path)?;
    let leaf = directory(&path)?;
    unix::fchown(&leaf, Some(uid), Some(gid)).map_err(error)?;
    leaf.set_permissions(fs::Permissions::from_mode(0o700))
        .map_err(error)?;
    owner.set_modified(SystemTime::now()).map_err(error)?;
    Ok(path)
}

pub(crate) fn abandoned(bundle: &Path, spec: &Spec) -> bool {
    spec.option("tako-install-cache").is_some()
        && bundle
            .join("name")
            .symlink_metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|stamp| stamp.elapsed().unwrap_or_default() > Duration::from_secs(3600))
}

#[derive(Default)]
pub(crate) struct Pins {
    pub prepared: HashSet<String>,
    pub caches: HashSet<String>,
}

impl Pins {
    pub fn pin(&mut self, id: &str, spec: &Spec) {
        if let Some(key) = spec.option("tako-prepared") {
            self.prepared.insert(key.to_owned());
        }
        if let Some(scope) = spec.option("tako-install-cache") {
            self.caches.insert(scope.to_owned());
            self.prepared.insert(id.to_owned());
        }
    }

    // Rename while the daemon excludes new mounts. The caller removes the
    // detached trees after releasing that lock. Recovery sweeps interrupted GC.
    pub fn retire(&self, root: &Path) -> Result<tempfile::TempDir> {
        self.retire_with_budget(root, 5 * 1024 * 1024 * 1024)
    }

    fn retire_with_budget(&self, root: &Path, budget: u64) -> Result<tempfile::TempDir> {
        const CACHE_TTL: Duration = Duration::from_secs(48 * 3600);
        let mut idle = Vec::new();
        let mut total = 0u64;
        if self.prepared.iter().any(|id| !valid_id(id)) {
            return Err("Invalid installation pin".into());
        }
        let trash = tempfile::Builder::new()
            .prefix(".retired-")
            .tempdir_in(root.join("writable"))
            .map_err(error)?;
        for (kind, keep) in [
            ("prepared", &self.prepared),
            ("install-cache", &self.caches),
        ] {
            let dir = root.join(kind);
            private_dir(&dir)?;
            for entry in fs::read_dir(dir).map_err(error)? {
                let entry = entry.map_err(error)?;
                let Some(id) = entry.file_name().into_string().ok().filter(|v| valid_id(v)) else {
                    continue;
                };
                if keep.contains(&id) || !entry.file_type().map_err(error)?.is_dir() {
                    continue;
                }
                if kind == "install-cache" {
                    let used = entry.metadata().map_err(error)?.modified().map_err(error)?;
                    if used.elapsed().unwrap_or_default() < CACHE_TTL {
                        // Measure only unmounted caches. Install jobs may still
                        // be mutating the pinned scopes skipped above.
                        let size = crate::images::allocated(&entry.path()).unwrap_or_default();
                        total = total.saturating_add(size);
                        idle.push((used, size, entry.path(), id));
                        continue;
                    }
                }
                fs::rename(entry.path(), trash.path().join(format!("{kind}-{id}")))
                    .map_err(error)?;
            }
        }
        if total >= budget * 4 / 5 {
            idle.sort_by_key(|(used, ..)| *used);
            for (_, size, path, id) in idle {
                if total <= budget * 3 / 5 {
                    break;
                }
                fs::rename(path, trash.path().join(format!("install-cache-{id}")))
                    .map_err(error)?;
                total = total.saturating_sub(size);
            }
        }
        Ok(trash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn storage() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["writable", "prepared", "install-cache"] {
            create(&dir.path().join(sub)).unwrap();
        }
        dir
    }

    fn consumer(id: &str, data: &str) -> Spec {
        let mut spec = Spec::default();
        spec.options.insert("tako-prepared".into(), id.into());
        spec.labels.insert("sh.tako.data".into(), data.into());
        spec
    }

    #[test]
    fn publication_is_atomic_and_scoped_to_the_application_and_image() {
        let dir = storage();
        let root = dir.path();
        let id = "1".repeat(64);
        let scope = install_scope("/app/data");
        let task = root.join("writable").join(&id);
        let stage = || {
            create(&task).unwrap();
            create(&task.join("upper")).unwrap();
            create(&task.join("work")).unwrap();
        };
        stage();
        let spec = consumer(&id, "/app/data");
        let read = || lower(root, &spec, "img");
        assert!(read().is_err());
        fs::write(task.join("upper/generated"), "first").unwrap();
        publish(root, &task, &id, "img", &scope).unwrap();
        let path = read().unwrap().unwrap();
        assert!(!task.exists());
        assert!(lower(root, &spec, "wrong").is_err());
        assert!(lower(root, &consumer(&id, "/other/data"), "img").is_err());
        assert!(present(root, "../app", "img", &scope).is_err());
        stage();
        assert!(publish(root, &task, &id, "img", &scope).is_err());
        assert_eq!(fs::read_to_string(path.join("generated")).unwrap(), "first");
        let mut pins = Pins::default();
        pins.pin(&"2".repeat(64), &spec);
        pins.retire(root).unwrap().close().unwrap();
        assert!(path.exists());
        Pins::default().retire(root).unwrap().close().unwrap();
        assert!(!path.exists());
        assert!(!present(root, &id, "img", &scope).unwrap());
    }

    #[test]
    fn stale_reservations_only_expire_installers() {
        let dir = storage();
        let name = File::create_new(dir.path().join("name")).unwrap();
        let mut spec = Spec::default();
        spec.options
            .insert("tako-install-cache".into(), "1".repeat(64));
        assert!(!abandoned(dir.path(), &spec));
        name.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        assert!(abandoned(dir.path(), &spec));
        assert!(!abandoned(dir.path(), &Spec::default()));
    }

    #[test]
    fn pressure_can_evict_recent_downloads_but_never_an_active_install() {
        let dir = storage();
        let root = dir.path();
        let user = json!({"uid":rustix::process::geteuid().as_raw(), "gid":rustix::process::getegid().as_raw()});
        let active = install_scope("/active");
        let pinned = cache(root, &active, &user).unwrap();
        let idle = cache(root, &install_scope("/idle"), &user).unwrap();
        fs::write(idle.join("tarball"), [0u8; 8192]).unwrap();
        let mut pins = Pins::default();
        pins.caches.insert(active);
        pins.retire_with_budget(root, 100).unwrap().close().unwrap();
        assert!(pinned.exists());
        assert!(!idle.exists());
    }

    #[test]
    fn only_the_install_cache_survives_collection_until_idle() {
        let dir = storage();
        let root = dir.path();
        let scope = install_scope("/app/data");
        let user = json!({"uid":rustix::process::geteuid().as_raw(), "gid":rustix::process::getegid().as_raw()});
        let path = cache(root, &scope, &user).unwrap();
        fs::write(path.join("cached"), "payload").unwrap();
        assert!(
            !cache(root, &install_scope("/other/data"), &user)
                .unwrap()
                .join("cached")
                .exists()
        );
        let collect = |pins: Pins| pins.retire(root).unwrap().close().unwrap();
        collect(Pins::default());
        assert_eq!(
            fs::read(cache(root, &scope, &user).unwrap().join("cached")).unwrap(),
            b"payload"
        );
        directory(path.parent().unwrap())
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let mut spec = Spec::default();
        spec.options
            .insert("tako-install-cache".into(), scope.clone());
        let mut pins = Pins::default();
        pins.pin(&"c".repeat(64), &spec);
        collect(pins);
        assert!(path.exists());
        collect(Pins::default());
        assert!(!path.exists());
        assert!(cache(root, "../", &user).is_err());
        create(path.parent().unwrap()).unwrap();
        unix::symlink(root, &path).unwrap();
        assert!(cache(root, &scope, &user).is_err());
    }

    #[test]
    #[ignore = "run under unshare --user --map-root-user --mount --propagation private"]
    fn overlay_preserves_install_changes_and_isolates_replicas() {
        use crate::spec::files::overlay;
        use rustix::mount::{UnmountFlags, unmount};
        let dir = storage();
        let root = dir.path();
        let base = root.join("image");
        create(&base).unwrap();
        fs::write(base.join("removed"), "").unwrap();
        let mount = |id: &str, prepared: Option<&Path>| {
            let bundle = root.join(id);
            create(&bundle).unwrap();
            overlay(root, &bundle, id, &base, prepared).unwrap();
            bundle.join("rootfs")
        };
        let id = "1".repeat(64);
        let installer = mount(&id, None);
        fs::remove_file(installer.join("removed")).unwrap();
        fs::write(installer.join("generated"), "first").unwrap();
        create(&installer.join("node_modules")).unwrap();
        unix::symlink("../generated", installer.join("node_modules/package")).unwrap();
        unmount(&installer, UnmountFlags::empty()).unwrap();
        publish(
            root,
            &root.join("writable").join(&id),
            &id,
            "img",
            &install_scope("/data"),
        )
        .unwrap();
        let prepared = lower(root, &consumer(&id, "/data"), "img").unwrap();
        for instance in ["2", "3"] {
            let replica = mount(&instance.repeat(64), prepared.as_deref());
            assert!(!replica.join("removed").exists());
            assert_eq!(
                fs::read_to_string(replica.join("node_modules/package")).unwrap(),
                "first"
            );
            fs::write(replica.join("generated"), "changed").unwrap();
            unmount(&replica, UnmountFlags::empty()).unwrap();
        }
    }
}
