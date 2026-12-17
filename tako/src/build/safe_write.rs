//! Symlink-safe atomic writes for generated files.
//!
//! Generated output paths live inside a trusted project root. Never follow a
//! symlink below that root when validating parents, comparing old content, or
//! replacing the output; write through a temporary file in the real parent
//! directory and rename over the final entry so the target is never followed.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

fn symlink_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "refusing to follow symlink in generated path '{}'",
            path.display()
        ),
    )
}

fn not_directory(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotADirectory,
        format!(
            "generated path component '{}' is not a directory",
            path.display()
        ),
    )
}

fn absolute_root(root: &Path) -> io::Result<PathBuf> {
    if root.is_absolute() {
        Ok(root.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(root))
    }
}

fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Validate `path` stays lexically under `root`, create/find its real parent
/// directory without following symlinks below `root`, and return
/// `(target_path, parent_path)`.
fn resolve_target(
    root: &Path,
    path: &Path,
    create_parents: bool,
) -> io::Result<(PathBuf, PathBuf)> {
    let root_abs = absolute_root(root)?;
    let root_meta = fs::symlink_metadata(&root_abs)?;
    if root_meta.file_type().is_symlink() {
        return Err(symlink_error(&root_abs));
    }
    if !root_meta.is_dir() {
        return Err(not_directory(&root_abs));
    }
    let path_abs = absolute_path(path)?;
    let relative = path_abs
        .strip_prefix(&root_abs)
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "generated path '{}' is outside project root '{}'",
                    path.display(),
                    root_abs.display()
                ),
            )
        })?
        .to_path_buf();
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid generated output path",
        ));
    }
    for component in &components {
        if !matches!(component, Component::Normal(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "generated path '{}' must not escape or contain parent components",
                    path.display()
                ),
            ));
        }
    }

    let canonical_root = fs::canonicalize(&root_abs)?;
    let mut current = canonical_root;
    let (file, parents) = components.split_last().expect("non-empty components");
    for component in parents {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(symlink_error(&current)),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(not_directory(&current)),
            Err(error) if error.kind() == io::ErrorKind::NotFound && create_parents => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        let meta = fs::symlink_metadata(&current)?;
                        if meta.file_type().is_symlink() {
                            return Err(symlink_error(&current));
                        }
                        if !meta.is_dir() {
                            return Err(not_directory(&current));
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    let target = current.join(file.as_os_str());
    Ok((target, current))
}

fn read_target_nofollow(target: &Path) -> io::Result<Option<(Vec<u8>, fs::Metadata)>> {
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        return Err(symlink_error(target));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "generated path '{}' is not a regular file",
                target.display()
            ),
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = options.open(target)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "generated path '{}' changed type while reading",
                target.display()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some((bytes, meta)))
}

/// Atomically write generated bytes under `root`, rejecting symlinked
/// directories or targets, preserving an existing file's mode, and avoiding
/// writes when the content is unchanged.
pub(crate) fn write_generated_bytes_in(
    root: &Path,
    path: &Path,
    content: &[u8],
) -> io::Result<bool> {
    let (target, parent) = resolve_target(root, path, true)?;
    let existing = read_target_nofollow(&target)?;
    if let Some((bytes, _)) = &existing
        && bytes.as_slice() == content
    {
        return Ok(false);
    }
    let mode = existing
        .as_ref()
        .map(|(_, meta)| {
            #[cfg(unix)]
            {
                meta.permissions().mode() & 0o7777
            }
            #[cfg(not(unix))]
            {
                let _ = meta;
                0o644
            }
        })
        .unwrap_or(0o644);
    let mut temp = tempfile::Builder::new()
        .prefix(".tako-generated-")
        .tempfile_in(&parent)?;
    temp.write_all(content)?;
    temp.as_file().sync_all()?;
    #[cfg(unix)]
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    #[cfg(not(unix))]
    {
        let _ = mode;
    }
    temp.persist(&target).map_err(|error| error.error)?;
    Ok(true)
}

pub(crate) fn write_generated_in(root: &Path, path: &Path, content: &str) -> io::Result<bool> {
    write_generated_bytes_in(root, path, content.as_bytes())
}

/// Read a generated file without following a target symlink. Missing files or
/// missing parent directories return `None`; symlinks and other file types
/// are errors.
pub(crate) fn read_generated_in(root: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let root_abs = absolute_root(root)?;
    let root_meta = fs::symlink_metadata(&root_abs)?;
    if root_meta.file_type().is_symlink() {
        return Err(symlink_error(&root_abs));
    }
    if !root_meta.is_dir() {
        return Err(not_directory(&root_abs));
    }
    let path_abs = absolute_path(path)?;
    let relative = path_abs.strip_prefix(&root_abs).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "generated path '{}' is outside project root",
                path.display()
            ),
        )
    })?;
    let components: Vec<_> = relative.components().collect();
    if components.is_empty()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid generated path",
        ));
    }
    let canonical_root = fs::canonicalize(&root_abs)?;
    let mut current = canonical_root;
    let (file, parents) = components.split_last().expect("non-empty components");
    for component in parents {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(symlink_error(&current)),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(not_directory(&current)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    let target = current.join(file.as_os_str());
    Ok(read_target_nofollow(&target)?.map(|(bytes, _)| bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_atomically_and_skips_unchanged_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/tako.d.ts");
        assert!(write_generated_in(dir.path(), &path, "first").unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        assert!(!write_generated_in(dir.path(), &path, "first").unwrap());
        assert!(write_generated_in(dir.path(), &path, "second").unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        assert_eq!(
            read_generated_in(dir.path(), &path).unwrap().as_deref(),
            Some(b"second".as_slice())
        );
        assert!(
            read_generated_in(dir.path(), &dir.path().join("missing"))
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn preserves_existing_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tako.d.ts");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(write_generated_in(dir.path(), &path, "new").unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_target_and_parent_symlinks_without_touching_outside_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("victim");
        fs::write(&outside_file, "do not overwrite").unwrap();

        let linked_file = dir.path().join("tako.d.ts");
        symlink(&outside_file, &linked_file).unwrap();
        assert!(write_generated_in(dir.path(), &linked_file, "attacker").is_err());
        assert_eq!(
            fs::read_to_string(&outside_file).unwrap(),
            "do not overwrite"
        );
        assert!(read_generated_in(dir.path(), &linked_file).is_err());

        let linked_dir = dir.path().join("src");
        symlink(outside.path(), &linked_dir).unwrap();
        let under_link = linked_dir.join("tako.d.ts");
        assert!(write_generated_in(dir.path(), &under_link, "attacker").is_err());
        assert!(!outside.path().join("tako.d.ts").exists());
        assert!(!outside.path().join("new-file").exists());
        let deep = linked_dir.join("sub").join("tako.d.ts");
        assert!(write_generated_in(dir.path(), &deep, "attacker").is_err());
        assert!(!outside.path().join("sub/tako.d.ts").exists());
    }
}
