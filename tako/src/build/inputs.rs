use std::path::{Component, Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use super::BuildError;

pub(crate) fn compile_patterns(
    source_root: &Path,
    patterns: &[String],
    kind: &str,
) -> Result<Option<Gitignore>, BuildError> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GitignoreBuilder::new(source_root);
    for pattern in patterns {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err(BuildError::ContextError(format!(
                "build {} patterns cannot contain empty entries",
                kind
            )));
        }
        builder.add_line(None, trimmed).map_err(|e| {
            BuildError::ContextError(format!("invalid {} glob '{}': {}", kind, trimmed, e))
        })?;
    }
    let gitignore = builder.build().map_err(|e| {
        BuildError::ContextError(format!("failed to build {} matcher: {}", kind, e))
    })?;
    Ok(Some(gitignore))
}

pub fn copy_build_files(
    source: &Path,
    destination: &Path,
    include_patterns: &[String],
) -> Result<(), BuildError> {
    for (file, relative) in workdir_files(source, include_patterns)? {
        let target = destination.join(&relative);
        if relative.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some(
                    "bun.lock"
                        | "bun.lockb"
                        | "yarn.lock"
                        | "pnpm-lock.yaml"
                        | "package-lock.json"
                        | ".npmrc"
                        | "tako.toml"
                )
            )
        }) {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(file, target)?;
    }
    Ok(())
}

fn workdir_files(
    workdir: &Path,
    include_patterns: &[String],
) -> Result<Vec<(PathBuf, PathBuf)>, BuildError> {
    let includes = compile_patterns(workdir, include_patterns, "include")?;

    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
    // Explicit build.include globs may select Git-ignored files.
    let mut walker = ignore::WalkBuilder::new(workdir);
    let root = workdir.to_path_buf();
    walker
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .require_git(false)
        .filter_entry(move |entry| {
            entry
                .path()
                .strip_prefix(&root)
                .is_ok_and(|relative| !should_workdir_force_exclude(relative))
        });

    for entry in walker.build() {
        let entry = entry.map_err(|e| BuildError::ContextError(e.to_string()))?;
        let file_type = match entry.file_type() {
            Some(ft) => ft,
            None => continue,
        };
        if !file_type.is_file() {
            continue;
        }

        let path = entry.path();
        let relative_path = path.strip_prefix(workdir).map_err(|e| {
            BuildError::ContextError(format!(
                "Failed to compute relative path for {}: {}",
                path.display(),
                e
            ))
        })?;

        if let Some(include_matcher) = &includes
            && !include_matcher
                .matched_path_or_any_parents(relative_path, false)
                .is_ignore()
        {
            continue;
        }

        files.push((path.to_path_buf(), relative_path.to_path_buf()));
    }

    files.sort_by(|a, b| a.1.cmp(&b.1));

    Ok(files)
}

pub(crate) fn should_workdir_force_exclude(relative_path: &Path) -> bool {
    if tako_compose::build_context::excluded(relative_path) {
        return true;
    }
    let mut previous_component: Option<&str> = None;
    for component in relative_path.components() {
        if let Component::Normal(name) = component {
            let component_name = name.to_str();
            if previous_component == Some(".next") && component_name == Some("cache") {
                return true;
            }
            match component_name {
                // Local outputs and package caches
                Some("target") | Some(".npm") | Some(".pnp.cjs") | Some(".pnp.loader.mjs") => {
                    return true;
                }
                // Build & lint caches
                Some(".turbo")
                | Some(".cache")
                | Some(".parcel-cache")
                | Some(".eslintcache")
                | Some(".stylelintcache") => return true,
                // Test coverage
                Some("coverage") | Some(".nyc_output") => return true,
                _ => {}
            }
            previous_component = component_name;
        }
    }
    if let Some(ext) = relative_path.extension().and_then(|e| e.to_str())
        && matches!(ext, "log" | "tsbuildinfo" | "pid" | "lcov")
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn copy_build_files_includes_only_matching_files() {
        let temp = TempDir::new().unwrap();
        let workdir = temp.path().join("workdir");
        let dest = temp.path().join("dest");

        fs::create_dir_all(workdir.join("dist")).unwrap();
        fs::write(workdir.join("dist/index.js"), "ok").unwrap();
        fs::write(workdir.join("app.json"), "{}").unwrap();

        copy_build_files(&workdir, &dest, &[String::from("dist/**")]).unwrap();

        assert!(dest.join("dist/index.js").is_file());
        assert!(!dest.join("app.json").exists());
    }
}
