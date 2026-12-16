mod go;
mod javascript;
mod rust;
mod sdk;
mod types;

pub use javascript::{find_js_project_root, js_sdk_entrypoint};
pub use sdk::{AppSdk, app_uses_sdk, detect_app_sdk};

/// Find the project root for the given runtime, starting from `project_dir`.
///
/// Bun and Node.js use the nearest JavaScript lockfile root.
/// Other runtimes use `project_dir` unchanged.
pub fn find_runtime_project_root(
    runtime_id: &str,
    project_dir: &std::path::Path,
) -> std::path::PathBuf {
    match runtime_id {
        "bun" | "node" => find_js_project_root(project_dir),
        _ => project_dir.to_path_buf(),
    }
}
pub use types::{
    EntrypointDef, EnvsDef, LocalEvalDef, LocalRunDef, LocalScriptDef, ManifestMainDef, PresetDef,
    RuntimeDef,
};

/// Get the local development and build defaults for a runtime.
pub fn runtime_def_for(id: &str, project_dir: Option<&std::path::Path>) -> Option<RuntimeDef> {
    match id {
        "bun" => Some(javascript::bun(project_dir)),
        "node" => Some(javascript::node(project_dir)),
        "go" => Some(go::runtime(project_dir)),
        "rust" => Some(rust::runtime(project_dir)),
        _ => None,
    }
}

/// Known runtime IDs.
pub const KNOWN_RUNTIME_IDS: &[&str] = &["bun", "node", "go", "rust"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_def_for_returns_all_known_runtimes() {
        for &id in KNOWN_RUNTIME_IDS {
            assert!(
                runtime_def_for(id, None).is_some(),
                "missing runtime for {id}"
            );
        }
    }

    #[test]
    fn runtime_def_for_returns_none_for_unknown() {
        assert!(runtime_def_for("python", None).is_none());
    }
}
