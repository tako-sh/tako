//! Production inputs live beside the app's replaceable data directory, never in an
//! app-writable release. Only source text and image identities are persisted;
//! interpolated environments remain in memory.
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{self, Mode, OFlags};
use serde::{Deserialize, Serialize};

use crate::{ComposeRuntime, digest, write_private};

// Preserve the old engine's preparation and its private source for rollback.
// Its image aliases cannot be used in the independent OCI image store.
pub(crate) const OCI_RECORD: &str = "oci.json";
pub(crate) const PREVIOUS_RECORD: &str = "current.json";

#[derive(Serialize, Deserialize)]
pub(crate) struct Prepared {
    // A single directory component allocated by tempfile under the private root.
    attempt: String,
    pub images: BTreeMap<String, String>,
    // Only locally built services have config IDs recoverable from the release.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    bundled_images: BTreeMap<String, String>,
}

impl ComposeRuntime {
    pub(crate) fn preparation_root(&self) -> Result<PathBuf, String> {
        let data = Path::new(
            self.env
                .get(crate::TAKO_APP_DATA_DIR_ENV)
                .ok_or("Compose requires an app data directory")?,
        );
        root_for(&self.directory, &self.config.file, data)
    }

    fn ensure_preparation_root(&self) -> Result<PathBuf, String> {
        let root = self.preparation_root()?;
        if root.starts_with(&self.directory) {
            return Err("Compose private data must be outside the source directory".into());
        }
        let private = root.parent().unwrap();
        // Keep deployment inputs outside data/, which belongs to the app.
        create_private_directory(private)?;
        create_private_directory(&root)?;
        write_private(
            &root.join("release.json"),
            &serde_json::to_vec(&self.directory).map_err(|e| e.to_string())?,
        )?;
        Ok(root)
    }

    pub(crate) fn needs_migration(&self) -> Result<bool, String> {
        let root = self.preparation_root()?;
        let exists = |name: &str| root.join(name).try_exists().map_err(|e| e.to_string());
        Ok(!exists(OCI_RECORD)? && exists(PREVIOUS_RECORD)?)
    }

