//! Filter local build inputs consistently for generated images, Dockerfiles and Compose.
use std::path::{Component, Path, PathBuf};

/// Paths that must never be copied verbatim, including via build.include.
pub fn excluded(path: &Path) -> bool {
    let mut cargo_home = false;
    path.components().any(|component| {
        if let Component::Normal(name) = component {
            if cargo_home
                && matches!(
                    name.to_str(),
                    Some("registry" | "git" | "credentials" | "credentials.toml")
                )
            {
                return true;
            }
            cargo_home = name == ".cargo";
            matches!(
                name.to_str(),
                Some(
                    ".git"
                        | ".tako"
                        | "node_modules"
                        | ".npmrc"
                        | ".netrc"
                        | ".ssh"
                        | ".aws"
                        | ".docker"
                        | ".git-credentials"
                        | ".gnupg"
                        | ".kube"
                        | ".pypirc"
                        | ".yarnrc.yml"
                )
            ) || name.to_str().is_some_and(|s| s.starts_with(".env"))
        } else {
            false
        }
    })
}

// Yarn settings share a file with registry tokens, plugins and arbitrary
// environment substitutions. Rebuild a small, typed subset from scratch.
// Never put YAML parser diagnostics (which may quote tokens) in build logs.
fn copy_yarn_settings(source: &Path, destination: &Path) -> Result<(), String> {
    use serde_json::Value;
    use std::io::Read;

    const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(source)
        .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("Read .yarnrc.yml: {e}"))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Ok(());
    }
    let Ok(Value::Object(mut settings)) = serde_yaml_ng::from_slice(&bytes) else {
        return Ok(());
    };
    settings.retain(|key, value| match key.as_str() {
        "nodeLinker" => matches!(value.as_str(), Some("node-modules" | "pnp" | "pnpm")),
        "nmHoistingLimits" => {
            matches!(value.as_str(), Some("none" | "workspaces" | "dependencies"))
        }
        "nmMode" => matches!(
            value.as_str(),
            Some("classic" | "hardlinks-local" | "hardlinks-global")
        ),
        "pnpMode" => matches!(value.as_str(), Some("strict" | "loose")),
        "nmSelfReferences" | "pnpEnableEsmLoader" | "enableScripts" | "enableGlobalCache" => {
            value.is_boolean()
        }
        _ => false,
    });
    if !settings.is_empty() {
        let yaml = serde_yaml_ng::to_string(&settings).map_err(|e| e.to_string())?;
        std::fs::write(destination, yaml)
            .map_err(|e| format!("Write filtered .yarnrc.yml: {e}"))?;
    }
    Ok(())
}

/// Copy the workspace-relative inputs. Skip unrelated subtrees before walking
/// them, but keep parent ignore rules even for contexts outside the app itself.
pub fn copy_selected(root: &Path, output: &Path, inputs: &[PathBuf]) -> Result<(), String> {
    copy_inputs(root, output, inputs, true)
}

/// Clone an already filtered build workspace without reapplying project ignore files.
pub fn copy_snapshot(root: &Path, output: &Path) -> Result<(), String> {
    copy_inputs(root, output, &[PathBuf::new()], false)
}

