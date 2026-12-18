use std::collections::{BTreeMap, HashMap};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::tarwrite::{Entry, EntryKind, HashingWriter, TarWriter};
use crate::unpack::IdMap2;
use crate::{BuildError, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

impl Stamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }

    fn same_type(&self, other: &Self) -> bool {
        self.mode & 0o170000 == other.mode & 0o170000
    }

    fn unchanged_from(&self, previous: &Self) -> bool {
        if !self.same_type(previous) {
            return false;
        }
        if self.mode != previous.mode || self.uid != previous.uid || self.gid != previous.gid {
            return false;
        }
        if self.is_dir() {
            return true;
        }
        self.ino == previous.ino
            && self.dev == previous.dev
            && self.ctime_sec == previous.ctime_sec
            && self.ctime_nsec == previous.ctime_nsec
            && self.size == previous.size
    }
}

pub type Snapshot = BTreeMap<String, Stamp>;

pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let mut out = BTreeMap::new();
    scan_dir(root, "", &mut out, 0)?;
    Ok(out)
}

fn scan_dir(root: &Path, rel: &str, out: &mut Snapshot, depth: u32) -> Result<()> {
    if depth > 256 {
        return Err(BuildError::new("build tree is too deep"));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(BuildError::new(format!(
                "file name in build tree is not UTF-8: {}",
                entry.path().display()
            )));
        };
        names.push(name.to_string());
    }
    names.sort();
    for name in names {
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(dir.join(&name))
            .map_err(|e| BuildError::new(format!("inspect build tree path /{path}: {e}")))?;
        out.insert(path.clone(), Stamp::from_meta(&meta));
        if meta.file_type().is_dir() {
            scan_dir(root, &path, out, depth + 1)?;
        }
    }
    Ok(())
}

pub struct TarBuilder {
    writer: TarWriter<HashingWriter<File>>,
    path: PathBuf,
}

impl TarBuilder {
    pub fn new(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            writer: TarWriter::new(HashingWriter::new(file)),
            path: path.to_path_buf(),
        })
    }

    pub fn writer(&mut self) -> &mut TarWriter<HashingWriter<File>> {
        &mut self.writer
    }

    pub fn finish(self) -> Result<String> {
        let hashing = self.writer.finish()?;
        let (mut file, digest, _length) = hashing.finish();
        file.flush()?;
        file.sync_data()?;
        drop(file);
        let _ = self.path;
        Ok(format!("sha256:{}", hex::encode(digest)))
    }
}

pub struct LinkTracker {
    links: HashMap<(u64, u64, u64, u64), String>,
}

impl Default for LinkTracker {
    fn default() -> Self {
        Self {
            links: HashMap::new(),
        }
    }
}

