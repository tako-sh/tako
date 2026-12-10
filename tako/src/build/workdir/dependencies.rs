use std::collections::BTreeSet;
use std::fs::{self, DirEntry, File};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{BuildError, should_force_exclude};

pub struct BunDependencies {
    roots: Vec<PathBuf>,
    linked_files: BTreeSet<PathBuf>,
    pub fingerprint: String,
}

impl BunDependencies {
    /// Find installed dependencies for the filtered workspace and fingerprint their contents.
    pub fn read(source_root: &Path, workdir: &Path) -> Result<Self, BuildError> {
        let mut roots = find_dependency_roots(source_root, workdir)?;
        roots.sort();
        let mut hash = Sha256::new();
        let mut buffer = [0; 8192];
        let mut linked_targets = BTreeSet::new();
        for root in &roots {
            hash_dependency(
                source_root,
                root,
                &mut hash,
                &mut buffer,
                &mut linked_targets,
            )?;
        }

        let canonical_root = source_root.canonicalize()?;
        let mut linked_files = BTreeSet::new();
        for path in linked_targets {
            if should_force_exclude(&path) {
                continue;
            }
            let canonical = match source_root.join(&path).canonicalize() {
                Ok(canonical) => canonical,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !canonical.starts_with(&canonical_root) {
                return Err(escaping_link(&source_root.join(path)));
            }
            find_linked_files(source_root, workdir, &path, &mut linked_files)?;
        }
        for path in &linked_files {
            hash_dependency(
                source_root,
                path,
                &mut hash,
                &mut buffer,
                &mut BTreeSet::new(),
            )?;
        }

        Ok(Self {
            roots,
            linked_files,
            fingerprint: hex::encode(hash.finalize()),
        })
    }

    /// Materialize the prepared inputs in an isolated workspace.
    pub fn copy_into(&self, source_root: &Path, workdir: &Path) -> Result<(), BuildError> {
        for root in &self.roots {
            copy_dependency(source_root, workdir, root)?;
        }
        for path in &self.linked_files {
            let destination = workdir.join(path);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(source_root.join(path), destination)?;
        }
        Ok(())
    }

    /// Check that the first copy contains the same inputs that identified the release.
    pub fn verify(&self, workspace: &Path) -> Result<(), BuildError> {
        let mut hash = Sha256::new();
        let mut buffer = [0; 8192];
        let mut linked_targets = BTreeSet::new();
        for path in self.roots.iter().chain(&self.linked_files) {
            hash_dependency(workspace, path, &mut hash, &mut buffer, &mut linked_targets)?;
        }
        if hex::encode(hash.finalize()) != self.fingerprint {
            return Err(BuildError::ArchiveError(
                "Prepared dependencies changed while copying the build workspace. Retry the deploy."
                    .into(),
            ));
        }
        Ok(())
    }
}

fn find_dependency_roots(source_root: &Path, workdir: &Path) -> Result<Vec<PathBuf>, BuildError> {
    let mut roots = Vec::new();
    // The workdir already excludes ignored source directories and dependencies.
    let mut walker = ignore::WalkBuilder::new(workdir);
    walker
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false);
    for entry in walker.build() {
        let entry = entry.map_err(|error| BuildError::ArchiveError(error.to_string()))?;
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir())
        {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(workdir)
            .map_err(|error| BuildError::ArchiveError(error.to_string()))?
            .join("node_modules");
        match fs::symlink_metadata(source_root.join(&relative)) {
            Ok(_) => roots.push(relative),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(roots)
}

fn copy_dependency(source_root: &Path, workdir: &Path, relative: &Path) -> Result<(), BuildError> {
    let source = source_root.join(relative);
    let target = workdir.join(relative);
    let file_type = fs::symlink_metadata(&source)?.file_type();
    if file_type.is_symlink() {
        let link = fs::read_link(&source)?;
        let link_target = dependency_link_target(source_root, relative, &link)?;
        let staged_link = if link.is_absolute() {
            workdir.join(link_target)
        } else {
            link
        };
        #[cfg(unix)]
        std::os::unix::fs::symlink(staged_link, target)?;
        #[cfg(windows)]
        if source.is_dir() {
            std::os::windows::fs::symlink_dir(staged_link, target)?;
        } else {
            std::os::windows::fs::symlink_file(staged_link, target)?;
        }
    } else if file_type.is_dir() {
        fs::create_dir(&target)?;
        for entry in sorted_entries(&source)? {
            copy_dependency(source_root, workdir, &relative.join(entry.file_name()))?;
        }
    } else if file_type.is_file() {
        fs::copy(source, target)?;
    } else {
        return Err(BuildError::ArchiveError(format!(
            "Unsupported dependency file '{}'",
            source.display()
        )));
    }
    Ok(())
}

fn dependency_link_target(
    workspace: &Path,
    relative: &Path,
    link: &Path,
) -> Result<PathBuf, BuildError> {
    let source = workspace.join(relative);
    if link.is_absolute() {
        let relative_target = link
            .strip_prefix(workspace)
            .map_err(|_| escaping_link(&source))?;
        normalize_link(Path::new(""), relative_target, &source)
    } else {
        normalize_link(relative.parent().unwrap_or(Path::new("")), link, &source)
    }
}

fn normalize_link(parent: &Path, target: &Path, source: &Path) -> Result<PathBuf, BuildError> {
    let mut resolved = parent.to_path_buf();
    for component in target.components() {
        match component {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            Component::ParentDir if resolved.pop() => {}
            _ => return Err(escaping_link(source)),
        }
    }
    Ok(resolved)
}

fn escaping_link(source: &Path) -> BuildError {
    BuildError::ArchiveError(format!(
        "Dependency link '{}' points outside the build workspace",
        source.display()
    ))
}

fn find_linked_files(
    source_root: &Path,
    workdir: &Path,
    relative: &Path,
    added: &mut BTreeSet<PathBuf>,
) -> Result<(), BuildError> {
    if should_force_exclude(relative) {
        return Ok(());
    }
    let source = source_root.join(relative);
    let destination = workdir.join(relative);
    let file_type = fs::symlink_metadata(&source)?.file_type();
    if file_type.is_dir() {
        for entry in sorted_entries(&source)? {
            find_linked_files(
                source_root,
                workdir,
                &relative.join(entry.file_name()),
                added,
            )?;
        }
    } else if file_type.is_file() && !destination.exists() {
        added.insert(relative.to_path_buf());
    }
    Ok(())
}

fn hash_dependency(
    workspace: &Path,
    relative: &Path,
    hash: &mut Sha256,
    buffer: &mut [u8],
    linked_targets: &mut BTreeSet<PathBuf>,
) -> Result<(), BuildError> {
    let path = workspace.join(relative);
    hash_path(hash, relative);
    let metadata = fs::symlink_metadata(&path)?;
    if metadata.is_symlink() {
        hash.update(b"link");
        let link = fs::read_link(&path)?;
        let target = dependency_link_target(workspace, relative, &link)?;
        if !target.as_os_str().is_empty() && !should_force_exclude(&target) {
            linked_targets.insert(target.clone());
        }
        hash.update([u8::from(link.is_absolute())]);
        hash_path(hash, if link.is_absolute() { &target } else { &link });
    } else if metadata.is_dir() {
        hash.update(b"dir");
        for entry in sorted_entries(&path)? {
            hash_dependency(
                workspace,
                &relative.join(entry.file_name()),
                hash,
                buffer,
                linked_targets,
            )?;
        }
    } else if metadata.is_file() {
        hash.update(b"file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            hash.update((metadata.permissions().mode() & 0o777).to_le_bytes());
        }
        hash.update(metadata.len().to_le_bytes());
        let mut file = File::open(path)?;
        loop {
            let size = file.read(buffer)?;
            if size == 0 {
                break;
            }
            hash.update(&buffer[..size]);
        }
    } else {
        return Err(BuildError::ArchiveError(format!(
            "Unsupported dependency file '{}'",
            path.display()
        )));
    }
    Ok(())
}

fn hash_path(hash: &mut Sha256, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn sorted_entries(path: &Path) -> std::io::Result<Vec<DirEntry>> {
    let mut entries = fs::read_dir(path)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(DirEntry::file_name);
    Ok(entries)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::build::create_workdir;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn prepared_dependencies_preserve_workspace_links_and_fingerprint_generated_files() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let snapshot = temp.path().join("snapshot");
        let target = temp.path().join("target-build");
        let package = "packages/ui";
        let generated = "packages/ui/dist/index.js";
        let pnpm = "node_modules/.pnpm/left@1/node_modules/left";
        fs::create_dir_all(source.join(package).join("dist")).unwrap();
        fs::create_dir_all(source.join(package).join("node_modules/.bin")).unwrap();
        fs::create_dir_all(source.join(pnpm)).unwrap();
        fs::write(source.join(".gitignore"), "**/dist/\n").unwrap();
        fs::write(source.join(package).join("package.json"), "{}").unwrap();
        fs::write(source.join(generated), "export default 1;").unwrap();
        fs::write(source.join(pnpm).join("index.js"), "export default 1;").unwrap();
        fs::set_permissions(
            source.join(pnpm).join("index.js"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("../packages/ui", source.join("node_modules/ui")).unwrap();
        symlink(
            ".pnpm/left@1/node_modules/left",
            source.join("node_modules/left"),
        )
        .unwrap();
        symlink(
            source.join("node_modules/left/index.js"),
            source.join(package).join("node_modules/.bin/left"),
        )
        .unwrap();

        create_workdir(&source, &snapshot).unwrap();
        let dependencies = BunDependencies::read(&source, &snapshot).unwrap();
        assert!(!snapshot.join("node_modules").exists());
        dependencies.copy_into(&source, &snapshot).unwrap();
        dependencies.verify(&snapshot).unwrap();
        assert_eq!(
            fs::read_to_string(snapshot.join("node_modules/ui/dist/index.js")).unwrap(),
            "export default 1;"
        );
        create_workdir(&snapshot, &target).unwrap();
        dependencies.copy_into(&snapshot, &target).unwrap();
        dependencies.verify(&target).unwrap();
        assert_eq!(
            fs::read_link(target.join(package).join("node_modules/.bin/left")).unwrap(),
            target.join("node_modules/left/index.js")
        );
        assert_eq!(
            fs::metadata(target.join("node_modules/left/index.js"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111
        );
        fs::write(snapshot.join(generated), "export default 2;").unwrap();
        assert!(dependencies.verify(&snapshot).is_err());
        assert_eq!(
            fs::read_to_string(source.join(generated)).unwrap(),
            "export default 1;"
        );
    }

    #[test]
    fn rejects_dependency_links_that_escape_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("node_modules")).unwrap();
        symlink("../../outside", source.join("node_modules/escape")).unwrap();
        let workdir = temp.path().join("build");
        create_workdir(&source, &workdir).unwrap();
        let Err(error) = BunDependencies::read(&source, &workdir) else {
            panic!("accepted a link pointing outside the workspace")
        };
        assert!(
            error
                .to_string()
                .contains("points outside the build workspace")
        );
    }
}
