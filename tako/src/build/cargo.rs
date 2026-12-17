use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolve the single Cargo binary target for init/deploy inference.
pub(crate) fn inferred_binary(app: &Path) -> Option<String> {
    inferred_binary_in(app, app)
}

/// Resolve a binary from a build directory whose Cargo manifest may live in an
/// ancestor inside `root`.
pub(crate) fn inferred_binary_in(root: &Path, app: &Path) -> Option<String> {
    let dir = manifest_dir(root, app)?;
    let manifest = read_manifest(&dir).ok()?;
    resolve_default_binary(&manifest, &dir).ok().flatten()
}

fn manifest_dir(root: &Path, app: &Path) -> Option<PathBuf> {
    app.ancestors()
        .take_while(|path| path.starts_with(root))
        .find(|path| path.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

fn read_manifest(app: &Path) -> Result<toml::Value, String> {
    let manifest =
        fs::read_to_string(app.join("Cargo.toml")).map_err(|e| format!("Read Cargo.toml: {e}"))?;
    toml::from_str(&manifest).map_err(|e| format!("Parse Cargo.toml: {e}"))
}

fn package_bins(manifest: &toml::Value, package_dir: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut explicit_paths = BTreeSet::new();
    for bin in manifest
        .get("bin")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(name) = bin.get("name").and_then(toml::Value::as_str) {
            let name = name.trim();
            if !name.is_empty() {
                names.insert(name.to_owned());
                if let Some(path) = bin.get("path").and_then(toml::Value::as_str) {
                    explicit_paths.insert(package_dir.join(path));
                }
            }
        }
    }
    let package = manifest.get("package");
    if package
        .and_then(|package| package.get("autobins"))
        .and_then(toml::Value::as_bool)
        != Some(false)
    {
        // An explicit target can rename an otherwise auto-discovered source.
        let implicit = |path: &Path| path.is_file() && !explicit_paths.contains(path);
        if implicit(&package_dir.join("src/main.rs"))
            && let Some(name) = package
                .and_then(|package| package.get("name"))
                .and_then(toml::Value::as_str)
        {
            names.insert(name.trim().to_owned());
        }
        if let Ok(entries) = fs::read_dir(package_dir.join("src/bin")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "rs") && implicit(&path) {
                    if let Some(stem) = path.file_stem() {
                        names.insert(stem.to_string_lossy().into_owned());
                    }
                } else if path.is_dir() && implicit(&path.join("main.rs")) {
                    names.insert(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    names.remove("");
    names
}

fn default_run(manifest: &toml::Value) -> Option<String> {
    manifest
        .get("package")
        .and_then(|package| package.get("default-run"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn resolve_package_binary(
    manifest: &toml::Value,
    package_dir: &Path,
) -> Result<Option<String>, String> {
    let names = package_bins(manifest, package_dir);
    if let Some(default) = default_run(manifest)
        && names.contains(&default)
    {
        return Ok(Some(default));
    }
    if names.len() == 1 {
        return Ok(names.into_iter().next());
    }
    Ok(None)
}

fn workspace_member_dirs(root: &Path, manifest: &toml::Value) -> Result<Vec<PathBuf>, String> {
    let Some(workspace) = manifest.get("workspace") else {
        return Ok(Vec::new());
    };
    let default_members = workspace
        .get("default-members")
        .and_then(toml::Value::as_array)
        .filter(|values| !values.is_empty());
    let patterns =
        default_members.or_else(|| workspace.get("members").and_then(toml::Value::as_array));
    let excludes: Vec<&str> = workspace
        .get("exclude")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .collect();
    let mut dirs = Vec::new();
    for pattern in patterns.into_iter().flatten() {
        let Some(pattern) = pattern.as_str() else {
            continue;
        };
        if pattern.trim().is_empty() {
            continue;
        }
        for dir in expand_member_pattern(root, pattern.trim()) {
            let relative = dir.strip_prefix(root).unwrap_or(&dir);
            if dir.join("Cargo.toml").is_file()
                && !dirs.contains(&dir)
                && !excludes
                    .iter()
                    .any(|pattern| path_matches_pattern(relative, pattern))
            {
                dirs.push(dir);
            }
        }
    }
    Ok(dirs)
}

fn resolve_workspace_binary(root: &Path, manifest: &toml::Value) -> Result<Option<String>, String> {
    let dirs = workspace_member_dirs(root, manifest)?;
    if dirs.len() == 1 {
        let dir = &dirs[0];
        let member = read_manifest(dir)?;
        if member.get("package").is_some() {
            return resolve_package_binary(&member, dir);
        }
    }
    let mut names = BTreeSet::new();
    for dir in dirs {
        let member = read_manifest(&dir)?;
        if member.get("package").is_some() {
            names.extend(package_bins(&member, &dir));
        }
    }
    if names.len() == 1 {
        return Ok(names.into_iter().next());
    }
    Ok(None)
}

fn resolve_default_binary(manifest: &toml::Value, app: &Path) -> Result<Option<String>, String> {
    let workspace_selected = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("default-members"))
        .and_then(toml::Value::as_array)
        .is_some_and(|values| !values.is_empty());
    if manifest.get("workspace").is_some()
        && (workspace_selected || manifest.get("package").is_none())
    {
        return resolve_workspace_binary(app, manifest);
    }
    if manifest.get("package").is_some() {
        return resolve_package_binary(manifest, app);
    }
    Ok(None)
}

fn expand_member_pattern(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut paths = vec![root.to_path_buf()];
    for part in pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
    {
        let mut next = Vec::new();
        if part.contains(['*', '?']) {
            for base in &paths {
                let Ok(entries) = fs::read_dir(base) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if wildcard_match(part, &entry.file_name().to_string_lossy()) {
                        next.push(entry.path());
                    }
                }
            }
        } else {
            for base in &paths {
                let candidate = base.join(part);
                if candidate.is_dir() {
                    next.push(candidate);
                }
            }
        }
        paths = next;
    }
    paths
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    fn go(pattern: &[u8], value: &[u8]) -> bool {
        match pattern {
            [] => value.is_empty(),
            [b'*', rest @ ..] => go(rest, value) || (!value.is_empty() && go(pattern, &value[1..])),
            [b'?', rest @ ..] => !value.is_empty() && go(rest, &value[1..]),
            [byte, rest @ ..] => value.first() == Some(byte) && go(rest, &value[1..]),
        }
    }
    go(pattern.as_bytes(), value.as_bytes())
}

fn path_matches_pattern(relative: &Path, pattern: &str) -> bool {
    fn go(pattern: &[&str], relative: &[&str]) -> bool {
        if pattern.is_empty() {
            return relative.is_empty();
        }
        if pattern[0] == "**" {
            return go(&pattern[1..], relative)
                || (!relative.is_empty() && go(pattern, &relative[1..]));
        }
        !relative.is_empty()
            && wildcard_match(pattern[0], relative[0])
            && go(&pattern[1..], &relative[1..])
    }
    let relative: Vec<&str> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    let pattern = pattern
        .strip_prefix("./")
        .unwrap_or(pattern)
        .trim_end_matches('/');
    let pattern: Vec<&str> = pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    go(&pattern, &relative)
}

/// Resolve the Cargo binary target used by generated images.
pub(crate) fn binary(context: &Path, app: &Path, main: &str) -> Result<String, String> {
    if !app
        .ancestors()
        .take_while(|p| p.starts_with(context))
        .any(|p| p.join("Cargo.lock").is_file())
    {
        return Err(
            "Rust images require a committed Cargo.lock in the package or workspace".into(),
        );
    }
    let dir = manifest_dir(context, app)
        .ok_or_else(|| format!("Read Cargo.toml: no Cargo.toml found for {}", app.display()))?;
    let manifest = read_manifest(&dir)?;
    let name = if !main.is_empty() {
        main.to_owned()
    } else {
        resolve_default_binary(&manifest, &dir)?.ok_or_else(|| {
            "Set main to the Cargo binary name for this workspace or multi-binary package"
                .to_string()
        })?
    };
    if name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || name.is_empty()
    {
        return Err("Rust main must be a Cargo binary name".into());
    }
    Ok(name)
}
