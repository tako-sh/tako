use std::path::{Path, PathBuf};

use crate::types::{
    EntrypointDef, EnvsDef, LocalEvalDef, LocalRunDef, LocalScriptDef, ManifestMainDef, PresetDef,
    RuntimeDef,
};

// ── Shared JS constants ────────────────────────────────────────────

fn js_entrypoint_candidates() -> Vec<String> {
    [
        "index.ts",
        "index.tsx",
        "index.js",
        "index.jsx",
        "index.mts",
        "index.mjs",
        "src/index.ts",
        "src/index.tsx",
        "src/index.js",
        "src/index.jsx",
        "src/index.mts",
        "src/index.mjs",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

fn js_manifest_main() -> Option<ManifestMainDef> {
    Some(ManifestMainDef {
        file: "package.json".to_string(),
        field: "main".to_string(),
    })
}

fn js_production_envs() -> EnvsDef {
    let mut envs = std::collections::HashMap::new();
    envs.insert(
        "production".to_string(),
        [("NODE_ENV".to_string(), "production".to_string())]
            .into_iter()
            .collect(),
    );
    envs.insert(
        "development".to_string(),
        [("NODE_ENV".to_string(), "development".to_string())]
            .into_iter()
            .collect(),
    );
    EnvsDef { environments: envs }
}

/// Walk up from `project_dir` to find the JS workspace/project root.
///
/// Returns the nearest ancestor directory (inclusive) that contains a lockfile.
/// Stop at the repository boundary. If there is no lockfile, use `project_dir`.
pub fn find_js_project_root(project_dir: &Path) -> PathBuf {
    let lockfile_names = [
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "yarn.lock",
        "package-lock.json",
        "npm-shrinkwrap.json",
    ];
    let mut current = project_dir;
    loop {
        for name in &lockfile_names {
            if current.join(name).is_file() {
                return current.to_path_buf();
            }
        }
        if current.join(".git").exists() {
            return project_dir.to_path_buf();
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return project_dir.to_path_buf(),
        }
    }
}

/// SDK launchers may be hoisted to an ancestor workspace. The app still
/// starts from its own directory and resolves user code relative to it.
pub fn js_sdk_entrypoint(project_dir: Option<&Path>, runtime: &str, role: &str) -> String {
    let relative = format!("node_modules/tako.sh/dist/entrypoints/{runtime}-{role}.mjs");
    if let Some(dir) = project_dir.and_then(|dir| {
        dir.ancestors()
            .find(|dir| dir.join("node_modules/tako.sh").is_dir())
    }) {
        return dir.join(relative).to_string_lossy().into_owned();
    }
    relative
}

fn js_local_run(runtime: &str) -> LocalRunDef {
    let mut extensions = vec!["js", "mjs", "cjs", "ts", "mts", "cts"];
    if runtime == "bun" {
        extensions.extend(["jsx", "tsx"]);
    }
    let command = vec![runtime.to_string(), "{script}".to_string()];
    LocalRunDef {
        scripts: vec![LocalScriptDef {
            extensions: extensions.into_iter().map(str::to_string).collect(),
            command: command.clone(),
        }],
        eval: Some(LocalEvalDef {
            temp_suffix: if runtime == "bun" { ".ts" } else { ".mts" }.to_string(),
            command,
        }),
    }
}

pub(crate) fn bun(project_dir: Option<&Path>) -> RuntimeDef {
    let mut envs = js_production_envs();
    envs.environments
        .entry("production".to_string())
        .or_default()
        .insert("BUN_ENV".to_string(), "production".to_string());
    envs.environments
        .entry("development".to_string())
        .or_default()
        .insert("BUN_ENV".to_string(), "development".to_string());

    RuntimeDef {
        entrypoint: EntrypointDef {
            candidates: js_entrypoint_candidates(),
            manifest: js_manifest_main(),
        },
        preset: PresetDef {
            main: Some("src/index.ts".to_string()),
            dev: vec![
                "bun".into(),
                "run".into(),
                js_sdk_entrypoint(project_dir, "bun", "server"),
                "{main}".into(),
            ],
            watch: vec![],
            build: Some("bun run --no-install --if-present build".to_string()),
        },
        presets: true,
        envs,
        local_run: js_local_run("bun"),
    }
}

pub(crate) fn node(project_dir: Option<&Path>) -> RuntimeDef {
    // Node 24 runs erasable TypeScript natively. JSX and TSX need a build.
    let mut candidates = js_entrypoint_candidates();
    candidates.retain(|file| !file.ends_with(".jsx") && !file.ends_with(".tsx"));
    RuntimeDef {
        entrypoint: EntrypointDef {
            candidates,
            manifest: js_manifest_main(),
        },
        preset: PresetDef {
            main: Some("index.js".to_string()),
            dev: vec![
                "node".into(),
                js_sdk_entrypoint(project_dir, "node", "server"),
                "{main}".into(),
            ],
            watch: vec![],
            build: None,
        },
        presets: true,
        envs: js_production_envs(),
        local_run: js_local_run("node"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bun_and_node_support_presets() {
        assert!(bun(None).presets);
        assert!(node(None).presets);
    }

    #[test]
    fn bun_defines_local_script_and_eval_rules() {
        let def = bun(None);
        let script_rule = def.local_run.scripts.first().unwrap();

        assert!(script_rule.extensions.contains(&"ts".to_string()));
        assert!(script_rule.extensions.contains(&"js".to_string()));
        assert_eq!(script_rule.command, vec!["bun", "{script}"]);
        assert_eq!(
            def.local_run.eval.as_ref().map(|eval| &eval.command),
            Some(&vec!["bun".to_string(), "{script}".to_string()])
        );
    }

    #[test]
    fn node_uses_hoisted_sdk_and_native_typescript() {
        let root = tempfile::TempDir::new().unwrap();
        let app = root.path().join("apps/app");
        let sdk = root.path().join("node_modules/tako.sh");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(root.path().join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(crate::find_runtime_project_root("node", &app), root.path());
        let def = node(Some(&app));
        assert_eq!(def.preset.dev[0], "node");
        assert_eq!(
            Path::new(&def.preset.dev[1]),
            sdk.join("dist/entrypoints/node-server.mjs")
        );
        assert_eq!(def.local_run.scripts[0].command, ["node", "{script}"]);
        assert!(def.local_run.scripts[0].extensions.contains(&"ts".into()));
        assert!(!def.local_run.scripts[0].extensions.contains(&"tsx".into()));
        assert_eq!(def.local_run.eval.unwrap().temp_suffix, ".mts");
        assert!(!def.envs.environments["production"].contains_key("BUN_ENV"));
    }

    #[test]
    fn find_js_project_root_returns_project_dir_when_lockfile_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("bun.lock"), "").unwrap();
        assert_eq!(find_js_project_root(tmp.path()), tmp.path());
    }

    #[test]
    fn find_js_project_root_walks_up_to_lockfile() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("monorepo");
        let app_dir = root.join("apps/web");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(root.join("bun.lock"), "").unwrap();
        assert_eq!(find_js_project_root(&app_dir), root);
    }

    #[test]
    fn find_js_project_root_falls_back_to_project_dir_when_no_lockfile() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let app_dir = repo.join("app");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(repo.join(".git"), "").unwrap();
        std::fs::write(tmp.path().join("package-lock.json"), "{}").unwrap();
        assert_eq!(find_js_project_root(&app_dir), app_dir);
    }

    #[test]
    fn find_js_project_root_finds_nearest_not_highest_lockfile() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let sub = root.join("sub");
        let app_dir = sub.join("app");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(root.join("bun.lock"), "").unwrap();
        std::fs::write(sub.join("npm-shrinkwrap.json"), "").unwrap();
        // Finds the nearest (innermost) lockfile ancestor
        assert_eq!(find_js_project_root(&app_dir), sub);
    }
}
