//! Filter local build inputs consistently for native and container builds.
use std::path::{Component, Path, PathBuf};

pub fn excluded(path: &Path) -> bool {
    path.components().any(|component| {
        if let Component::Normal(name) = component {
            matches!(name.to_str(), Some(".git" | ".tako" | "node_modules"))
                || name.to_str().is_some_and(|s| s.starts_with(".env"))
        } else {
            false
        }
    })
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
            !entry.path().starts_with(&destination)
                && entry.path().strip_prefix(&walk_root).is_ok_and(|relative| {
                    !excluded(relative)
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
            } else if kind.is_file() {
                std::fs::copy(source, &dest)
                    .map_err(|e| format!("Copy build input '{}': {e}", relative.display()))?;
            }
        }
    }
    Ok(())
}