    pub(crate) fn snapshot(&self) -> Result<(Self, tempfile::TempDir), String> {
        let root = self.ensure_preparation_root()?;
        let snapshot = tempfile::Builder::new()
            .prefix("prepared-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&root)
            .map_err(|e| e.to_string())?;
        // An image release has just one Compose template. Never walk or
        // capture the rest of an application-owned directory.
        let source = snapshot.path().to_owned();
        let previous = root
            .join(PREVIOUS_RECORD)
            .try_exists()
            .map_err(|e| e.to_string())?
            .then(|| read_record(&root, PREVIOUS_RECORD))
            .transpose()?;
        let path = match &previous {
            Some(record) => root.join(&record.attempt).join("compose.json"),
            None => self.directory.join(&self.config.file),
        };
        let directory = open_directory(path.parent().ok_or("Missing Compose directory")?)?;
        let file = fs::openat(
            &directory,
            path.file_name().ok_or("Missing Compose file")?,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|_| "Could not open Compose release template")?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err("Compose template must be a regular file without hard links".into());
        }
        let mut bytes = Vec::new();
        file.take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err("Compose source exceeds 16 MiB".into());
        }
        let raw = if previous.is_some() {
            serde_json::from_slice(&bytes).map_err(|_| "Invalid private Compose model")?
        } else {
            let mut yaml: serde_yaml_ng::Value =
                serde_yaml_ng::from_slice(&bytes).map_err(|_| "Invalid Compose YAML")?;
            yaml.apply_merge()
                .map_err(|_| "Invalid Compose YAML merge")?;
            serde_json::to_value(yaml).map_err(|_| "Invalid Compose YAML model")?
        };
        crate::validation::validate_source(&raw, &source, Some(&self.env))?;
        if let Some(record) = previous {
            // Never resolve a mutable tag to a different release during cutover.
            // A bundled service must still name its exact retained config ID.
            let services = raw["services"]
                .as_object()
                .ok_or("Missing private services")?;
            if services.keys().ne(record.images.keys()) {
                return Err("Private Compose service set changed".into());
            }
            for (service, definition) in services {
                let reference = definition["image"]
                    .as_str()
                    .ok_or("Missing private image")?;
                let bundled = crate::bundled_image_id(reference)?;
                if bundled.as_ref() != record.bundled_images.get(service)
                    || (bundled.is_none() && !crate::digest_pinned(reference))
                {
                    return Err(format!(
                        "Cannot migrate Compose service '{service}': redeploy with a retained bundle or a registry digest"
                    ));
                }
            }
        }
        write_private(
            &snapshot.path().join("compose.json"),
            &serde_json::to_vec(&raw).map_err(|e| e.to_string())?,
        )?;
        let mut runtime = self.clone();
        runtime.source = Some(source);
        Ok((runtime, snapshot))
    }

    pub(crate) fn commit_preparation(
        &self,
        snapshot: tempfile::TempDir,
        images: BTreeMap<String, String>,
    ) -> Result<(), String> {
        let record = Prepared {
            attempt: snapshot
                .path()
                .file_name()
                .unwrap()
                .to_str()
                .ok_or("Invalid preparation directory")?
                .into(),
            images,
            bundled_images: self.bundled_images.clone(),
        };
        let root = self.preparation_root()?;
        let mut file = tempfile::NamedTempFile::new_in(&root).map_err(|e| e.to_string())?;
        file.write_all(&serde_json::to_vec(&record).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        file.as_file().sync_all().map_err(|e| e.to_string())?;
        // A release's first successful preparation remains authoritative for
        // deployment, restart, and rollback. Concurrent attempts may finish in
        // either order, but must never replace the winner's source or images.
        // Keep the source before publishing; a crash can leave an unused copy,
        // but cannot publish a pointer that TempDir cleanup would invalidate.
        let source = snapshot.keep();
        match file.persist_noclobber(root.join(OCI_RECORD)) {
            Ok(_) => File::open(root)
                .and_then(|directory| directory.sync_all())
                .map_err(|e| e.to_string()),
            Err(error) => {
                let _ = std::fs::remove_dir_all(source);
                if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                    self.prepared().map(|_| ())
                } else {
                    Err(error.to_string())
                }
            }
        }
    }

    pub(crate) fn prepared(&self) -> Result<(Self, BTreeMap<String, String>), String> {
        let root = self.ensure_preparation_root()?;
        let record = read_record(&root, OCI_RECORD)?;
        let mut runtime = self.clone();
        runtime.source = Some(root.join(&record.attempt));
        runtime.bundled_images = record.bundled_images;
        Ok((runtime, record.images))
    }
}

fn read_record(root: &Path, name: &str) -> Result<Prepared, String> {
    let file = File::from(
        fs::openat(
            open_directory(root)?,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| format!("Compose release was not prepared: {e}"))?,
    );
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return Err("Invalid private Compose preparation record".into());
    }
    let record: Prepared = serde_json::from_reader(BufReader::new(file))
        .map_err(|_| "Invalid private Compose preparation record")?;
    if !record.attempt.starts_with("prepared-")
        || !record
            .attempt
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("Invalid private Compose preparation directory".into());
    }
    Ok(record)
}

pub(crate) fn root_for(directory: &Path, file: &str, data: &Path) -> Result<PathBuf, String> {
    let private = app_preparations(data)?;
    Ok(private.join(digest(&format!("{}\n{file}", directory.display()))))
}

fn app_preparations(app_data: &Path) -> Result<PathBuf, String> {
    // TAKO_DATA_DIR is <app root>/data/app. Preparations belong to the app
    // lifecycle, but are deployment artifacts rather than restorable app data.
    Ok(app_data
        .parent()
        .and_then(Path::parent)
        .ok_or("Invalid app data directory")?
        .join("compose"))
}