fn copy_inputs(
    root: &Path,
    output: &Path,
    inputs: &[PathBuf],
    honor_ignores: bool,
) -> Result<(), String> {
    std::fs::create_dir_all(output).map_err(|e| e.to_string())?;
    let inputs = inputs.to_vec();
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut walker = ignore::WalkBuilder::new(&root);
    let walk_root = root.clone();
    let destination = output.canonicalize().map_err(|e| e.to_string())?;
    walker
        .standard_filters(honor_ignores)
        .hidden(false)
        .require_git(false)
        .filter_entry(move |entry| {
            // A directory named target can also be project source. Only
            // prune directories with Cargo's build/cache markers.
            let cargo_output = entry.file_name() == "target"
                && entry.file_type().is_some_and(|kind| kind.is_dir())
                && (entry.path().join(".rustc_info.json").is_file()
                    || entry.path().join("CACHEDIR.TAG").is_file());
            !cargo_output
                && !entry.path().starts_with(&destination)
                && entry.path().strip_prefix(&walk_root).is_ok_and(|relative| {
                    // Ancestors are filtered before reaching this leaf. Only
                    // regular files can enter the dedicated Yarn sanitizer.
                    (!excluded(relative)
                        || (relative.ends_with(".yarnrc.yml")
                            && entry.file_type().is_some_and(|kind| kind.is_file())))
                        && inputs
                            .iter()
                            .any(|input| relative.starts_with(input) || input.starts_with(relative))
                })
        });
    for entry in walker.build() {
        let entry = entry.map_err(|e| e.to_string())?;
        let source = entry.path();
        let relative = source.strip_prefix(&root).map_err(|e| e.to_string())?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let dest = output.join(relative);
        if let Some(kind) = entry.file_type() {
            if kind.is_dir() {
                std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            } else if kind.is_file() && relative.ends_with(".yarnrc.yml") {
                copy_yarn_settings(source, &dest)?;
            } else if kind.is_file() {
                std::fs::copy(source, &dest)
                    .map_err(|e| format!("Copy build input '{}': {e}", relative.display()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_enter_nested_image_contexts() {
        for file in [
            ".env.production",
            "app/.ssh/config",
            ".git-credentials",
            "packages/app/.npmrc",
            "packages/app/.yarnrc.yml",
            ".docker/config.json",
            ".aws/credentials",
            ".cargo/credentials",
            "apps/service/.cargo/credentials.toml",
            ".cargo/registry/src/download.rs",
            ".cargo/git/checkouts/project/Cargo.toml",
            ".tako/secrets",
        ] {
            assert!(excluded(Path::new(file)), "{file}");
        }
        assert!(!excluded(Path::new("app/.dockerignore")));
        assert!(!excluded(Path::new("app/.cargo/config.toml")));
        assert!(!excluded(Path::new("app/src/registry/lib.rs")));
    }

    #[test]
    fn filters_local_cargo_state_but_preserves_project_settings_and_sources() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        let output = temp.path().join("context");
        for name in [
            ".cargo/config.toml",
            ".cargo/git/db/index",
            ".cargo/registry/src/lib.rs",
            ".cargo/credentials.toml",
            "app/target/CACHEDIR.TAG",
            "app/target/release/app",
            "app/src/target/mod.rs",
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "test").unwrap();
        }
        copy_selected(&root, &output, &[PathBuf::new()]).unwrap();
        assert!(output.join(".cargo/config.toml").is_file());
        assert!(output.join("app/src/target/mod.rs").is_file());
        assert_eq!(std::fs::read_dir(output.join(".cargo")).unwrap().count(), 1);
        assert!(!output.join("app/target").exists());
    }

    #[test]
    fn yarn_workspace_settings_are_filtered_and_survive_snapshotting() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        let selected = temp.path().join("selected");
        let snapshot = temp.path().join("snapshot");
        let app = Path::new("packages/web");
        let file = app.join(".yarnrc.yml");
        std::fs::create_dir_all(root.join(app)).unwrap();
        std::fs::write(root.join(".yarnrc.yml"), "nodeLinker: pnp").unwrap();
        std::fs::write(
            root.join(&file),
            r#"
nodeLinker: node-modules # private-token
nmHoistingLimits: workspaces
nmMode: hardlinks-local
nmSelfReferences: false
npmAuthToken: private-token
npmScopes:
  private:
    npmAuthIdent: private-token
yarnPath: ./private-token.cjs
pnpMode: ${PRIVATE_TOKEN}
enableGlobalCache: "private-token"
"#,
        )
        .unwrap();
        copy_selected(&root, &selected, &[app.into()]).unwrap();
        copy_snapshot(&selected, &snapshot).unwrap();
        for directory in [&selected, &snapshot] {
            assert!(!directory.join(".yarnrc.yml").exists());
            let bytes = std::fs::read_to_string(directory.join(&file)).unwrap();
            assert!(!bytes.contains("private-token"));
            assert_eq!(
                serde_yaml_ng::from_str::<serde_json::Value>(&bytes).unwrap(),
                serde_json::json!({
                    "nodeLinker": "node-modules",
                    "nmHoistingLimits": "workspaces",
                    "nmMode": "hardlinks-local",
                    "nmSelfReferences": false
                })
            );
        }
    }

    #[test]
    fn yarn_settings_never_fall_back_to_raw_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join(".ssh/.yarnrc.yml"), "nodeLinker: pnp").unwrap();
        for input in [
            "npmAuthToken: secret",
            "nodeLinker: ${TOKEN}",
            "nodeLinker: [secret]",
            "nodeLinker: node-modules\nsecret",
            "nmMode: secret",
            "enableScripts: [secret]",
            "nodeLinker: [secret",
        ] {
            std::fs::write(root.join(".yarnrc.yml"), input).unwrap();
            let copy = tempfile::tempdir().unwrap();
            copy_snapshot(&root, copy.path()).unwrap();
            assert_eq!(std::fs::read_dir(copy.path()).unwrap().count(), 0);
        }
    }
}
