//! Serialize visibility changes, then release the store lock before slow
//! recursive deletion. A task pin covers a mounted lower even across restarts.
use super::{Alias, Store, check, directory, parse_id, read};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, TryLockError},
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) struct Stage {
    temp: tempfile::TempDir,
    _lease: File,
}

impl Stage {
    pub(super) fn path(&self) -> &Path {
        self.temp.path()
    }
}

fn recent(path: &Path) -> Result<bool> {
    // Bridge the interval between a pull/import and the publication of
    // the release record. Existing task and release pins last indefinitely.
    Ok(fs::symlink_metadata(path)?
        .modified()?
        .elapsed()
        .unwrap_or_default()
        < Duration::from_secs(600))
}

fn exclusive(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

impl Store {
    pub(super) fn stage(&self) -> Result<Stage> {
        self.lock.lock_shared()?;
        let temp = tempfile::Builder::new()
            .prefix("incoming-")
            .tempdir_in(&self.staging)?;
        let lease = directory(temp.path())?;
        lease.lock_shared()?;
        self.lock.unlock()?;
        Ok(Stage {
            temp,
            _lease: lease,
        })
    }

    fn pins(&self, pins: &[String]) -> Result<HashSet<String>> {
        let mut keep = HashSet::new();
        for pin in pins {
            match self.id(pin) {
                Ok(id) => {
                    keep.insert(id);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(keep)
    }

    pub(super) fn collect(&self, pins: &[String], evict: Option<&str>) -> Result<()> {
        self.lock.lock()?;
        let mut keep = self.pins(pins)?;
        let victim = if let Some(reference) = evict {
            let id = match self.id(reference) {
                Ok(id) => id,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            };
            check(!keep.contains(&id), "image is in use")?;
            Some(id)
        } else {
            None
        };
        let mut aliases: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for entry in fs::read_dir(&self.aliases)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.len() != 64 || !entry.file_type()?.is_file() {
                continue;
            }
            let alias: Alias = serde_json::from_slice(&read(&entry.path(), 8192)?)?;
            check(
                alias.version == 0 && self.alias_path(&alias.name) == entry.path(),
                "corrupt image alias",
            )?;
            let id = parse_id(&alias.id)?.to_owned();
            if evict.is_none() && recent(&entry.path())? {
                keep.insert(id.clone());
            }
            aliases.entry(id).or_default().push(entry.path());
        }
        let mut garbage = Vec::new();
        if victim.is_none() {
            for entry in fs::read_dir(&self.staging)? {
                let entry = entry?;
                let name = entry.file_name();
                if !entry.file_type()?.is_dir()
                    || !name.as_encoded_bytes().starts_with(b"incoming-")
                {
                    continue;
                }
                match directory(&entry.path()) {
                    Ok(lease) if exclusive(&lease)? => garbage.push((lease, entry.path())),
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        for entry in fs::read_dir(&self.objects)? {
            let entry = entry?;
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if id.len() != 64
                || parse_id(&id).is_err()
                || !entry.file_type()?.is_dir()
                || keep.contains(&id)
                || victim.as_ref().is_some_and(|target| target != &id)
                || victim.is_none() && recent(&entry.path())?
            {
                continue;
            }
            let lease = directory(&entry.path())?;
            if !exclusive(&lease)? {
                if evict.is_some() {
                    return Err(Error::other("image is in use"));
                }
                continue;
            }
            let names = aliases.remove(&id).unwrap_or_default();
            if let Some(alias) = evict.filter(|v| parse_id(v).is_err())
                && names.len() > 1
            {
                fs::remove_file(self.alias_path(alias))?;
                continue;
            }
            for alias in names {
                fs::remove_file(alias)?;
            }
            let trash = tempfile::Builder::new()
                .prefix("incoming-")
                .tempdir_in(&self.staging)?;
            let dir = directory(trash.path())?;
            dir.lock()?;
            fs::rename(entry.path(), trash.path().join("evicted"))?;
            garbage.push((dir, trash.keep()));
        }
        self.lock.unlock()?;
        for (_lease, path) in garbage {
            fs::remove_dir_all(path)?;
        }
        Ok(())
    }
}

// Charge each inode once, including directory blocks. Publication computes
// this only for the immutable lower. Writable task storage is separate.
pub(super) fn allocated(root: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut links = HashSet::new();
    let mut total = 0u64;
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let stat = path.symlink_metadata()?;
        if stat.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        } else if stat.nlink() > 1 && !links.insert((stat.dev(), stat.ino())) {
            continue;
        }
        total = total.saturating_add(stat.blocks().saturating_mul(512));
    }
    Ok(total)
}