/// Every committed Compose preparation is a rollback pin until its release
/// is deleted. A snapshot without an atomic OCI record has no approved IDs.
pub fn retained_image_aliases(app_data: &Path) -> Result<Vec<String>, String> {
    let root = app_preparations(app_data)?;
    if !root.try_exists().map_err(|e| e.to_string())? {
        return Ok(Vec::new());
    }
    let mut aliases = std::collections::BTreeSet::new();
    let root_dir = open_directory(&root)?;
    let private = |file: &File| -> Result<(), String> {
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("Expected a private Compose preparation".into());
        }
        Ok(())
    };
    private(&root_dir)?;
    for entry in std::fs::read_dir(&root).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if name.as_encoded_bytes().starts_with(b".remove-") {
            continue;
        }
        let directory = File::from(
            fs::openat(
                &root_dir,
                &name,
                OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::RDONLY,
                Mode::empty(),
            )
            .map_err(|e| e.to_string())?,
        );
        private(&directory)?;
        let file = match fs::openat(
            &directory,
            OCI_RECORD,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(e.to_string()),
        };
        private(&file)?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err("Invalid private Compose preparation record".into());
        }
        let record: Prepared = serde_json::from_reader(BufReader::new(file))
            .map_err(|_| "Invalid private Compose preparation record")?;
        aliases.extend(record.images.into_values());
    }
    Ok(aliases.into_iter().collect())
}

/// Remove private inputs only after the caller has verified that no containers
/// reference this release. Includes interrupted preparation attempts.
pub fn remove_release_preparations(release: &Path, app_data: &Path) -> Result<(), String> {
    let root = app_preparations(app_data)?;
    if !root.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    create_private_directory(&root)?;
    for entry in std::fs::read_dir(&root).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        create_private_directory(&path)?;
        if path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b".remove-"))
        {
            std::fs::remove_dir_all(path).map_err(|e| e.to_string())?;
            continue;
        }
        let record = path.join("release.json");
        if !record.exists() {
            continue;
        }
        let directory: PathBuf =
            serde_json::from_slice(&std::fs::read(record).map_err(|e| e.to_string())?)
                .map_err(|_| "Invalid private Compose release record")?;
        if directory.starts_with(release) {
            let removed = tempfile::Builder::new()
                .prefix(".remove-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in(&root)
                .map_err(|e| e.to_string())?;
            // A later preparation must never reuse a partially deleted snapshot.
            std::fs::rename(path, removed.path().join("tree")).map_err(|e| e.to_string())?;
            removed.close().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn create_private_directory(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.to_string()),
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| "Compose preparation directory must not be a symlink")?;
    let metadata = dir.metadata().map_err(|e| e.to_string())?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err(
            "Compose preparation directory must be service-owned and private (0700)".into(),
        );
    }
    Ok(())
}

