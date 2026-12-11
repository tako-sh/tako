use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// Collect paths before Docker sees the model. The client works from a private
/// copy which preserves workspace-relative context and Dockerfile locations.
pub(super) fn stage(
    model: &Value,
    project: &Path,
    root: &Path,
    snapshot: &Path,
) -> Result<PathBuf, String> {
    let project = project.canonicalize().map_err(|e| e.to_string())?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    if snapshot
        .parent()
        .ok_or("Invalid Compose build directory")?
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with(&root)
    {
        return Err(
            "Set TMPDIR to a directory outside the source workspace before building.".into(),
        );
    }
    let project_relative = project
        .strip_prefix(&root)
        .map_err(|_| "Compose project must be inside the workspace")?;
    let mut inputs = BTreeSet::new();
    for definition in model["services"]
        .as_object()
        .ok_or("Compose has no services")?
        .values()
    {
        let Some(build) = definition.get("build") else {
            continue;
        };
        let context = build
            .as_str()
            .or_else(|| build["context"].as_str())
            .unwrap_or(".");
        let context = local_path(context, &project, &root, "build context")?;
        if !context.is_dir() {
            return Err("Compose build context must be a directory".into());
        }
        inputs.insert(context.clone());
        for key in build
            .as_object()
            .into_iter()
            .flat_map(|object| object.keys())
        {
            if !matches!(
                key.as_str(),
                "context"
                    | "dockerfile"
                    | "dockerfile_inline"
                    | "args"
                    | "target"
                    | "platforms"
                    | "no_cache"
                    | "pull"
                    | "labels"
                    | "additional_contexts"
                    | "secrets"
                    | "shm_size"
            ) {
                return Err(format!(
                    "Compose build.{key} is not supported in production"
                ));
            }
        }
        if build.get("dockerfile_inline").is_none() || build.get("dockerfile").is_some() {
            let dockerfile = build["dockerfile"].as_str().unwrap_or("Dockerfile");
            let file = local_path(dockerfile, &context, &root, "Dockerfile")?;
            let mut ignore = file.as_os_str().to_owned();
            ignore.push(".dockerignore");
            let ignore = PathBuf::from(ignore);
            if ignore.is_file() {
                inputs.insert(ignore);
            }
            inputs.insert(file);
        }
        let contexts = &build["additional_contexts"];
        let paths: Vec<_> = if let Some(object) = contexts.as_object() {
            object.values().map(Value::as_str).collect()
        } else {
            contexts
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| {
                    entry
                        .as_str()
                        .and_then(|v| v.split_once('='))
                        .map(|(_, path)| path)
                })
                .collect()
        };
        for path in paths {
            let path = path.ok_or("Invalid Compose additional context")?;
            if !path.starts_with("service:") || path.contains('$') {
                inputs.insert(local_path(
                    path,
                    &project,
                    &root,
                    "additional build context",
                )?);
            }
        }
    }
    for secret in model["secrets"]
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
    {
        if let Some(file) = secret.get("file") {
            inputs.insert(local_path(
                file.as_str().ok_or("Invalid Compose build secret file")?,
                &project,
                &root,
                "build secret",
            )?);
        }
    }
    let inputs: Vec<_> = inputs
        .into_iter()
        .map(|p| {
            p.strip_prefix(&root)
                .map(Path::to_owned)
                .map_err(|e| e.to_string())
        })
        .collect::<Result<_, _>>()?;
    crate::build_context::copy_selected(&root, snapshot, &inputs)?;
    for input in &inputs {
        if !snapshot.join(input).exists() {
            return Err(format!(
                "Compose build input '{}' is excluded by workspace ignore rules",
                input.display()
            ));
        }
    }
    let project = snapshot.join(project_relative);
    std::fs::create_dir_all(&project).map_err(|e| e.to_string())?;
    Ok(project)
}

fn local_path(path: &str, base: &Path, root: &Path, kind: &str) -> Result<PathBuf, String> {
    if Path::new(path).is_absolute()
        || path.contains(['$', '\\'])
        || path.starts_with('~')
        || path.contains("://")
    {
        return Err(format!(
            "Compose {kind} must be a literal workspace-relative path"
        ));
    }
    let mut resolved = base.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            Component::ParentDir if resolved != root => {
                resolved.pop();
            }
            _ => return Err(format!("Compose {kind} '{path}' is outside the workspace")),
        }
    }
    let canonical = resolved
        .canonicalize()
        .map_err(|e| format!("Read Compose {kind} '{path}': {e}"))?;
    if canonical != resolved {
        return Err(format!("Compose {kind} '{path}' follows a symbolic link"));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn only_selected_monorepo_contexts_and_build_files_are_staged() {
        let workspace = tempfile::tempdir().unwrap();
        let snapshot = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let project = root.join("app");
        for dir in ["app", "code/.tako", "aux", "ci", "unrelated"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "code/src",
            "code/.tako/private",
            "code/.env",
            "code/ignored",
            "code/.dockerignore",
            "aux/header",
            "ci/Containerfile",
            "ci/Containerfile.dockerignore",
            "ci/secret",
            "ci/unused",
            "app/compose.yaml",
            "unrelated/source",
        ] {
            fs::write(root.join(file), "test").unwrap();
        }
        fs::write(root.join(".gitignore"), "/code/ignored\n").unwrap();
        let model = json!({
            "services": {"web": {"build": {
                "context": "../code", "dockerfile": "../ci/Containerfile",
                "additional_contexts": {"headers": "../aux"}
            }}},
            "secrets": {"build_token":{"file":"../ci/secret"}}
        });
        stage(&model, &project, root, snapshot.path()).unwrap();
        for file in [
            "code/src",
            "code/.dockerignore",
            "aux/header",
            "ci/Containerfile",
            "ci/Containerfile.dockerignore",
            "ci/secret",
        ] {
            assert!(snapshot.path().join(file).is_file(), "missing {file}");
        }
        for file in [
            "code/.tako",
            "code/.env",
            "code/ignored",
            "ci/unused",
            "app/compose.yaml",
            "unrelated",
        ] {
            assert!(!snapshot.path().join(file).exists(), "unexpected {file}");
        }
        let escaped = json!({"services":{"web":{"build":{"context":"../../outside"}}}});
        assert!(
            stage(&escaped, &project, root, snapshot.path())
                .unwrap_err()
                .contains("outside the workspace")
        );
    }
}
