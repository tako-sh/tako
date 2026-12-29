//! Fence deleted bindings across developer processes. SQLite serializes writes.
use super::{Result, StoreError, storage};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
// A registered host can outlive the store directory during a server handoff.
// Keep its binding tied to the turn file it originally opened.
pub(super) struct Turn {
    file: File,
    path: PathBuf,
    identity: (u64, u64),
}

impl Turn {
    fn open(root: &Path) -> io::Result<Self> {
        let path = root.join("turn");
        let file = lock_file(&path)?;
        let meta = file.metadata()?;
        Ok(Self {
            file,
            path,
            identity: (meta.dev(), meta.ino()),
        })
    }

    pub(super) fn check(&self) -> Result<()> {
        match fs::metadata(&self.path) {
            Ok(meta) if (meta.dev(), meta.ino()) == self.identity => Ok(()),
            Ok(_) => Err(StoreError::Closed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StoreError::Closed),
            Err(e) => Err(storage(e)),
        }
    }
}

fn lock_file(path: impl AsRef<Path>) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

/// Remove a hosted KV directory, including backups alongside its engine.
/// Other registered processes yield their leases before removal starts.
pub fn remove_hosted_directory(directory: &Path, store: &Path) -> io::Result<()> {
    match store.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return fs::remove_dir_all(directory),
        // Creation or deletion may have been interrupted before the engine exists.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return fs::remove_dir_all(directory),
        Err(e) => return Err(e),
    }
    let turn = Turn::open(store)?;
    turn.file.lock()?;
    turn.check().map_err(io::Error::other)?;

    fs::remove_dir_all(directory)
}

fn encryption_key(root: &Path, requested: Option<[u8; 32]>) -> Result<[u8; 32]> {
    let path = root.join("key");
    match fs::read(&path) {
        Ok(bytes) => {
            let key: [u8; 32] = bytes
                .try_into()
                .map_err(|_| storage("invalid KV encryption key"))?;
            if requested.is_some_and(|expected| key != expected) {
                return Err(storage("KV encryption key mismatch"));
            }
            return Ok(key);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(storage(e)),
    }
    if root.join("data").try_exists().map_err(storage)? {
        return Err(storage("KV encryption key missing from existing store"));
    }
    let key = match requested {
        Some(key) => key,
        None => {
            let mut key = [0; 32];
            getrandom::fill(&mut key).map_err(storage)?;
            key
        }
    };
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(storage)?;
    temp.write_all(&key).map_err(storage)?;
    temp.as_file().sync_all().map_err(storage)?;
    temp.persist_noclobber(path).map_err(storage)?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(storage)?;
    Ok(key)
}

impl Turn {
    pub(super) fn init(root: &Path, requested: Option<[u8; 32]>) -> Result<(Self, [u8; 32])> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(storage)?;
        let turn = Self::open(root).map_err(storage)?;
        turn.file.lock().map_err(storage)?;
        turn.check()?;
        let key = encryption_key(root, requested)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join("data"))
            .map_err(storage)?;
        turn.file.unlock().map_err(storage)?;
        Ok((turn, key))
    }
    pub(super) fn guarded<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.file.lock_shared().map_err(storage)?;
        struct Unlock<'a>(&'a File);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                let _ = self.0.unlock();
            }
        }
        let _guard = Unlock(&self.file);
        self.check()?;
        f()
    }
}
