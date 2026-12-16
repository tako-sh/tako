use std::path::Path;

use crate::types::{EntrypointDef, EnvsDef, LocalRunDef, PresetDef, RuntimeDef};

/// Built-in Rust defaults. Cargo owns binary discovery through the build
/// adapter and generated images; Rust has no preset catalog.
pub(crate) fn runtime(_project_dir: Option<&Path>) -> RuntimeDef {
    RuntimeDef {
        entrypoint: EntrypointDef {
            candidates: Vec::new(),
            manifest: None,
        },
        preset: PresetDef {
            main: Some("app".to_string()),
            dev: vec!["cargo".to_string(), "run".to_string()],
            watch: vec![
                "**/*.rs".to_string(),
                "Cargo.toml".to_string(),
                "Cargo.lock".to_string(),
            ],
            build: Some("cargo build --release --locked".to_string()),
        },
        presets: false,
        envs: EnvsDef::default(),
        local_run: LocalRunDef {
            scripts: Vec::new(),
            eval: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_default_runtime_def() {
        let def = runtime(None);
        assert_eq!(def.preset.main.as_deref(), Some("app"));
        assert_eq!(
            def.preset.build.as_deref(),
            Some("cargo build --release --locked")
        );
        assert!(!def.presets);
    }

    #[test]
    fn rust_defers_entrypoints_to_cargo_targets() {
        let def = runtime(None);
        assert!(def.entrypoint.manifest.is_none());
        assert!(def.entrypoint.candidates.is_empty());
    }

    #[test]
    fn rust_watch_patterns() {
        let def = runtime(None);
        assert!(def.preset.watch.contains(&"**/*.rs".to_string()));
        assert!(def.preset.watch.contains(&"Cargo.toml".to_string()));
        assert!(def.preset.watch.contains(&"Cargo.lock".to_string()));
    }

    #[test]
    fn rust_dev_command() {
        let def = runtime(None);
        assert_eq!(def.preset.dev, vec!["cargo", "run"]);
    }

    #[test]
    fn rust_envs_are_empty() {
        let def = runtime(None);
        assert!(def.envs.environments.is_empty());
    }

    #[test]
    fn rust_has_no_file_backed_local_run_rule() {
        let def = runtime(None);
        assert!(def.local_run.scripts.is_empty());
        assert!(def.local_run.eval.is_none());
    }
}
