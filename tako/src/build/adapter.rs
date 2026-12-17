use std::fs;
use std::path::Path;

use tako_runtime::RuntimeDef;

use crate::build::infer_adapter_from_preset_reference;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetGroup {
    Js,
    None,
}

impl PresetGroup {
    pub fn id(self) -> &'static str {
        match self {
            PresetGroup::Js => "javascript",
            PresetGroup::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildAdapter {
    Bun,
    Node,
    Go,
    Rust,
    Unknown,
}

impl BuildAdapter {
    pub fn from_id(value: &str) -> Option<Self> {
        match value {
            "bun" => Some(BuildAdapter::Bun),
            "node" => Some(BuildAdapter::Node),
            "go" => Some(BuildAdapter::Go),
            "rust" => Some(BuildAdapter::Rust),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            BuildAdapter::Bun => "bun",
            BuildAdapter::Node => "node",
            BuildAdapter::Go => "go",
            BuildAdapter::Rust => "rust",
            BuildAdapter::Unknown => "unknown",
        }
    }

    pub fn default_preset(self) -> &'static str {
        self.id()
    }

    /// Whether this runtime participates in the remote framework preset catalog.
    pub fn supports_presets(self) -> bool {
        self.runtime_def().is_some_and(|def| def.presets)
    }

    pub fn preset_group(self) -> PresetGroup {
        if self.supports_presets() {
            PresetGroup::Js
        } else {
            PresetGroup::None
        }
    }

    pub fn runtime_def(self) -> Option<RuntimeDef> {
        tako_runtime::runtime_def_for(self.id(), None)
    }

    pub fn infer_main_entrypoint(self, project_dir: &Path) -> Option<String> {
        if self == BuildAdapter::Rust {
            return crate::build::cargo::inferred_binary(project_dir);
        }
        let def = self.runtime_def()?;
        infer_main_entrypoint_from_def(&def, project_dir)
    }

    pub fn infer_main_entrypoint_for(
        self,
        project_dir: &Path,
        config: &crate::config::TakoToml,
    ) -> Option<String> {
        if self == BuildAdapter::Rust {
            let app = crate::build::schemas::native_root(project_dir, config);
            return crate::build::cargo::inferred_binary_in(project_dir, &app);
        }
        self.infer_main_entrypoint(project_dir)
    }
}

/// Infer the main entrypoint for a project using the runtime definition.
pub fn infer_main_entrypoint_from_def(def: &RuntimeDef, project_dir: &Path) -> Option<String> {
    if let Some(ref manifest) = def.entrypoint.manifest
        && let Some(main) = infer_manifest_main(project_dir, &manifest.file, &manifest.field)
    {
        // JSON package main can be a bare module specifier; only use it when
        // it resolves to a project file. TOML runtime manifests (Cargo.toml)
        // name the binary directly.
        if manifest.file.ends_with(".toml")
            || project_dir.join(&main).is_file()
            || main.starts_with('.')
        {
            return Some(main);
        }
    }

    for candidate in &def.entrypoint.candidates {
        if project_dir.join(candidate).is_file() {
            return Some(candidate.clone());
        }
    }

    None
}

/// Generate the builtin base preset TOML content for a runtime alias.
/// Returns a minimal preset with just `main` from the runtime definition.
pub fn builtin_base_preset_content_for_alias(alias: &str) -> Option<String> {
    let def = tako_runtime::runtime_def_for(alias, None)?;
    let mut out = String::new();
    if let Some(ref main) = def.preset.main {
        out.push_str(&format!(
            "main = \"{}\"\n",
            main.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    Some(out)
}

/// Canonical build-adapter resolution shared by deploy, dev, run, codegen and
/// config helpers. Callers must not keep their own precedence rules.
pub(crate) fn resolve_build_adapter(
    project_dir: &Path,
    cfg: &crate::config::TakoToml,
) -> Result<BuildAdapter, String> {
    if let Some(adapter_override) = cfg
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return BuildAdapter::from_id(adapter_override).ok_or_else(|| {
            format!("Invalid runtime '{adapter_override}'. Choose bun, node, go, or rust.")
        });
    }

    // A Next.js project can use Bun to install while running on Node.
    if cfg
        .preset
        .as_deref()
        .is_some_and(crate::build::is_nextjs_preset)
    {
        return Ok(BuildAdapter::Node);
    }

    // A Cargo project owns its runtime even inside a Bun workspace. Otherwise
    // an ancestor `bun.lock` would cause JavaScript code generation and delete
    // the Rust app's schema. A local JavaScript manifest still wins for mixed
    // projects such as a Bun app with a native addon, unless the project ships
    // the explicit Rust schema exporter.
    if crate::build::schemas::has_rust_schema_exporter(project_dir, cfg)
        || crate::build::schemas::is_rust_native_project(project_dir, cfg)
    {
        return Ok(BuildAdapter::Rust);
    }
    // A compiled Go service is never selected by a workspace frontend lock.
    if project_dir.join("go.mod").is_file() {
        return Ok(BuildAdapter::Go);
    }

    if !cfg.start.is_empty() {
        // Require an explicit runtime or preset for an arbitrary command with
        // only frontend tooling; its lockfile must not choose the runtime.
        let Some(preset) = cfg
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(BuildAdapter::Unknown);
        };
        let inferred = infer_adapter_from_preset_reference(preset);
        if inferred != BuildAdapter::Unknown {
            return Ok(inferred);
        }
    }

    let adapter = detect_build_adapter(project_dir);
    if adapter == BuildAdapter::Node && (cfg.container.is_some() || cfg.image.is_some()) {
        // A supplied image may run an entirely different program.
        return Ok(BuildAdapter::Unknown);
    }
    Ok(adapter)
}

pub(crate) fn resolve_local_build_adapter(
    project_dir: &Path,
    cfg: &crate::config::TakoToml,
) -> Result<BuildAdapter, String> {
    resolve_build_adapter(project_dir, cfg)
}

pub fn detect_build_adapter(project_dir: &Path) -> BuildAdapter {
    // A local native manifest owns the project even inside a JavaScript
    // workspace. A local package.json keeps mixed projects on JavaScript.
    if project_dir.join("Cargo.toml").is_file() && !project_dir.join("package.json").is_file() {
        return BuildAdapter::Rust;
    }
    if project_dir.join("go.mod").is_file() {
        return BuildAdapter::Go;
    }

    // A nested npm, Yarn or pnpm project owns its own dependencies, even if
    // the surrounding workspace uses Bun.
    let js_root = tako_runtime::find_js_project_root(project_dir);
    if js_root.join("bun.lock").is_file() || js_root.join("bun.lockb").is_file() {
        return BuildAdapter::Bun;
    }

    if let Ok(contents) = std::fs::read_to_string(project_dir.join("package.json"))
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&contents)
        && let Some(scripts) = json.get("scripts").and_then(|s| s.as_object())
        && scripts.values().any(|v| {
            v.as_str().is_some_and(|s| {
                s.split(&[';', '&', '|', '\n'][..])
                    .any(|segment| segment.trim().starts_with("bun "))
            })
        })
    {
        return BuildAdapter::Bun;
    }
    if project_dir.join("package.json").is_file() {
        return BuildAdapter::Node;
    }
    BuildAdapter::Unknown
}

/// Read a main entrypoint from an arbitrary manifest file and field.
/// Supports JSON manifests (e.g. package.json with field "main").
/// Accepts any non-empty value — file paths, module specifiers, scoped packages.
/// Validation happens at deploy/dev time when the entrypoint actually resolves.
fn infer_manifest_main(project_dir: &Path, file: &str, field: &str) -> Option<String> {
    let manifest_path = project_dir.join(file);
    if !manifest_path.is_file() {
        return None;
    }

    let raw = fs::read_to_string(manifest_path).ok()?;
    let main = if file.ends_with(".toml") {
        let parsed: toml::Value = toml::from_str(&raw).ok()?;
        let mut value = &parsed;
        for segment in field.split('.') {
            value = value.get(segment)?;
        }
        value.as_str()?.trim().to_string()
    } else {
        let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let mut value = &parsed;
        for segment in field.split('.') {
            value = value.get(segment)?;
        }
        value.as_str()?.trim().to_string()
    };
    if main.is_empty() {
        return None;
    }

    Some(main)
}

#[cfg(test)]
mod tests {
    use super::{
        BuildAdapter, PresetGroup, builtin_base_preset_content_for_alias, detect_build_adapter,
    };
    use tempfile::TempDir;

