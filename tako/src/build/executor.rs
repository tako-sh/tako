//! Git metadata and deployment versions.

use std::path::PathBuf;
use std::process::Command;
use thiserror::Error;

/// Errors that can occur during build
#[derive(Debug, Error)]
pub enum BuildError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Failed to stage build context: {0}")]
    ContextError(String),

    #[error("Git error: {0}")]
    GitError(String),
}

/// Build executor
pub struct BuildExecutor {
    /// Working directory
    cwd: PathBuf,
}

impl BuildExecutor {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into() }
    }

    /// Get the current git commit hash (short form)
    pub fn get_git_commit(&self) -> Result<String, BuildError> {
        let output = Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&self.cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .map_err(|e| BuildError::GitError(e.to_string()))?;

        if !output.status.success() {
            return Err(BuildError::GitError(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Check if git working tree is dirty (has uncommitted changes)
    pub fn is_git_dirty(&self) -> Result<bool, BuildError> {
        let output = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&self.cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .map_err(|e| BuildError::GitError(e.to_string()))?;

        if !output.status.success() {
            return Err(BuildError::GitError(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        // If output is non-empty, there are uncommitted changes
        Ok(!output.stdout.is_empty())
    }

    /// Generate version string for deployment
    /// Format: {commit} or {commit}_{content_hash} if dirty
    pub fn generate_version(&self, content_hash: Option<&str>) -> Result<String, BuildError> {
        let commit = match self.get_git_commit() {
            Ok(commit) => commit,
            Err(_) => {
                // Fallback for directories without commits/repos.
                let suffix = if let Some(hash) = content_hash {
                    short_hash(hash).to_string()
                } else {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs().to_string())
                        .unwrap_or_else(|_| "0".to_string())
                };
                return Ok(format!("nogit_{}", suffix));
            }
        };
        let dirty = self.is_git_dirty()?;

        if dirty {
            // Include content hash to differentiate dirty builds
            let hash = content_hash.unwrap_or("dirty");
            Ok(format!("{}_{}", commit, short_hash(hash)))
        } else {
            Ok(commit)
        }
    }
}

fn short_hash(s: &str) -> &str {
    &s[..8.min(s.len())]
}

#[cfg(test)]
mod tests;
