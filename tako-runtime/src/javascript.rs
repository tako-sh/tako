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
/// Falls back to `project_dir` if no lockfile is found anywhere in the tree.
pub fn find_js_project_root(project_dir: &Path) -> PathBuf {
    let lockfile_names = [
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "yarn.lock",
        "package-lock.json",
    ];
    let mut current = project_dir;
    loop {
        for name in &lockfile_names {
            if current.join(name).is_file() {
                return current.to_path_buf();
            }
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return project_dir.to_path_buf(),
        }
    }
}

/// Development runs through the SDK HTTP entrypoint unless a framework
/// supplies its own dev server. The dev server manages workflow workers separately.
fn js_dev_command_bun() -> Vec<String> {
    vec![
        "bun".to_string(),
        "run".to_string(),
        "node_modules/tako.sh/dist/entrypoints/bun-server.mjs".to_string(),
        "{main}".to_string(),
    ]
}

fn js_dev_command_node() -> Vec<String> {
    vec![
        "node".to_string(),
        "--experimental-strip-types".to_string(),
        "node_modules/tako.sh/dist/entrypoints/node-server.mjs".to_string(),
        "{main}".to_string(),
    ]
}

fn js_extensions() -> Vec<String> {
    ["js", "jsx", "mjs", "cjs"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn ts_extensions() -> Vec<String> {
    ["ts", "tsx", "mts", "cts"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn bun_local_run() -> LocalRunDef {
    let mut extensions = js_extensions();
    extensions.extend(ts_extensions());

    LocalRunDef {
        scripts: vec![LocalScriptDef {
            extensions,
            command: vec!["bun".to_string(), "{script}".to_string()],
        }],
        eval: Some(LocalEvalDef {
            temp_suffix: ".ts".to_string(),
            command: vec!["bun".to_string(), "{script}".to_string()],
        }),
    }
}

fn node_local_run() -> LocalRunDef {
    LocalRunDef {
        scripts: vec![
            LocalScriptDef {
                extensions: js_extensions(),
                command: vec!["node".to_string(), "{script}".to_string()],
            },
            LocalScriptDef {
                extensions: ts_extensions(),
                command: vec![
                    "node".to_string(),
                    "--experimental-strip-types".to_string(),
                    "{script}".to_string(),
                ],
            },
        ],
        eval: Some(LocalEvalDef {
            temp_suffix: ".ts".to_string(),
            command: vec![
                "node".to_string(),
                "--experimental-strip-types".to_string(),
                "{script}".to_string(),
            ],
        }),
    }
}

pub(crate) fn bun() -> RuntimeDef {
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
            dev: js_dev_command_bun(),
            watch: vec![],
            build: Some("bun run --no-install --if-present build".to_string()),
        },
        envs,
        local_run: bun_local_run(),
    }
}

pub(crate) fn node() -> RuntimeDef {
    RuntimeDef {
        entrypoint: EntrypointDef {
            candidates: js_entrypoint_candidates(),
            manifest: js_manifest_main(),
        },
        preset: PresetDef {
            main: Some("index.js".to_string()),
            dev: js_dev_command_node(),
            watch: vec![
                "**/*.ts", "**/*.tsx", "**/*.js", "**/*.jsx", "**/*.mts", "**/*.mjs",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            build: None,
        },
        envs: js_production_envs(),
        local_run: node_local_run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bun_defines_local_script_and_eval_rules() {
        let def = bun();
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
    fn node_defines_separate_js_and_ts_local_script_rules() {
        let def = node();
        let js_rule = def
            .local_run
            .scripts
            .iter()
            .find(|rule| rule.extensions.contains(&"js".to_string()))
            .unwrap();
        let ts_rule = def
            .local_run
            .scripts
            .iter()
            .find(|rule| rule.extensions.contains(&"ts".to_string()))
            .unwrap();

        assert_eq!(js_rule.command, vec!["node", "{script}"]);
        assert_eq!(
            ts_rule.command,
            vec!["node", "--experimental-strip-types", "{script}"]
        );
        assert_eq!(
            def.local_run.eval.as_ref().map(|eval| &eval.command),
            Some(&vec![
                "node".to_string(),
                "--experimental-strip-types".to_string(),
                "{script}".to_string()
            ])
        );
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
        let app_dir = tmp.path().join("app");
        std::fs::create_dir_all(&app_dir).unwrap();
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
        std::fs::write(sub.join("bun.lock"), "").unwrap();
        // Finds the nearest (innermost) lockfile ancestor
        assert_eq!(find_js_project_root(&app_dir), sub);
    }
}