    #[test]
    fn detect_build_adapter_uses_bun_lock_for_bun() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("bun.lock"), "").unwrap();
        assert_eq!(detect_build_adapter(temp.path()), BuildAdapter::Bun);
    }

    #[test]
    fn package_json_without_bun_evidence_selects_node() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();
        assert_eq!(detect_build_adapter(temp.path()), BuildAdapter::Node);
        std::fs::write(temp.path().join("package-lock.json"), "{}").unwrap();
        assert_eq!(detect_build_adapter(temp.path()), BuildAdapter::Node);
    }

    #[test]
    fn detect_build_adapter_finds_bun_lock_in_ancestor() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("bun.lock"), "").unwrap();
        let nested = temp.path().join("packages").join("my-app");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("package.json"), r#"{"name":"my-app"}"#).unwrap();
        assert_eq!(detect_build_adapter(&nested), BuildAdapter::Bun);
    }

    #[test]
    fn nearest_package_lock_takes_precedence_over_workspace_bun() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("bun.lock"), "").unwrap();
        for lock in [
            "package-lock.json",
            "npm-shrinkwrap.json",
            "pnpm-lock.yaml",
            "yarn.lock",
        ] {
            let nested = temp.path().join("packages").join(lock);
            std::fs::create_dir_all(&nested).unwrap();
            std::fs::write(nested.join("package.json"), r#"{"name":"my-app"}"#).unwrap();
            std::fs::write(nested.join(lock), "").unwrap();
            assert_eq!(detect_build_adapter(&nested), BuildAdapter::Node);
        }
    }

    #[test]
    fn detect_build_adapter_finds_bun_from_package_json_scripts() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("package.json"),
            r#"{"name":"demo","scripts":{"dev":"bun run index.ts"}}"#,
        )
        .unwrap();
        assert_eq!(detect_build_adapter(temp.path()), BuildAdapter::Bun);
    }

    #[test]
    fn bun_main_inference_prioritizes_package_json_main() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/index.ts"), "export {};").unwrap();
        std::fs::write(temp.path().join("custom-entry.js"), "export default {};").unwrap();
        std::fs::write(
            temp.path().join("package.json"),
            r#"{"name":"demo","main":"custom-entry.js"}"#,
        )
        .unwrap();

        let inferred = BuildAdapter::Bun.infer_main_entrypoint(temp.path());
        assert_eq!(inferred.as_deref(), Some("custom-entry.js"));
    }

    #[test]
    fn bun_main_inference_uses_requested_candidate_priority() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("index.jsx"), "export default {};").unwrap();
        std::fs::write(temp.path().join("src/index.ts"), "export {};").unwrap();

        let inferred = BuildAdapter::Bun.infer_main_entrypoint(temp.path());
        assert_eq!(inferred.as_deref(), Some("index.jsx"));
    }

    #[test]
    fn infer_skips_module_specifiers_from_package_json() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("package.json"),
            r#"{"name":"demo","main":"@example/server"}"#,
        )
        .unwrap();

        // Module specifiers are not file paths — inference returns None.
        // Preset main handles them instead.
        let inferred = BuildAdapter::Bun.infer_main_entrypoint(temp.path());
        assert_eq!(inferred, None);
    }

    #[test]
    fn infer_skips_bare_package_names_from_package_json() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("package.json"),
            r#"{"name":"demo","main":"my-lib"}"#,
        )
        .unwrap();

        let inferred = BuildAdapter::Bun.infer_main_entrypoint(temp.path());
        assert_eq!(inferred, None);
    }

    #[test]
    fn infer_skips_nonexistent_file_paths_from_package_json() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("package.json"),
            r#"{"name":"demo","main":"dist/server.js"}"#,
        )
        .unwrap();

        let inferred = BuildAdapter::Bun.infer_main_entrypoint(temp.path());
        assert_eq!(inferred, None);
    }

    #[test]
    fn builtin_base_preset_content_is_available_by_alias() {
        let bun = builtin_base_preset_content_for_alias("bun").expect("bun preset");
        let go = builtin_base_preset_content_for_alias("go").expect("go preset");

        assert!(bun.contains("main = \"src/index.ts\""));
        assert!(
            builtin_base_preset_content_for_alias("node")
                .unwrap()
                .contains("main = \"index.js\"")
        );
        assert!(go.contains("main = \"app\""));
        assert!(
            builtin_base_preset_content_for_alias("rust")
                .unwrap()
                .contains("main = \"app\"")
        );
    }

    #[test]
    fn build_adapter_from_id_parses_known_values() {
        assert_eq!(BuildAdapter::from_id("bun"), Some(BuildAdapter::Bun));
        assert_eq!(BuildAdapter::from_id("node"), Some(BuildAdapter::Node));
        assert_eq!(BuildAdapter::from_id("go"), Some(BuildAdapter::Go));
        assert_eq!(BuildAdapter::from_id("rust"), Some(BuildAdapter::Rust));
        assert_eq!(BuildAdapter::from_id("python"), None);
    }

    #[test]
    fn build_adapter_maps_to_preset_group() {
        assert_eq!(BuildAdapter::Bun.preset_group(), PresetGroup::Js);
        assert_eq!(BuildAdapter::Node.preset_group(), PresetGroup::Js);
        assert_eq!(BuildAdapter::Go.preset_group(), PresetGroup::None);
        assert_eq!(BuildAdapter::Rust.preset_group(), PresetGroup::None);
        assert_eq!(BuildAdapter::Unknown.preset_group(), PresetGroup::None);
        assert_eq!(PresetGroup::Js.id(), "javascript");
        assert_eq!(PresetGroup::None.id(), "none");
    }

    #[test]
    fn rust_infers_the_cargo_package_binary_name() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"users\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint(temp.path()),
            Some("users".to_string())
        );
    }

    #[test]
    fn rust_infers_the_named_binary_target_not_the_package_name() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"users\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"server\"\npath = \"src/server.rs\"\n",
        )
        .unwrap();
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint(temp.path()),
            Some("server".to_string())
        );
    }

    #[test]
    fn rust_explicit_bins_can_rename_discovered_sources() {
        for source in ["src/main.rs", "src/bin/api.rs", "src/bin/api/main.rs"] {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join(source);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fn main() {}\n").unwrap();
            std::fs::write(
                temp.path().join("Cargo.toml"),
                format!(
                    "[package]\nname = \"users\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[[bin]]\nname = \"server\"\npath = \"./{source}\"\n"
                ),
            )
            .unwrap();
            assert_eq!(
                BuildAdapter::Rust
                    .infer_main_entrypoint(temp.path())
                    .as_deref(),
                Some("server"),
                "{source}"
            );
        }
    }

    #[test]
    fn rust_prefers_default_run_and_leaves_ambiguous_targets_unset() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("src/bin")).unwrap();
        std::fs::write(temp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(temp.path().join("src/bin/admin.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"users\"\nversion = \"0.1.0\"\ndefault-run = \"admin\"\n",
        )
        .unwrap();
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint(temp.path()),
            Some("admin".to_string())
        );
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"users\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(BuildAdapter::Rust.infer_main_entrypoint(temp.path()), None);
    }

    #[test]
    fn rust_infers_the_only_binary_in_a_virtual_workspace() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("apps/api/src")).unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"apps/*\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("apps/api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("apps/api/src/main.rs"), "fn main() {}\n").unwrap();
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint(temp.path()),
            Some("api".to_string())
        );
    }

    #[test]
    fn rust_workspace_honors_exclude_and_default_members() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("crates/api/src")).unwrap();
        std::fs::create_dir_all(temp.path().join("crates/legacy/src")).unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/legacy\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        for name in ["api", "legacy"] {
            std::fs::write(
                temp.path().join("crates").join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(
                temp.path().join("crates").join(name).join("src/main.rs"),
                "fn main() {}\n",
            )
            .unwrap();
        }
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint(temp.path()),
            Some("api".to_string())
        );

        let selected = TempDir::new().unwrap();
        std::fs::create_dir_all(selected.path().join("apps/api/src")).unwrap();
        std::fs::write(
            selected.path().join("Cargo.toml"),
            "[package]\nname = \"root-lib\"\nversion = \"0.1.0\"\n\n[workspace]\nmembers = [\"apps/*\"]\ndefault-members = [\"apps/api\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            selected.path().join("apps/api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            selected.path().join("apps/api/src/main.rs"),
            "fn main() {}\n",
        )
        .unwrap();
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint(selected.path()),
            Some("api".to_string())
        );
    }

    #[test]
    fn rust_infers_from_configured_build_cwd() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("services/api/src")).unwrap();
        std::fs::write(
            temp.path().join("services/api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("services/api/src/main.rs"),
            "fn main() {}\n",
        )
        .unwrap();
        let config = crate::config::TakoToml::parse("[build]\ncwd = 'services/api'").unwrap();
        assert_eq!(
            BuildAdapter::Rust.infer_main_entrypoint_for(temp.path(), &config),
            Some("api".to_string())
        );
    }

    #[test]
    fn detect_build_adapter_uses_go_mod_for_go() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("go.mod"), "module example.com/app").unwrap();
        assert_eq!(detect_build_adapter(temp.path()), BuildAdapter::Go);
    }

    #[test]
    fn resolve_build_adapter_handles_compiled_and_mixed_projects() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let config = crate::config::TakoToml::default();
        assert_eq!(
            super::resolve_local_build_adapter(temp.path(), &config).unwrap(),
            BuildAdapter::Rust
        );
        // A local JS manifest keeps a mixed-ecosystem project on its JS runtime.
        std::fs::write(temp.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();
        std::fs::write(temp.path().join("bun.lock"), "").unwrap();
        assert_eq!(
            super::resolve_local_build_adapter(temp.path(), &config).unwrap(),
            BuildAdapter::Bun
        );
        // The explicit Rust exporter still owns schema/runtime selection.
        std::fs::create_dir_all(temp.path().join("examples")).unwrap();
        std::fs::write(
            temp.path().join("examples/tako_schema.rs"),
            "fn main() {}\n",
        )
        .unwrap();
        assert_eq!(
            super::resolve_local_build_adapter(temp.path(), &config).unwrap(),
            BuildAdapter::Rust
        );
    }

    #[test]
    fn resolve_build_adapter_keeps_arbitrary_start_commands_runtime_neutral() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("bun.lock"), "").unwrap();
        let nested = temp.path().join("apps").join("native");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("package.json"), r#"{"name":"tooling"}"#).unwrap();
        let config = crate::config::TakoToml {
            start: vec!["bin/app".into()],
            ..Default::default()
        };
        assert_eq!(
            super::resolve_local_build_adapter(&nested, &config).unwrap(),
            BuildAdapter::Unknown
        );
        let configured = crate::config::TakoToml {
            start: vec!["bin/app".into()],
            preset: Some("bun".into()),
            ..Default::default()
        };
        assert_eq!(
            super::resolve_local_build_adapter(&nested, &configured).unwrap(),
            BuildAdapter::Bun
        );
    }

    #[test]
    fn detect_build_adapter_uses_cargo_toml_for_rust() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"",
        )
        .unwrap();
        assert_eq!(detect_build_adapter(temp.path()), BuildAdapter::Rust);
        std::fs::write(temp.path().join("bun.lock"), "").unwrap();
        let app = temp.path().join("apps").join("rust");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("Cargo.toml"),
            "[package]\nname = \"rust\"\nversion = \"0.1.0\"",
        )
        .unwrap();
        assert_eq!(detect_build_adapter(&app), BuildAdapter::Rust);
    }

    #[test]
    fn builtin_base_preset_content_parses_as_valid_preset() {
        for alias in &["bun", "node", "go", "rust"] {
            let content = builtin_base_preset_content_for_alias(alias).unwrap();
            let parsed: toml::Value = toml::from_str(&content).unwrap_or_else(|e| {
                panic!("failed to parse generated preset for {alias}: {e}\n---\n{content}")
            });
            assert!(parsed.get("main").is_some(), "{alias} missing main");
        }
    }
}
