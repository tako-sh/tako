use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(super) struct ProjectDeployLock {
    file: File,
}

impl Drop for ProjectDeployLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the open file description until exec.
        // Closing only our descriptor would leave the project locked meanwhile.
        let _ = self.file.unlock();
    }
}

fn git_repo_root(project_dir: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(project_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

pub(super) fn source_bundle_root(project_dir: &Path, runtime_id: &str) -> PathBuf {
    match git_repo_root(project_dir) {
        Some(root) if project_dir.starts_with(&root) => root,
        _ if matches!(runtime_id, "rust" | "go") => project_dir
            .ancestors()
            .find(|root| {
                if runtime_id == "go" {
                    return root.join("go.work").is_file();
                }
                std::fs::read_to_string(root.join("Cargo.toml"))
                    .ok()
                    .and_then(|contents| contents.parse::<toml::Table>().ok())
                    .is_some_and(|manifest| manifest.contains_key("workspace"))
            })
            .unwrap_or(project_dir)
            .to_path_buf(),
        _ => tako_runtime::find_runtime_project_root(runtime_id, project_dir),
    }
}

pub(super) fn deploy_lock_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".tako/deploy.lock")
}

pub(super) fn acquire_project_deploy_lock(project_dir: &Path) -> Result<ProjectDeployLock, String> {
    let path = deploy_lock_path(project_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }

    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("Failed to open {}: {e}", path.display()))?;

    match file.try_lock() {
        Ok(()) => {
            let mut guard = ProjectDeployLock { file };
            write_deploy_lock_pid(&mut guard.file)
                .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
            return Ok(guard);
        }
        Err(TryLockError::Error(err)) => {
            return Err(format!("Failed to lock {}: {err}", path.display()));
        }
        Err(TryLockError::WouldBlock) => {}
    }

    let owner_pid = read_deploy_lock_pid(&mut file);
    match owner_pid {
        Some(pid) => Err(format!(
            "Another deploy is already running for this project (PID {pid}). Wait for it to finish and try again."
        )),
        None => Err(
            "Another deploy is already running for this project. Wait for it to finish and try again."
                .to_string(),
        ),
    }
}

fn write_deploy_lock_pid(file: &mut File) -> std::io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    write!(file, "{}", std::process::id())?;
    file.sync_all()?;
    Ok(())
}

fn read_deploy_lock_pid(file: &mut File) -> Option<u32> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut raw = String::new();
    file.read_to_string(&mut raw).ok()?;
    raw.trim().parse::<u32>().ok()
}

#[cfg(test)]
#[test]
fn dropping_deploy_lock_unlocks_even_with_an_inherited_descriptor() {
    let project = tempfile::tempdir().unwrap();
    let lock = acquire_project_deploy_lock(project.path()).unwrap();
    let inherited = lock.file.try_clone().unwrap();
    drop(lock);
    let next = acquire_project_deploy_lock(project.path()).unwrap();
    drop(inherited);
    assert!(acquire_project_deploy_lock(project.path()).is_err());
    drop(next);
}
