//! Anchor operations to checked directory descriptors, including in service-owned trees.
use super::{MAX_BYTES, Result, require};
use nix::{
    errno::Errno,
    fcntl::{OFlag, openat, renameat},
    sys::stat::{Mode, mkdirat},
    unistd::{Gid, Uid, UnlinkatFlags, fchown, unlinkat},
};
use std::{
    fs::{File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
};

pub struct Directory(File);

pub fn nonce() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| "randomness unavailable")?;
    Ok(hex::encode(bytes))
}

pub fn check_file(file: &File, owners: &[u32], private: bool) -> Result<()> {
    let meta = file.metadata()?;
    let forbidden = if private { 0o077 } else { 0o022 };
    require(
        meta.is_file()
            && meta.nlink() == 1
            && owners.contains(&meta.uid())
            && meta.mode() & forbidden == 0
            && meta.len() <= MAX_BYTES as u64,
        "unsafe file ownership, mode, type or size",
    )
}

pub fn bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut buffer)?;
    require(buffer.len() <= limit, "request or response too large")?;
    Ok(buffer)
}

pub fn text(file: &File) -> Result<String> {
    String::from_utf8(bounded(file, MAX_BYTES)?).map_err(|_| "invalid UTF-8".into())
}

impl Directory {
    pub fn root(path: &str) -> Result<Self> {
        Self::open(path.as_ref(), &[0], false)
    }

    pub fn open(path: &Path, owners: &[u32], create: bool) -> Result<Self> {
        require(path.is_absolute(), "absolute directory required")?;
        let mut dir = Self(File::open("/")?);
        for part in path.components().skip(1) {
            let Component::Normal(name) = part else {
                return Err("invalid directory".into());
            };
            dir = dir.child(Path::new(name), owners, create)?;
        }
        Ok(dir)
    }

    pub fn child(&self, name: &Path, owners: &[u32], create: bool) -> Result<Self> {
        if create {
            match mkdirat(&self.0, name, Mode::from_bits_truncate(0o755)) {
                Ok(()) | Err(Errno::EEXIST) => (),
                Err(e) => return Err(e.into()),
            }
        }
        let file = File::from(openat(
            &self.0,
            name,
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        require(
            owners.contains(&meta.uid()) && meta.mode() & 0o022 == 0,
            "unsafe directory ownership or mode",
        )?;
        Ok(Self(file))
    }

    pub fn ssh(&self, uid: Uid) -> Result<Self> {
        self.child(Path::new(".ssh"), &[uid.as_raw()], true)
    }

    pub fn set_owner_mode(&self, uid: Uid, gid: Gid, mode: u32) -> Result<()> {
        fchown(&self.0, Some(uid), Some(gid))?;
        self.0.set_permissions(Permissions::from_mode(mode))?;
        Ok(())
    }

    fn file(&self, name: &str, flags: OFlag) -> io::Result<File> {
        Ok(openat(
            &self.0,
            name,
            flags | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::from_bits_truncate(0o600),
        )?
        .into())
    }

    pub fn read_optional(
        &self,
        name: &str,
        owners: &[u32],
        private: bool,
    ) -> Result<Option<String>> {
        let file = match self.file(name, OFlag::O_RDONLY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        check_file(&file, owners, private)?;
        text(&file).map(Some)
    }

    pub fn read(&self, name: &str, owners: &[u32], private: bool) -> Result<String> {
        self.read_optional(name, owners, private)?
            .ok_or("missing configuration file".into())
    }

    pub fn locked(&self, name: &str, uid: u32, private: bool) -> Result<File> {
        let file = self.file(name, OFlag::O_RDWR | OFlag::O_APPEND | OFlag::O_CREAT)?;
        check_file(&file, &[uid], private)?;
        file.lock()?;
        check_file(&file, &[uid], private)?;
        Ok(file)
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        unlinkat(&self.0, name, UnlinkatFlags::NoRemoveDir)?;
        self.0.sync_all()?;
        Ok(())
    }

    pub fn create_exclusive(
        &self,
        name: &str,
        write: impl FnOnce(&File) -> Result<()>,
    ) -> Result<()> {
        let file = self.file(name, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL)?;
        let result = write(&file).and_then(|_| {
            require(file.metadata()?.len() > 0, "empty output")?;
            file.sync_all()?;
            self.0.sync_all()?;
            Ok(())
        });
        if result.is_err() {
            let _ = self.remove(name);
        }
        result
    }

    pub fn replace(&self, name: &str, bytes: &[u8], mode: u32) -> Result<()> {
        require(bytes.len() <= MAX_BYTES, "configuration too large")?;
        let temp = format!(".tmp-{}", nonce()?);
        let mut file = self.file(&temp, OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL)?;
        let result = (|| -> Result<()> {
            file.write_all(bytes)?;
            file.set_permissions(Permissions::from_mode(mode))?;
            file.sync_all()?;
            renameat(&self.0, temp.as_str(), &self.0, name)?;
            self.0.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.remove(&temp);
        }
        result
    }

    #[cfg(test)]
    pub fn fixture(path: &Path) -> Self {
        Self(File::open(path).unwrap())
    }
}
