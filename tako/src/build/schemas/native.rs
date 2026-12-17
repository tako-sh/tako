use super::{Manifest, model::invalid, resolve};
use crate::config::TakoToml;
use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
};

pub fn native_root(project: &Path, config: &TakoToml) -> PathBuf {
    config
        .build
        .cwd
        .as_ref()
        .map_or_else(|| project.to_path_buf(), |cwd| project.join(cwd))
}

/// The key this Cargo project uses for the `tako` dependency.
///
/// `tako gen` enables `schema` on that dependency, so it must use the local
/// dependency name when the crate is renamed.
pub(super) fn tako_dependency_key(root: &Path) -> String {
    let Some(manifest) = read_manifest(&root.join("Cargo.toml")) else {
        return "tako".to_string();
    };
    if let Some(key) = direct_tako_dependency(&manifest) {
        return key;
    }
    let workspace_keys = workspace_dependency_keys(&manifest);
    if workspace_keys.is_empty() {
        return "tako".to_string();
    }
    if let Some(workspace) = manifest
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
    {
        let workspace = Path::new(workspace);
        let workspace = if workspace.is_absolute() {
            workspace.to_path_buf()
        } else {
            root.join(workspace)
        };
        let manifest = if workspace.is_file() {
            workspace
        } else {
            workspace.join("Cargo.toml")
        };
        if let Some(workspace) = read_manifest(&manifest)
            && let Some(key) = workspace_tako_dependency(&workspace, &workspace_keys)
        {
            return key;
        }
        return "tako".to_string();
    }
    for directory in root.ancestors() {
        let Some(ancestor) = read_manifest(&directory.join("Cargo.toml")) else {
            continue;
        };
        if let Some(key) = workspace_tako_dependency(&ancestor, &workspace_keys) {
            return key;
        }
        if ancestor.get("workspace").is_some() {
            break;
        }
    }
    "tako".to_string()
}

fn read_manifest(path: &Path) -> Option<toml::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| toml::from_str(&contents).ok())
}

fn dependency_tables(manifest: &toml::Value) -> Vec<&toml::Table> {
    let mut tables = Vec::new();
    for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(dependencies) = manifest.get(table).and_then(toml::Value::as_table) {
            tables.push(dependencies);
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(dependencies) = target.get(table).and_then(toml::Value::as_table) {
                    tables.push(dependencies);
                }
            }
        }
    }
    tables
}

fn direct_tako_dependency(manifest: &toml::Value) -> Option<String> {
    for dependencies in dependency_tables(manifest) {
        for (key, dependency) in dependencies {
            if dependency.get("package").and_then(toml::Value::as_str) == Some("tako") {
                return Some(key.clone());
            }
            if key == "tako" && dependency.get("package").is_none() {
                return Some(key.clone());
            }
        }
    }
    None
}

fn workspace_dependency_keys(manifest: &toml::Value) -> Vec<String> {
    let mut keys = Vec::new();
    for dependencies in dependency_tables(manifest) {
        for (key, dependency) in dependencies {
            if dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                keys.push(key.clone());
            }
        }
    }
    keys
}

fn workspace_tako_dependency(manifest: &toml::Value, keys: &[String]) -> Option<String> {
    let dependencies = manifest.get("workspace")?.get("dependencies")?.as_table()?;
    for key in keys {
        let Some(dependency) = dependencies.get(key) else {
            continue;
        };
        if dependency.get("package").and_then(toml::Value::as_str) == Some("tako")
            || (key == "tako" && dependency.get("package").is_none())
        {
            return Some(key.clone());
        }
    }
    None
}

/// A Cargo project that ships the explicit Rust schema exporter.
///
/// The exporter, not runtime detection, selects schema generation so mixed
/// projects keep exporting their Rust contract.
pub fn has_rust_schema_exporter(project: &Path, config: &TakoToml) -> bool {
    let root = native_root(project, config);
    config
        .runtime
        .as_deref()
        .is_none_or(|runtime| runtime.trim().is_empty())
        && root.join("Cargo.toml").is_file()
        && root.join("examples/tako_schema.rs").is_file()
}

/// A Cargo project without a local JavaScript package. Ancestor workspace
/// manifests must not make a Rust app look like a JavaScript app, while a
/// local `package.json` keeps mixed projects on the JavaScript runtime.
pub fn is_rust_native_project(project: &Path, config: &TakoToml) -> bool {
    let root = native_root(project, config);
    config
        .runtime
        .as_deref()
        .is_none_or(|runtime| runtime.trim().is_empty())
        && root.join("Cargo.toml").is_file()
        && !root.join("package.json").is_file()
}

/// Native projects opt into exporting their API by providing the conventional
/// schema entry point. Import generation never needs the producer's toolchain.
pub fn generate_native(
    project: &Path,
    config: &TakoToml,
    rust: bool,
    update: bool,
) -> io::Result<bool> {
    let root = native_root(project, config);
    let app = config
        .name
        .as_ref()
        .ok_or_else(|| invalid("schema generation requires an app name"))?;
    let resolved = resolve(project, &config.schemas, update)?;
    if resolved
        .manifests
        .iter()
        .any(|schema| &schema.tako.app == app)
    {
        return Err(invalid("schemas cannot import the current app"));
    }
    let imports = if rust {
        super::rust(&resolved.manifests)?
    } else {
        super::golang(
            &resolved.manifests,
            &crate::build::go::detect_package_name(&root),
        )?
    };
    let exporter = if rust {
        root.join("examples/tako_schema.rs")
    } else {
        root.join("tako-schema/main.go")
    };
    let imports_path = root.join(if rust {
        "tako_imports.rs"
    } else {
        "tako_imports.go"
    });
    let previous = match std::fs::read(&imports_path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    // The exporting application can itself import generated types. Stage those
    // first so a clean checkout compiles, and restore them if exporting fails.
    let mut staged = StagedImports {
        root: project.to_path_buf(),
        path: imports_path,
        previous,
        committed: false,
    };
    let mut changed = super::write_generated_in(project, &staged.path, &imports)?;
    let schema = if exporter.is_file() {
        let mut command = if rust {
            let mut c = Command::new("cargo");
            c.args(["run", "--quiet", "--example", "tako_schema"]);
            c.arg("--features")
                .arg(format!("{}/schema", tako_dependency_key(&root)));
            c
        } else {
            let mut c = Command::new("go");
            c.args(["run", "./tako-schema"]);
            c
        };
        let output = command.current_dir(&root).output()?;
        if !output.status.success() {
            return Err(invalid(format!(
                "schema exporter failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        if output.stdout.len() > 4 * 1024 * 1024 {
            return Err(invalid("exported schema exceeds 4 MiB"));
        }
        let schema: Manifest = serde_json::from_slice(&output.stdout)?;
        if &schema.tako.app != app {
            return Err(invalid("exported schema app does not match tako.toml"));
        }
        schema.validate()?;
        // Validate portability before publishing a schema consumers cannot use.
        super::typescript(std::slice::from_ref(&schema))?;
        schema
    } else {
        Manifest::empty(app.clone())
    };
    let schema = serde_json::to_string_pretty(&schema)? + "\n";
    changed |= super::write_generated_in(project, &project.join("tako-schema.json"), &schema)?;
    changed |= resolved.commit()?;
    staged.committed = true;
    Ok(changed)
}

struct StagedImports {
    root: PathBuf,
    path: PathBuf,
    previous: Option<Vec<u8>>,
    committed: bool,
}
impl Drop for StagedImports {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(bytes) = &self.previous {
            let _ =
                crate::build::safe_write::write_generated_bytes_in(&self.root, &self.path, bytes);
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
