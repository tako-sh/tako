//! Explicit local account substitute for behavior tests, never compiled into the server.
//! Installed Linux tests exercise real account creation, provisioning and cgroup delegation.
use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

static ROOTS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

pub(crate) struct TestDataDir(tempfile::TempDir);

/// For an installed, disposable test runtime only. The OCI service validates
/// managed bind sources relative to its own configured server data root.
pub(crate) struct RuntimeDataDir {
    path: PathBuf,
    root: File,
}

impl RuntimeDataDir {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn acquire(path: PathBuf) -> io::Result<Self> {
        // A nested TempDir would make managed binds fail runtime validation.
        // Reserve the daemon's exact root for one serial test at a time.
        if !path.is_absolute() || path.parent().is_none() || path.canonicalize()? != path {
            return Err(io::Error::other("invalid runtime test directory"));
        }
        let root = File::open(&path)?;
        root.try_lock()?;
        let meta = root.metadata()?;
        if !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o077 != 0
            || fs::read_dir(&path)?.next().is_some()
            || !ROOTS.lock().unwrap().insert(path.clone())
        {
            return Err(io::Error::other(
                "expected an empty private runtime test directory",
            ));
        }
        Ok(Self { path, root })
    }

    fn clean(&self) -> io::Result<()> {
        let current = fs::symlink_metadata(&self.path)?;
        let held = self.root.metadata()?;
        if (current.dev(), current.ino()) != (held.dev(), held.ino()) {
            return Err(io::Error::other("runtime test directory was replaced"));
        }
        // Cleanup guards have already removed the project's containers and
        // volumes. Discard only the files created in the initially empty root.
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

impl Drop for RuntimeDataDir {
    fn drop(&mut self) {
        ROOTS.lock().unwrap().remove(self.path());
        if let Err(e) = self.clean() {
            if std::thread::panicking() {
                eprintln!("runtime fixture cleanup failed: {e}");
            } else {
                panic!("runtime fixture cleanup failed: {e}");
            }
        }
    }
}

#[test]
fn runtime_fixture_is_exclusive_and_resets_only_an_initially_empty_root() {
    let root = private_tempdir();
    let path = root.path().canonicalize().unwrap();
    let acquire = || RuntimeDataDir::acquire(path.clone());
    let existing = path.join("existing");
    fs::write(&existing, b"keep").unwrap();
    assert!(acquire().is_err());
    assert_eq!(fs::read(&existing).unwrap(), b"keep");
    fs::remove_file(&existing).unwrap();
    let dir = acquire().unwrap();
    assert!(acquire().is_err());
    crate::release::ensure_app_runtime_data_dirs(dir.path(), "scale/production").unwrap();
    assert!(dir.path().join("shared/data/app").is_dir());
    drop(dir);
    let next = acquire().unwrap();
    assert!(fs::read_dir(next.path()).unwrap().next().is_none());
}

impl TestDataDir {
    pub(crate) fn for_runtime() -> io::Result<RuntimeDataDir> {
        let path = std::env::var_os("TAKO_TEST_RUNTIME_DATA")
            .map(PathBuf::from)
            .ok_or(io::Error::other(
                "set TAKO_TEST_RUNTIME_DATA for an isolated test runtime",
            ))?;
        if std::env::var_os("TAKO_DATA_DIR").as_deref() != Some(path.as_os_str()) {
            return Err(io::Error::other(
                "expected a disposable runtime data directory",
            ));
        }
        RuntimeDataDir::acquire(path)
    }

    pub(crate) fn new() -> std::io::Result<Self> {
        let directory = tempfile::tempdir()?;
        ROOTS.lock().unwrap().insert(directory.path().to_path_buf());
        Ok(Self(directory))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TestDataDir {
    fn drop(&mut self) {
        ROOTS.lock().unwrap().remove(self.path());
    }
}

#[cfg(target_os = "linux")]
pub(super) fn contains(path: &Path) -> bool {
    ROOTS.lock().unwrap().contains(path)
}

#[cfg(target_os = "linux")]
#[test]
fn fixture_only_applies_to_its_live_data_root() {
    let fixture = TestDataDir::new().unwrap();
    let root = fixture.path().to_path_buf();
    let app = "fixture/production";
    assert!(super::app_process_isolation(&root, app).is_ok());
    assert!(super::app_process_isolation(&root.join("other"), app).is_err());
    drop(fixture);
    assert!(super::app_process_isolation(&root, app).is_err());
}

/// A temporary directory that is private regardless of the process umask.
/// `tempfile::tempdir()` creates directories with mode 0o777 masked by the
/// umask, so under the common 022 the root is 0o755 and the private-directory
/// checks correctly refuse it.
#[cfg(test)]
pub(crate) fn private_tempdir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private temporary directory")
}
