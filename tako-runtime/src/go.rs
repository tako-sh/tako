use std::path::Path;

use crate::types::{EntrypointDef, EnvsDef, LocalRunDef, LocalScriptDef, PresetDef, RuntimeDef};

pub(crate) fn runtime(project_dir: Option<&Path>) -> RuntimeDef {
    let build = if project_dir.is_some_and(has_conventional_worker_binary) {
        "CGO_ENABLED=0 go build -o app . && CGO_ENABLED=0 go build -o worker ./cmd/worker"
    } else {
        "CGO_ENABLED=0 go build -o app ."
    };

    RuntimeDef {
        entrypoint: EntrypointDef {
            candidates: vec!["main.go".to_string()],
            manifest: None,
        },
        preset: PresetDef {
            main: Some("app".to_string()),
            dev: vec!["go".to_string(), "run".to_string(), ".".to_string()],
            watch: vec![
                "**/*.go".to_string(),
                "go.mod".to_string(),
                "go.sum".to_string(),
            ],
            build: Some(build.to_string()),
        },
        presets: false,
        envs: EnvsDef::default(),
        local_run: LocalRunDef {
            scripts: vec![LocalScriptDef {
                extensions: vec!["go".to_string()],
                command: vec!["go".to_string(), "run".to_string(), "{script}".to_string()],
            }],
            eval: None,
        },
    }
}

fn has_conventional_worker_binary(project_dir: &Path) -> bool {
    project_dir.join("cmd/worker/main.go").is_file()
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_default_runtime_def() {
        let def = runtime(None);
        assert_eq!(def.preset.main.as_deref(), Some("app"));
        assert_eq!(
            def.preset.build.as_deref(),
            Some("CGO_ENABLED=0 go build -o app .")
        );
        assert!(!def.presets);
    }

    #[test]
    fn go_builds_conventional_worker_binary_when_present() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("cmd/worker")).unwrap();
        std::fs::write(temp.path().join("cmd/worker/main.go"), "package main").unwrap();

        let def = runtime(Some(temp.path()));

        assert_eq!(
            def.preset.build.as_deref(),
            Some(
                "CGO_ENABLED=0 go build -o app . && CGO_ENABLED=0 go build -o worker ./cmd/worker"
            )
        );
    }

    #[test]
    fn go_watch_patterns() {
        let def = runtime(None);
        assert!(def.preset.watch.contains(&"**/*.go".to_string()));
        assert!(def.preset.watch.contains(&"go.mod".to_string()));
        assert!(def.preset.watch.contains(&"go.sum".to_string()));
    }

    #[test]
    fn go_dev_command() {
        let def = runtime(None);
        assert_eq!(def.preset.dev, vec!["go", "run", "."]);
    }

    #[test]
    fn go_defines_file_backed_local_run_only() {
        let def = runtime(None);
        let script_rule = def.local_run.scripts.first().unwrap();

        assert_eq!(script_rule.extensions, vec!["go"]);
        assert_eq!(script_rule.command, vec!["go", "run", "{script}"]);
        assert!(def.local_run.eval.is_none());
    }

    #[test]
    fn go_envs_are_empty() {
        let def = runtime(None);
        assert!(
            def.envs.environments.is_empty(),
            "Go doesn't need NODE_ENV or equivalent"
        );
    }
}
