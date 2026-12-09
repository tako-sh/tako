use std::path::{Component, Path};

use super::BuildError;

mod dependencies;
pub use dependencies::BunDependencies;

/// Copy the project tree from `source_root` to `workdir`, respecting .gitignore.
/// Force-excludes `.git/`, `.tako/`, `.env*`, and `node_modules/`.
pub fn create_workdir(source_root: &Path, workdir: &Path) -> Result<(), BuildError> {
    if workdir.exists() {
        std::fs::remove_dir_all(workdir)?;
    }
    std::fs::create_dir_all(workdir)?;

    let mut walker = ignore::WalkBuilder::new(source_root);
    let walk_root = source_root.to_path_buf();
    walker
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .filter_entry(move |entry| {
            entry
                .path()
                .strip_prefix(&walk_root)
                .is_ok_and(|relative| !should_force_exclude(relative))
        });

    for entry in walker.build() {
        let entry = entry.map_err(|e| BuildError::ArchiveError(e.to_string()))?;
        let path = entry.path();
        let relative = path.strip_prefix(source_root).map_err(|e| {
            BuildError::ArchiveError(format!(
                "Failed to compute relative path for {}: {}",
                path.display(),
                e
            ))
        })?;

        if relative.as_os_str().is_empty() {
            continue;
        }

        let dest = workdir.join(relative);
        if let Some(ft) = entry.file_type() {
            if ft.is_dir() {
                std::fs::create_dir_all(&dest)?;
            } else if ft.is_file() {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(path, &dest)?;
            }
        }
    }

    Ok(())
}

/// Remove the workdir directory.
pub fn cleanup_workdir(workdir: &Path) {
    let _ = std::fs::remove_dir_all(workdir);
}

pub(super) fn should_force_exclude(relative_path: &Path) -> bool {
    for component in relative_path.components() {
        if let Component::Normal(name) = component {
            match name.to_str() {
                Some(".git") | Some(".tako") | Some("node_modules") => return true,
                Some(name) if name.starts_with(".env") => return true,
                _ => {}
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn setup_project(temp: &TempDir) -> PathBuf {
        let root = temp.path().join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".tako/cache")).unwrap();
        fs::create_dir_all(root.join("node_modules/some-pkg")).unwrap();
        fs::write(root.join("package.json"), r#"{"name":"test"}"#).unwrap();
        fs::write(root.join("src/index.ts"), "export {}").unwrap();
        fs::write(root.join(".git/config"), "git config").unwrap();
        fs::write(root.join(".tako/cache/data"), "cache").unwrap();
        fs::write(root.join(".env"), "SECRET=foo").unwrap();
        fs::write(root.join(".env.production"), "SECRET=bar").unwrap();
        fs::write(root.join("node_modules/some-pkg/index.js"), "module").unwrap();
        fs::write(root.join("README.md"), "readme").unwrap();
        root
    }

    #[test]
    fn create_workdir_copies_non_excluded_files() {
        let temp = TempDir::new().unwrap();
        let root = setup_project(&temp);
        let workdir = temp.path().join("workdir");

        create_workdir(&root, &workdir).unwrap();

        assert!(workdir.join("src/index.ts").exists());
        assert!(workdir.join("package.json").exists());
        assert!(workdir.join("README.md").exists());
    }

    #[test]
    fn create_workdir_excludes_git_tako_env_node_modules() {
        let temp = TempDir::new().unwrap();
        let root = setup_project(&temp);
        let workdir = temp.path().join("workdir");

        create_workdir(&root, &workdir).unwrap();

        assert!(!workdir.join(".git").exists());
        assert!(!workdir.join(".tako").exists());
        assert!(!workdir.join(".env").exists());
        assert!(!workdir.join(".env.production").exists());
        assert!(!workdir.join("node_modules").exists());
    }

    #[test]
    fn creates_isolated_workdir_inside_project_without_gitignore() {
        let temp = TempDir::new().unwrap();
        let project = temp.path();
        let workdir = project.join(".tako/build");
        fs::create_dir_all(project.join(".tako/state")).unwrap();
        fs::create_dir_all(project.join("node_modules/some-pkg")).unwrap();
        fs::write(project.join("index.ts"), "export {};").unwrap();
        fs::write(project.join(".tako/state/hidden"), "").unwrap();
        fs::write(project.join("node_modules/some-pkg/index.js"), "").unwrap();

        create_workdir(project, &workdir).unwrap();
        let files = fs::read_dir(&workdir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(files, ["index.ts"]);
    }

    #[test]
    fn cleanup_workdir_removes_directory() {
        let temp = TempDir::new().unwrap();
        let workdir = temp.path().join("workdir");
        fs::create_dir_all(workdir.join("sub")).unwrap();
        fs::write(workdir.join("sub/file.txt"), "test").unwrap();

        cleanup_workdir(&workdir);

        assert!(!workdir.exists());
    }

    #[test]
    fn cleanup_workdir_noop_for_missing_dir() {
        let temp = TempDir::new().unwrap();
        let workdir = temp.path().join("nonexistent");
        cleanup_workdir(&workdir); // Should not panic
    }

    #[cfg(unix)]
    #[test]
    fn create_workdir_preserves_executable_permission() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("script.sh"), "#!/bin/sh\necho hi").unwrap();
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(root.join("script.sh"), perms).unwrap();

        let workdir = temp.path().join("workdir");
        create_workdir(&root, &workdir).unwrap();

        let mode = fs::metadata(workdir.join("script.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111); // Executable bits preserved
    }
}