impl LinkTracker {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn append_whiteout<W: Write>(
    writer: &mut TarWriter<W>,
    parent: &str,
    name: &str,
) -> Result<()> {
    let path = if parent.is_empty() {
        format!(".wh.{name}")
    } else {
        format!("{parent}/.wh.{name}")
    };
    writer.write_file(
        &Entry {
            path,
            kind: EntryKind::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 0,
            size: 0,
            ..Default::default()
        },
        std::io::empty(),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn append_fs_entry<W: Write>(
    writer: &mut TarWriter<W>,
    source: &Path,
    dest: &str,
    owner: (u64, u64),
    mode_override: Option<u32>,
    links: &mut LinkTracker,
    ids: IdMap2,
) -> Result<()> {
    let dest = dest.trim_start_matches('/');
    if dest.is_empty() {
        return Err(BuildError::new(format!(
            "cannot map {} to the filesystem root",
            source.display()
        )));
    }
    validate_dest_path(dest)?;
    let meta = fs::symlink_metadata(source)
        .map_err(|e| BuildError::new(format!("inspect {}: {e}", source.display())))?;
    let mode = mode_override.unwrap_or(meta.mode() & 0o7777);
    // Build layers are reproducible: entry timestamps are normalized to the
    // epoch so a rebuild with identical inputs yields identical diff IDs.
    let mtime = 0;
    let file_type = meta.file_type();
    if file_type.is_dir() {
        writer.add_empty(&Entry {
            path: dest.to_string(),
            kind: EntryKind::Directory,
            mode,
            uid: owner.0,
            gid: owner.1,
            mtime,
            xattrs: read_xattrs(source, true),
            ..Default::default()
        })?;
        return Ok(());
    }
    if file_type.is_symlink() {
        let target = fs::read_link(source)
            .map_err(|e| BuildError::new(format!("read link {}: {e}", source.display())))?;
        let target = target
            .to_str()
            .ok_or_else(|| {
                BuildError::new(format!("symlink target is not UTF-8: {}", source.display()))
            })?
            .to_string();
        writer.add_empty(&Entry {
            path: dest.to_string(),
            kind: EntryKind::Symlink,
            link: target,
            mode: mode,
            uid: owner.0,
            gid: owner.1,
            mtime,
            xattrs: read_xattrs(source, true),
            ..Default::default()
        })?;
        return Ok(());
    }
    if !file_type.is_file() {
        return Err(BuildError::new(format!(
            "unsupported special file in build tree: {}",
            source.display()
        )));
    }
    let key = (meta.dev(), meta.ino(), owner.0, owner.1);
    if let Some(first) = links.links.get(&key) {
        writer.add_empty(&Entry {
            path: dest.to_string(),
            kind: EntryKind::Hardlink,
            link: first.clone(),
            mode,
            uid: owner.0,
            gid: owner.1,
            mtime,
            ..Default::default()
        })?;
        return Ok(());
    }
    links.links.insert(key, dest.to_string());
    let _ = ids;
    let file = File::open(source)
        .map_err(|e| BuildError::new(format!("open {}: {e}", source.display())))?;
    let size = meta.len();
    let content_mode = mode & 0o7777;
    let mut entry = Entry {
        path: dest.to_string(),
        kind: EntryKind::Regular,
        mode: content_mode,
        uid: owner.0,
        gid: owner.1,
        mtime,
        size,
        xattrs: read_xattrs(source, false),
        ..Default::default()
    };
    if entry.xattrs.is_empty() {
        // Keep the fast path allocation-free for the common case.
    }
    // O_TRUNC is not used; reading the source is enough.
    writer.write_file(&entry, file)?;
    let _ = &mut entry;
    Ok(())
}

fn validate_dest_path(dest: &str) -> Result<()> {
    for part in dest.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(BuildError::new(format!("invalid image path '{dest}'")));
        }
        if part.starts_with(".wh.") {
            return Err(BuildError::new(format!(
                "image path component '{part}' is reserved for whiteouts"
            )));
        }
    }
    Ok(())
}

pub fn write_delta(
    root: &Path,
    before: &Snapshot,
    after: &Snapshot,
    tar_path: &Path,
    ids: IdMap2,
) -> Result<Option<String>> {
    // Whiteouts for removed or type-replaced paths, deepest directory first
    // is unnecessary because whiteouts live in existing parents.
    let mut whiteouts: Vec<(String, String)> = Vec::new();
    for path in before.keys() {
        let gone = match after.get(path) {
            None => true,
            Some(after_stamp) => !after_stamp.same_type(before.get(path).unwrap()),
        };
        if !gone {
            continue;
        }
        let (parent, leaf) = match path.rsplit_once('/') {
            Some((parent, leaf)) => (parent.to_string(), leaf.to_string()),
            None => (String::new(), path.clone()),
        };
        if !parent.is_empty() {
            match after.get(&parent) {
                Some(stamp) if stamp.is_dir() => {}
                _ => continue,
            }
        }
        whiteouts.push((parent, leaf));
    }
    whiteouts.sort();

    let mut changed: Vec<String> = Vec::new();
    for (path, stamp) in after {
        let is_changed = match before.get(path) {
            Some(previous) => !stamp.unchanged_from(previous),
            None => true,
        };
        if is_changed {
            changed.push(path.clone());
        }
    }
    if whiteouts.is_empty() && changed.is_empty() {
        return Ok(None);
    }
    let mut builder = TarBuilder::new(tar_path)?;
    for (parent, leaf) in &whiteouts {
        append_whiteout(builder.writer(), parent, leaf)?;
    }
    let mut links = LinkTracker::new();
    for path in changed {
        let source = root.join(&path);
        let meta = fs::symlink_metadata(&source)
            .map_err(|e| BuildError::new(format!("inspect changed path /{path}: {e}")))?;
        let owner = if ids.uids > 1 && ids.gids > 1 {
            (u64::from(meta.uid()), u64::from(meta.gid()))
        } else {
            (0, 0)
        };
        append_fs_entry(
            builder.writer(),
            &source,
            &path,
            owner,
            None,
            &mut links,
            ids,
        )?;
    }
    Ok(Some(builder.finish()?))
}

pub fn read_xattrs(path: &Path, symlink: bool) -> Vec<(String, Vec<u8>)> {
    #[cfg(target_os = "linux")]
    {
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return Vec::new();
        };
        let list_fn: unsafe extern "C" fn(
            *const libc::c_char,
            *mut libc::c_char,
            libc::size_t,
        ) -> isize = if symlink {
            libc::llistxattr
        } else {
            libc::listxattr
        };
        let get_fn: unsafe extern "C" fn(
            *const libc::c_char,
            *const libc::c_char,
            *mut libc::c_void,
            libc::size_t,
        ) -> isize = if symlink {
            libc::lgetxattr
        } else {
            libc::getxattr
        };
        let size = unsafe { list_fn(cpath.as_ptr(), std::ptr::null_mut(), 0) };
        if size <= 0 || size > 1024 * 1024 {
            return Vec::new();
        }
        let mut names = vec![0u8; size as usize];
        let actual = unsafe { list_fn(cpath.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
        if actual <= 0 {
            return Vec::new();
        }
        names.truncate(actual as usize);
        let mut out = Vec::new();
        for raw in names.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let Ok(name) = std::str::from_utf8(raw) else {
                continue;
            };
            if !name.starts_with("user.") {
                continue;
            }
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            let len = unsafe { get_fn(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0) };
            if len <= 0 {
                continue;
            }
            let mut value = vec![0u8; len as usize];
            let got = unsafe {
                get_fn(
                    cpath.as_ptr(),
                    cname.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if got == len {
                out.push((name.to_string(), value));
            }
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, symlink);
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_and_deltas_capture_edits_deletions_and_hardlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc/keep"), b"keep").unwrap();
        fs::write(root.join("etc/change"), b"old").unwrap();
        fs::write(root.join("etc/remove"), b"bye").unwrap();
        let before = snapshot(&root).unwrap();
        fs::write(root.join("etc/change"), b"new-content").unwrap();
        fs::remove_file(root.join("etc/remove")).unwrap();
        fs::write(root.join("etc/added"), b"added").unwrap();
        fs::hard_link(root.join("etc/added"), root.join("etc/linked")).unwrap();
        let after = snapshot(&root).unwrap();
        let tar = dir.path().join("delta.tar");
        let diff = write_delta(&root, &before, &after, &tar, IdMap2::detect())
            .unwrap()
            .unwrap();
        assert!(diff.starts_with("sha256:"));
        let mut archive = tar::Archive::new(File::open(&tar).unwrap());
        let mut names = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            names.push(entry.path().unwrap().to_string_lossy().into_owned());
        }
        assert!(names.contains(&"etc/.wh.remove".to_string()));
        assert!(names.contains(&"etc/change".to_string()));
        assert!(names.contains(&"etc/added".to_string()));
        assert!(names.contains(&"etc/linked".to_string()));
        assert!(!names.contains(&"etc/keep".to_string()));
    }

    #[test]
    fn unchanged_tree_produces_no_layer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a"), b"a").unwrap();
        let before = snapshot(&root).unwrap();
        let after = snapshot(&root).unwrap();
        assert!(
            write_delta(
                &root,
                &before,
                &after,
                &dir.path().join("d.tar"),
                IdMap2::detect()
            )
            .unwrap()
            .is_none()
        );
    }
}