fn open_directory(path: &Path) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("Compose source directory must be absolute".into());
    }
    let mut directory = File::open("/").map_err(|e| e.to_string())?;
    for component in path.components() {
        let name = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => name,
            _ => return Err("Invalid Compose source directory".into()),
        };
        directory = fs::openat(
            &directory,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|_| "Compose source directory must not contain symlinks")?;
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ComposeConfig;
    use std::collections::HashMap;

    fn fixture(yaml: &str) -> (tempfile::TempDir, ComposeRuntime) {
        let directory = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let release = directory.path().join("release");
        std::fs::create_dir(&release).unwrap();
        std::fs::create_dir(directory.path().join("data")).unwrap();
        std::fs::write(release.join("compose.yaml"), yaml).unwrap();
        let runtime = ComposeRuntime::new(
            release,
            ComposeConfig {
                file: "compose.yaml".into(),
                services: Default::default(),
            },
            HashMap::from([
                (
                    crate::TAKO_APP_DATA_DIR_ENV.into(),
                    directory.path().join("data/app").display().to_string(),
                ),
                ("APP_TOKEN".into(), "decrypted-test-value".into()),
            ]),
        )
        .unwrap();
        (directory, runtime)
    }

    #[test]
    fn migration_uses_private_immutable_inputs_and_preserves_old_pins() {
        let hex = "a".repeat(64);
        let image = format!("example.test/web@sha256:{hex}");
        let bundle = format!("tako-bundle/{hex}:release");
        for (reference, pin, accepted) in [
            (image.as_str(), None, true),
            (bundle.as_str(), Some(format!("sha256:{hex}")), true),
            (
                bundle.as_str(),
                Some(format!("sha256:{}", "b".repeat(64))),
                false,
            ),
            ("example.test/web:latest", None, false),
            ("example.test/web@sha256:abc", None, false),
        ] {
            let (dir, mut runtime) =
                fixture(&format!("services: {{web: {{image: '{reference}'}}}}"));
            let (_, old) = runtime.snapshot().unwrap();
            if let Some(pin) = pin {
                runtime.bundled_images.insert("web".into(), pin);
            }
            let root = runtime.preparation_root().unwrap();
            let previous = root.join(PREVIOUS_RECORD);
            runtime
                .commit_preparation(old, BTreeMap::from([("web".into(), "old".into())]))
                .unwrap();
            std::fs::rename(root.join(OCI_RECORD), &previous).unwrap();
            let bytes = std::fs::read(&previous).unwrap();
            std::fs::remove_file(runtime.directory.join("compose.yaml")).unwrap();
            assert!(runtime.needs_migration().unwrap());
            let snapshot = runtime.snapshot();
            if accepted {
                let (captured, snapshot) = snapshot.unwrap();
                let source = std::fs::read(captured.source.unwrap().join("compose.json")).unwrap();
                let model: serde_json::Value = serde_json::from_slice(&source).unwrap();
                assert_eq!(model["services"]["web"]["image"], reference);
                runtime
                    .commit_preparation(snapshot, BTreeMap::from([("web".into(), "new".into())]))
                    .unwrap();
                assert!(!runtime.needs_migration().unwrap());
                assert_eq!(
                    retained_image_aliases(&dir.path().join("data/app")).unwrap(),
                    ["new"]
                );
            } else {
                assert!(snapshot.is_err());
                assert!(!root.join(OCI_RECORD).exists());
            }
            assert_eq!(std::fs::read(&previous).unwrap(), bytes);
        }
    }

    #[test]
    fn rollback_pins_are_committed_private_records_only() {
        let (dir, runtime) = fixture("services: {web: {image: busybox}}");
        let data = dir.path().join("data/app");
        assert!(retained_image_aliases(&data).unwrap().is_empty());
        let (_, snapshot) = runtime.snapshot().unwrap();
        assert!(retained_image_aliases(&data).unwrap().is_empty());
        runtime
            .commit_preparation(
                snapshot,
                BTreeMap::from([("web".into(), "approved".into())]),
            )
            .unwrap();
        assert_eq!(retained_image_aliases(&data).unwrap(), vec!["approved"]);
        let current = runtime.preparation_root().unwrap().join(OCI_RECORD);
        std::fs::write(&current, "malformed").unwrap();
        assert!(retained_image_aliases(&data).is_err());
        std::fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink(dir.path().join("other"), &current).unwrap();
        assert!(retained_image_aliases(&data).is_err());
    }

    #[test]
    fn a_prepared_release_cannot_be_replaced_by_a_later_attempt() {
        let (_dir, runtime) = fixture("services: {web: {image: busybox}}\n");
        // Both attempts can start before either publishes its record.
        let (_, first) = runtime.snapshot().unwrap();
        let (_, second) = runtime.snapshot().unwrap();
        runtime
            .commit_preparation(
                first,
                BTreeMap::from([("web".into(), "approved-image".into())]),
            )
            .unwrap();
        let first_source = runtime.prepared().unwrap().0.source;
        runtime
            .commit_preparation(
                second,
                BTreeMap::from([("web".into(), "replacement-image".into())]),
            )
            .unwrap();
        let (prepared, images) = runtime.prepared().unwrap();
        assert_eq!(images["web"], "approved-image");
        assert_eq!(prepared.source, first_source);
    }

    #[test]
    fn prepared_source_is_independent_of_open_release_files_and_image_records() {
        let (_dir, runtime) = fixture(
            "services:\n  web:\n    image: busybox\n    environment:\n      TOKEN: ${APP_TOKEN}\n",
        );
        let original = runtime.directory.join("compose.yaml");
        let mut already_open = OpenOptions::new().write(true).open(&original).unwrap();
        let (captured, snapshot) = runtime.snapshot().unwrap();
        let source = captured.source.clone().unwrap();
        assert_ne!(
            std::fs::metadata(&original).unwrap().ino(),
            std::fs::metadata(source.join("compose.json"))
                .unwrap()
                .ino()
        );
        let canonical = std::fs::read_to_string(source.as_path().join("compose.json")).unwrap();
        assert!(canonical.contains("${APP_TOKEN}"));
        assert!(!canonical.contains("decrypted-test-value"));
        assert_eq!(
            std::fs::metadata(source.as_path()).unwrap().mode() & 0o777,
            0o700
        );
        runtime
            .commit_preparation(
                snapshot,
                BTreeMap::from([("web".into(), "approved-image".into())]),
            )
            .unwrap();

        // Even a file descriptor obtained before preparation cannot mutate the
        // private copy; chmod alone on the original inode would not provide this.
        already_open.set_len(0).unwrap();
        already_open
            .write_all(b"services:\n  web:\n    privileged: true\n")
            .unwrap();
        std::fs::write(
            runtime.directory.join(".tako-compose-images.json"),
            "{\"web\":\"untrusted-image\"}",
        )
        .unwrap();
        std::fs::remove_file(original).unwrap();
        let reloaded = ComposeRuntime::new(
            runtime.directory.clone(),
            runtime.config.clone(),
            runtime.env.clone(),
        )
        .unwrap();
        let (prepared, images) = reloaded.prepared().unwrap();
        assert_eq!(images["web"], "approved-image");
        assert_eq!(
            std::fs::read_to_string(prepared.source.unwrap().join("compose.json")).unwrap(),
            canonical
        );
        assert_eq!(
            std::fs::metadata(runtime.preparation_root().unwrap().join(OCI_RECORD))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn private_inputs_follow_release_cleanup_and_exclude_runtime_logs() {
        let (dir, runtime) = fixture("services: {web: {image: busybox}}\n");
        let outside = dir.path().join("runtime-logs");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("private.log"), "runtime output").unwrap();
        std::os::unix::fs::symlink(&outside, runtime.directory.join("logs")).unwrap();
        let (captured, snapshot) = runtime.snapshot().unwrap();
        assert!(!captured.working_directory().join("logs").exists());
        runtime
            .commit_preparation(snapshot, BTreeMap::new())
            .unwrap();
        let data = Path::new(&runtime.env[crate::TAKO_APP_DATA_DIR_ENV]);
        remove_release_preparations(&dir.path().join("other"), data).unwrap();
        assert!(runtime.prepared().is_ok());
        remove_release_preparations(&runtime.directory, data).unwrap();
        assert!(!runtime.preparation_root().unwrap().exists());
        assert!(outside.join("private.log").is_file());
    }

    #[test]
    fn rejects_an_explicit_logs_mount() {
        let (_dir, runtime) =
            fixture("services: {web: {image: busybox, volumes: ['./logs:/input:ro']}}");
        std::fs::create_dir(runtime.directory.join("logs")).unwrap();
        std::fs::write(runtime.directory.join("logs/settings.txt"), "runtime input").unwrap();
        assert!(runtime.snapshot().err().unwrap().contains("bind mounts"));
    }

    #[test]
    fn interrupted_private_input_removal_does_not_reuse_the_old_snapshot() {
        let (_dir, runtime) = fixture("services: {web: {image: busybox}}\n");
        let (_, snapshot) = runtime.snapshot().unwrap();
        runtime
            .commit_preparation(snapshot, BTreeMap::new())
            .unwrap();
        let root = runtime.preparation_root().unwrap();
        let removed = tempfile::Builder::new()
            .prefix(".remove-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(root.parent().unwrap())
            .unwrap()
            .keep();
        std::fs::rename(&root, removed.join("tree")).unwrap();
        std::fs::remove_file(removed.join("tree/release.json")).unwrap();
        let data = Path::new(&runtime.env[crate::TAKO_APP_DATA_DIR_ENV]);
        remove_release_preparations(&runtime.directory, data).unwrap();
        assert!(!removed.exists());
        assert!(runtime.prepared().is_err());
        let (_, snapshot) = runtime.snapshot().unwrap();
        runtime
            .commit_preparation(snapshot, BTreeMap::new())
            .unwrap();
        assert!(runtime.prepared().is_ok());
    }

    #[test]
    fn source_copy_rejects_symlinks_hard_links_and_special_files() {
        for kind in ["symlink", "hardlink", "fifo"] {
            let (dir, runtime) = fixture("services: {web: {image: busybox}}\n");
            let outside = dir.path().join("private-value");
            std::fs::write(&outside, "server-only-value").unwrap();
            let entry = runtime.directory.join("compose.yaml");
            std::fs::remove_file(&entry).unwrap();
            match kind {
                "symlink" => std::os::unix::fs::symlink(outside, &entry).unwrap(),
                "hardlink" => std::fs::hard_link(outside, &entry).unwrap(),
                _ => {
                    let entry =
                        std::ffi::CString::new(entry.as_os_str().as_encoded_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(entry.as_ptr(), 0o600) }, 0);
                }
            }
            assert!(
                runtime.snapshot().is_err(),
                "{kind} must not be accepted as a release template"
            );
        }
    }

    #[test]
    fn image_only_source_rejects_builds_and_points_to_missing_runtime_inputs() {
        let (_dir, runtime) = fixture("services: {web: {build: .}}");
        let error = runtime.snapshot().err().unwrap();
        assert!(error.contains("production releases require built images"));

        let (_dir, runtime) = fixture("services: {web: {image: busybox, env_file: runtime.env}}");
        let error = runtime.snapshot().err().unwrap();
        assert!(error.contains("env_file"));
    }

    #[test]
    fn unsafe_source_inputs_are_rejected_before_docker_runs() {
        let cases = [
            "include: /opt/tako/secret.key\nservices: {web: {image: busybox}}",
            "services: {web: {image: busybox, extends: {file: /opt/tako/secret.key, service: web}}}",
            "services: {web: {image: busybox, env_file: /opt/tako/secret.key}}",
            "services: {web: {build: {context: ., additional_contexts: {private: /opt/tako}}}}",
            "services: {web: {build: {context: ., dockerfile: /opt/tako/secret.key}}}",
            "services: {web: {build: {context: ., secrets: [private]}}}\nsecrets: {private: {file: /opt/tako/secret.key}}",
            "services: {web: {image: busybox, secrets: [private]}}\nsecrets: {private: {environment: HOME}}",
            "services: {web: {build: {context: ., ssh: [default]}}}",
            "services: {web: {build: {context: ., entitlements: [security.insecure]}}}",
            "services: {web: {build: {context: ., network: host}}}",
            "services: {web: {build: {context: ., cache_to: ['type=local,dest=/opt/tako']}}}",
        ];
        for yaml in cases {
            let (_dir, runtime) = fixture(yaml);
            std::fs::write(runtime.directory.join("Dockerfile"), "FROM busybox\n").unwrap();
            assert!(
                runtime.snapshot().is_err(),
                "unsafe source must fail before invoking Compose"
            );
        }
    }
}
