//! File-descriptor based reads of untrusted, private image filesystems.
use super::{check, directory};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use std::{
    ffi::OsStr,
    fs::File,
    io::{Error, Result},
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
};

fn open(root: &File, path: &Path, links: bool) -> Result<File> {
    let policy = if links {
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS
    } else {
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS
    };
    Ok(sys::openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        policy | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn reopen(file: &File, dir: bool) -> Result<File> {
    let meta = file.metadata()?;
    check(
        if dir { meta.is_dir() } else { meta.is_file() },
        "unexpected image entry type",
    )?;
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Resolve absolute or relative image-local paths against the prepared root.
/// A caller must still bound the number of bytes it consumes.
pub fn open_in_root(rootfs: &Path, source: &Path) -> Result<File> {
    reopen(&open(&directory(rootfs)?, source, true)?, false)
}

pub fn directory_in_root(rootfs: &Path, source: &Path) -> Result<File> {
    reopen(&open(&directory(rootfs)?, source, true)?, true)
}

const MAX_BYTES: u64 = 1 << 30;
const MAX_ENTRIES: usize = 100_000;

struct Export {
    builder: tar::Builder<File>,
    left: u64,
    count: usize,
}

impl Export {
    fn walk(&mut self, fd: &File, parent: &Path, depth: usize) -> Result<()> {
        check(depth < 64, "public directory too deep")?;
        for entry in sys::Dir::read_from(fd)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            let path = parent.join(name);
            let child = open(fd, Path::new(name), false)?;
            let metadata = child.metadata()?;
            let is_dir = metadata.is_dir();
            let mut input = reopen(&child, is_dir)?;
            let size = if is_dir { 0 } else { metadata.len() };
            self.count += 1;
            let extra = if path.as_os_str().len() >= 100 {
                512 + (path.as_os_str().len() as u64 + 1).next_multiple_of(512)
            } else {
                0
            };
            check(
                self.count <= MAX_ENTRIES && path.as_os_str().len() <= 4096 && size <= self.left,
                "public assets exceed limits",
            )?;
            self.left = self
                .left
                .checked_sub(size.next_multiple_of(512) + 512 + extra)
                .ok_or_else(|| Error::other("public assets exceed 1 GiB"))?;
            let mut header = tar::Header::new_gnu();
            header.set_size(size);
            if is_dir {
                header.set_mode(0o755);
                header.set_entry_type(tar::EntryType::Directory);
                self.builder
                    .append_data(&mut header, &path, std::io::empty())?;
                self.walk(&input, &path, depth + 1)?;
            } else {
                header.set_mode(0o444);
                header.set_entry_type(tar::EntryType::Regular);
                self.builder.append_data(&mut header, &path, &mut input)?;
            }
        }
        Ok(())
    }
}

pub(super) fn tar(root: &Path, source: &str) -> Result<File> {
    use std::io::Seek;
    // Even the public directory itself must be a real directory. Do not
    // export content from another part of the image via a symlink.
    let relative = PathBuf::from(source.trim_start_matches('/'));
    let base = reopen(&open(&directory(root)?, &relative, false)?, true)?;
    let mut export = Export {
        builder: tar::Builder::new(tempfile::tempfile()?),
        left: MAX_BYTES - 1024,
        count: 0,
    };
    export.walk(&base, Path::new(""), 0)?;
    let mut output = export.builder.into_inner()?;
    check(
        output.metadata()?.len() <= MAX_BYTES,
        "public assets exceed 1 GiB",
    )?;
    output.rewind()?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    #[test]
    fn in_image_absolute_links_are_confined_and_static_links_are_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("public/css"))?;
        fs::write(root.join("public/css/site"), b"css")?;
        symlink("/public/css/site", root.join("file"))?;
        assert_eq!(open_in_root(root, Path::new("/file"))?.metadata()?.len(), 3);
        let mut archive = tar::Archive::new(tar(root, "/public")?);
        assert_eq!(archive.entries()?.count(), 2);
        symlink("/etc/passwd", root.join("public/escape"))?;
        assert!(open_in_root(root, Path::new("public/escape")).is_err());
        assert!(tar(root, "/public").is_err());
        assert!(tar(root, "../").is_err());
        Ok(())
    }
}
