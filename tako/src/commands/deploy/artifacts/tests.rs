use super::super::cache::artifact_cache_paths;
use super::container::build_container_target_artifacts;
use super::local_build::summarize_build_stages;
use super::packaging::package_target_artifact;
use super::*;
use crate::build::{BuildExecutor, BuildPreset};
use crate::commands::deploy::format::format_build_stages_summary_for_output;
use tempfile::TempDir;

#[test]
fn normalize_asset_root_rejects_invalid_paths() {
    assert!(normalize_asset_root(" ").is_err());
    assert!(normalize_asset_root("/tmp/assets").is_err());
    assert!(normalize_asset_root("../assets").is_err());
}

#[test]
fn build_asset_roots_combines_and_deduplicates_preset_and_project_values() {
    let preset = BuildPreset {
        name: "bun".to_string(),
        main: None,
        assets: vec!["public".to_string(), "dist/client".to_string()],
        dev: vec![],
        runtime_overrides: Default::default(),
    };
    let config = TakoToml {
        assets: vec!["dist/client".to_string(), "assets/shared".to_string()],
        ..Default::default()
    };
    let merged = build_asset_roots(&preset, &config).unwrap();
    assert_eq!(
        merged,
        vec![
            "public".to_string(),
            "dist/client".to_string(),
            "assets/shared".to_string()
        ]
    );
}

#[test]
fn build_artifact_exclude_patterns_collects_from_stages() {
    let mut config = TakoToml::default();
    config.build_stages = vec![
        crate::config::BuildStage {
            name: None,
            cwd: Some("apps/web".to_string()),
            install: None,
            run: "bun run build".to_string(),
            exclude: vec!["**/*.map".to_string()],
        },
        crate::config::BuildStage {
            name: None,
            cwd: None,
            install: None,
            run: "bun run build".to_string(),
            exclude: vec!["tmp/**".to_string()],
        },
    ];
    let excludes = build_artifact_exclude_patterns(&config);
    assert_eq!(
        excludes,
        vec!["apps/web/**/*.map".to_string(), "tmp/**".to_string()]
    );
}

#[test]
fn resolve_configured_workflow_run_uses_single_named_run() {
    let config = TakoToml::parse(
        r#"
[workflows.video]
run = ["./worker", "video"]
"#,
    )
    .unwrap();

    assert_eq!(
        resolve_configured_workflow_run(&config).unwrap(),
        Some(vec!["./worker".to_string(), "video".to_string()])
    );
}

#[test]
fn resolve_configured_workflow_run_rejects_multiple_runs_for_now() {
    let config = TakoToml::parse(
        r#"
[workflows.email]
run = ["./worker", "email"]

[workflows.video]
run = ["./worker", "video"]
"#,
    )
    .unwrap();

    let err = resolve_configured_workflow_run(&config).unwrap_err();
    assert!(err.contains("one workflow run command"));
}

#[test]
fn resolve_build_stages_prefers_config_stages() {
    let build = crate::config::BuildConfig {
        run: Some("should-not-run".to_string()),
        ..Default::default()
    };
    let stages = vec![crate::config::BuildStage {
        name: Some("app".to_string()),
        cwd: None,
        install: None,
        run: "bun run build".to_string(),
        exclude: Vec::new(),
    }];
    let resolved = resolve_build_stages(&build, &stages, Some("fallback"));
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name.as_deref(), Some("app"));
    assert_eq!(resolved[0].run, "bun run build");
}

#[test]
fn resolve_build_stages_uses_build_run_when_stages_empty() {
    let build = crate::config::BuildConfig {
        run: Some("make build".to_string()),
        install: Some("make deps".to_string()),
        cwd: Some("server".to_string()),
        ..Default::default()
    };
    let resolved = resolve_build_stages(&build, &[], Some("fallback"));
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].run, "make build");
    assert_eq!(resolved[0].install.as_deref(), Some("make deps"));
    assert_eq!(resolved[0].cwd.as_deref(), Some("server"));
}

#[test]
fn resolve_build_stages_falls_back_to_runtime_default() {
    let resolved = resolve_build_stages(
        &crate::config::BuildConfig::default(),
        &[],
        Some("bun run --if-present build"),
    );
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name.as_deref(), Some("default"));
    assert_eq!(resolved[0].run, "bun run --if-present build");
}

#[test]
fn default_bun_build_has_an_uncached_invocation() {
    let config = TakoToml::default();
    let app = TempDir::new().unwrap();
    let stages = || {
        resolve_build_stages(
            &config.build,
            &[],
            native_default_build(BuildAdapter::Bun, app.path(), app.path(), &config.build)
                .as_deref(),
        )
    };
    std::fs::write(
        app.path().join("package.json"),
        r#"{"scripts":{"dev":"bun index.ts"}}"#,
    )
    .unwrap();
    assert!(stages().is_empty());
    assert!(
        uncached_build_invocation(BuildAdapter::Bun, &config, &stages())
            .unwrap()
            .is_none()
    );

    std::fs::write(
        app.path().join("package.json"),
        r#"{
            // Bun accepts comments and trailing commas in package.json.
            "scripts":{"build":"echo $APP_BUILD_VALUE",},
        }"#,
    )
    .unwrap();
    assert!(!stages().is_empty());
    assert!(
        uncached_build_invocation(BuildAdapter::Bun, &config, &stages())
            .unwrap()
            .is_some()
    );
}

#[test]
fn bun_default_build_uses_the_nearest_workspace_manifest() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let app = workspace.join("projects/demo");
    std::fs::create_dir_all(&app).unwrap();
    let config = TakoToml::default();
    let default_build = || native_default_build(BuildAdapter::Bun, &workspace, &app, &config.build);

    let script = r#"{"scripts":{"build":"echo build"}}"#;
    std::fs::write(temp.path().join("package.json"), script).unwrap();
    assert!(
        default_build().is_none(),
        "manifests above the snapshot are out of scope"
    );

    let root_manifest = workspace.join("package.json");
    std::fs::write(&root_manifest, script).unwrap();
    assert!(
        default_build().is_some(),
        "the app inherits the workspace build"
    );

    let nearer_manifest = workspace.join("projects/package.json");
    std::fs::write(&nearer_manifest, "{}").unwrap();
    assert!(
        default_build().is_none(),
        "a nearer manifest without scripts stops the search"
    );

    std::fs::write(&nearer_manifest, "{ invalid").unwrap();
    std::fs::write(root_manifest, "{}").unwrap();
    assert!(
        default_build().is_some(),
        "Bun must be allowed to diagnose the invalid manifest"
    );
}

#[test]
fn resolve_build_stages_returns_empty_when_nothing_configured() {
    let resolved = resolve_build_stages(&crate::config::BuildConfig::default(), &[], None);
    assert!(resolved.is_empty());
}

#[test]
fn summarize_build_stages_lists_custom_stages() {
    let custom = vec![
        crate::config::BuildStage {
            name: None,
            cwd: None,
            install: None,
            run: "bun run build".to_string(),
            exclude: Vec::new(),
        },
        crate::config::BuildStage {
            name: Some("frontend-assets".to_string()),
            cwd: Some("frontend".to_string()),
            install: None,
            run: "bun run build".to_string(),
            exclude: Vec::new(),
        },
    ];
    assert_eq!(
        summarize_build_stages(&custom),
        vec!["Stage 1".to_string(), "Stage 'frontend-assets'".to_string()]
    );
}

#[test]
fn run_local_build_executes_custom_stages_in_order() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(workspace.join("frontend")).unwrap();
    let stages = vec![
        crate::config::BuildStage {
            name: None,
            cwd: None,
            install: None,
            run: "printf 'stage-1-run\\n' >> \"$TAKO_APP_DIR/order.log\"".to_string(),
            exclude: Vec::new(),
        },
        crate::config::BuildStage {
            name: Some("frontend-assets".to_string()),
            cwd: Some("frontend".to_string()),
            install: Some("printf 'stage-2-install\\n' >> \"$TAKO_APP_DIR/order.log\"".to_string()),
            run: "printf 'stage-2-run\\n' >> \"$TAKO_APP_DIR/order.log\"".to_string(),
            exclude: Vec::new(),
        },
    ];

    run_local_build(&workspace, &workspace, &workspace, &stages, &[], || {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(workspace.join("order.log"))
            .map_err(|error| error.to_string())?;
        writeln!(log, "prepare").map_err(|error| error.to_string())
    })
    .unwrap();
    let order = std::fs::read_to_string(workspace.join("order.log")).unwrap();
    assert_eq!(
        order,
        "prepare\nstage-1-run\nstage-2-install\nprepare\nstage-2-run\n"
    );
}

#[test]
fn build_install_can_prepare_dependencies_before_the_default_build() {
    let config = crate::config::BuildConfig {
        install: Some("prepare-project-dependencies".to_owned()),
        ..Default::default()
    };
    let stages = resolve_build_stages(&config, &[], Some("bun run build"));
    assert_eq!(
        stages[0].install.as_deref(),
        Some("prepare-project-dependencies")
    );
    assert_eq!(stages[0].run, "bun run build");
}

#[test]
fn run_local_build_errors_when_stage_working_dir_is_missing() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let stages = vec![crate::config::BuildStage {
        name: None,
        cwd: Some("frontend".to_string()),
        install: None,
        run: "true".to_string(),
        exclude: Vec::new(),
    }];

    let err =
        run_local_build(&workspace, &workspace, &workspace, &stages, &[], || Ok(())).unwrap_err();
    assert!(err.contains("Stage 1"));
    assert!(err.contains("working directory"));
}

#[test]
fn run_local_build_defaults_cwd_to_app_dir() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let app_dir = workspace.join("apps/myapp");
    std::fs::create_dir_all(&app_dir).unwrap();
    let stages = vec![crate::config::BuildStage {
        name: None,
        cwd: None,
        install: None,
        run: "touch marker.txt".to_string(),
        exclude: Vec::new(),
    }];
    run_local_build(&workspace, &workspace, &app_dir, &stages, &[], || Ok(())).unwrap();
    assert!(app_dir.join("marker.txt").exists());
    assert!(!workspace.join("marker.txt").exists());
}

#[test]
fn run_local_build_stage_cwd_relative_to_app_dir() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let app_dir = workspace.join("apps/myapp");
    let sdk_dir = workspace.join("sdk");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::create_dir_all(&sdk_dir).unwrap();
    let stages = vec![crate::config::BuildStage {
        name: Some("sdk".to_string()),
        cwd: Some("../../sdk".to_string()),
        install: None,
        run: "touch built.txt".to_string(),
        exclude: Vec::new(),
    }];
    run_local_build(&workspace, &workspace, &app_dir, &stages, &[], || Ok(())).unwrap();
    assert!(sdk_dir.join("built.txt").exists());
}

#[test]
fn run_local_build_stage_cwd_rejects_workspace_escape() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let app_dir = workspace.join("apps/myapp");
    std::fs::create_dir_all(&app_dir).unwrap();
    let stages = vec![crate::config::BuildStage {
        name: None,
        cwd: Some("../../../outside".to_string()),
        install: None,
        run: "true".to_string(),
        exclude: Vec::new(),
    }];
    let err =
        run_local_build(&workspace, &workspace, &app_dir, &stages, &[], || Ok(())).unwrap_err();
    assert!(err.contains("must not escape the project root"));
}

#[test]
#[cfg(unix)]
fn run_local_build_stage_cwd_rejects_symlink_escape() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let app_dir = workspace.join("apps/myapp");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, app_dir.join("linked-outside")).unwrap();
    let stages = vec![crate::config::BuildStage {
        name: None,
        cwd: Some("linked-outside".to_string()),
        install: None,
        run: "true".to_string(),
        exclude: Vec::new(),
    }];

    let err =
        run_local_build(&workspace, &workspace, &app_dir, &stages, &[], || Ok(())).unwrap_err();
    assert!(err.contains("must stay under the project root"));
}

#[test]
fn container_archives_track_only_the_image_and_selected_runtime_files() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("project");
    let cache = temp.path().join("cache");
    std::fs::create_dir_all(project.join("public")).unwrap();
    std::fs::write(project.join("public/logo.txt"), "logo").unwrap();
    std::fs::write(project.join("Dockerfile"), "FROM scratch").unwrap();
    std::fs::write(project.join(".env.production"), "SECRET=hidden").unwrap();
    std::fs::write(project.join("source.js"), "source").unwrap();
    let mut config = TakoToml::parse(r#"image = "registry.example/web:v1""#).unwrap();
    let groups = [ArtifactBuildGroup {
        build_target_label: "linux-x86_64-glibc".into(),
        cache_target_label: "shared-container".into(),
        target_labels: vec!["linux-x86_64-glibc".into(), "linux-aarch64-glibc".into()],
        display_target_label: None,
    }];
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let build = |config: &TakoToml| {
        let mut manifest = build_container_deploy_archive_manifest(
            "web",
            "production",
            "",
            300,
            None,
            None,
            None,
            HashMap::new(),
            Default::default(),
            "app".into(),
            None,
            None,
        );
        manifest.container_image.clone_from(&config.image);
        runtime
            .block_on(build_container_target_artifacts(
                &project, &project, &cache, manifest, config, &groups, None,
            ))
            .unwrap()
    };
    let (original, paths) = build(&config);
    assert_eq!(paths["linux-x86_64-glibc"], paths["linux-aarch64-glibc"]);
    let empty = TempDir::new().unwrap();
    BuildExecutor::extract_archive(&paths["linux-x86_64-glibc"], empty.path()).unwrap();
    assert!(empty.path().join("app.json").is_file());
    assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 1);
    std::fs::write(project.join("source.js"), "unrelated change").unwrap();
    assert_eq!(build(&config).0, original);
    config.build.include = vec!["public/**".into()];
    let (with_files, paths) = build(&config);
    assert_ne!(with_files, original);
    let included = TempDir::new().unwrap();
    BuildExecutor::extract_archive(&paths["linux-x86_64-glibc"], included.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(included.path().join("app/public/logo.txt")).unwrap(),
        "logo"
    );
    assert!(!included.path().join("app/source.js").exists());
    assert!(!included.path().join("app/Dockerfile").exists());
    std::fs::write(project.join("public/logo.txt"), "new logo").unwrap();
    assert_ne!(build(&config).0, with_files);
}

#[tokio::test]
#[ignore = "requires Docker Buildx"]
async fn dockerfile_archives_use_each_target_image_and_omit_the_context() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("Dockerfile"),
        "FROM scratch\nCOPY marker /marker\n",
    )
    .unwrap();
    std::fs::write(project.join("marker"), "image content").unwrap();
    std::fs::write(project.join("server.conf"), "extra file").unwrap();
    let config =
        TakoToml::parse("container = 'Dockerfile'\n[build]\ninclude = ['server.conf']").unwrap();
    let manifest = build_container_deploy_archive_manifest(
        "web",
        "production",
        "",
        300,
        None,
        None,
        None,
        HashMap::new(),
        Default::default(),
        "app".into(),
        None,
        None,
    );
    let groups = ["linux-x86_64-glibc", "linux-aarch64-glibc"].map(|label| ArtifactBuildGroup {
        build_target_label: label.into(),
        cache_target_label: label.into(),
        target_labels: vec![label.into()],
        display_target_label: Some(label.into()),
    });
    let cache = temp.path().join("cache");
    let build = || {
        build_container_target_artifacts(
            &project,
            &project,
            &cache,
            manifest.clone(),
            &config,
            &groups,
            None,
        )
    };
    let (first, archives) = build().await.unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for archive in archives.values() {
        let release = TempDir::new().unwrap();
        BuildExecutor::extract_archive(archive, release.path()).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(release.path().join("app.json")).unwrap())
                .unwrap();
        let id = manifest["container_image_id"].as_str().unwrap();
        let hex = tako_compose::image_bundle::validate_image_id(id).unwrap();
        assert!(release.path().join(format!("images/{hex}.tar")).is_file());
        assert_eq!(manifest["version"], first);
        assert!(release.path().join("app/server.conf").is_file());
        assert!(!release.path().join("app/marker").exists());
        assert!(!release.path().join("app/Dockerfile").exists());
        ids.insert(id.to_owned());
    }
    assert_eq!(ids.len(), 2);
    std::fs::write(project.join("marker"), "changed image content").unwrap();
    assert_ne!(first, build().await.unwrap().0);
}

#[test]
fn package_target_artifact_packages_workspace_root_contents() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("index.ts"), "console.log('ok');").unwrap();
    std::fs::write(workspace.join("app.json"), r#"{"main":"index.ts"}"#).unwrap();

    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let cache_paths = artifact_cache_paths(&cache_dir, "v1", Some("linux-aarch64-glibc"));
    let archive_size =
        package_target_artifact(&workspace, &cache_paths, "linux-aarch64-glibc").unwrap();
    assert!(archive_size > 0);

    let unpacked = temp.path().join("unpacked");
    BuildExecutor::extract_archive(&cache_paths.artifact_path, &unpacked).unwrap();

    assert!(unpacked.join("index.ts").exists());
    assert!(unpacked.join("app.json").exists());
}

#[test]
fn package_target_artifact_preserves_workspace_protocol_dependencies() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(
        workspace.join("package.json"),
        r#"{"name":"web","dependencies":{"tako.sh":"workspace:*"}}"#,
    )
    .unwrap();
    std::fs::write(workspace.join("src/app.ts"), "export default {};\n").unwrap();

    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let cache_paths = artifact_cache_paths(&cache_dir, "v1", Some("linux-aarch64-glibc"));
    let archive_size =
        package_target_artifact(&workspace, &cache_paths, "linux-aarch64-glibc").unwrap();
    assert!(archive_size > 0);

    let unpacked = temp.path().join("unpacked");
    BuildExecutor::extract_archive(&cache_paths.artifact_path, &unpacked).unwrap();
    let package_json = std::fs::read_to_string(unpacked.join("package.json")).unwrap();
    let package_json: serde_json::Value = serde_json::from_str(&package_json).unwrap();
    assert_eq!(
        package_json
            .get("dependencies")
            .and_then(|deps| deps.get("tako.sh"))
            .and_then(|value| value.as_str()),
        Some("workspace:*")
    );
}

#[test]
fn build_stage_summary_output_is_hidden_when_empty() {
    let summary: Vec<String> = vec![];
    assert_eq!(format_build_stages_summary_for_output(&summary, None), None);
}

#[test]
fn build_stage_summary_output_is_shown_when_non_empty() {
    let summary = vec!["Stage 'preset'".to_string(), "Stage 2".to_string()];
    assert_eq!(
        format_build_stages_summary_for_output(&summary, Some("linux-x86_64-glibc")),
        Some("Build stages for linux-x86_64-glibc: Stage 'preset' -> Stage 2".to_string())
    );
}

#[test]
fn prepare_build_phase_packages_container_release_without_native_entrypoint() {
    let project = TempDir::new().unwrap();
    let mut tako_config = TakoToml {
        image: Some("registry.example/web:v1".to_string()),
        ..Default::default()
    };
    tako_config.workflows.retention_ms = None;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let result = runtime.block_on(prepare_build_phase(
        project.path().to_path_buf(),
        project.path().to_path_buf(),
        project.path().to_path_buf(),
        "app".to_string(),
        "production".to_string(),
        tako_config,
        "javascript/vite".to_string(),
        BuildAdapter::Unknown,
        vec![(
            "local".to_string(),
            crate::config::ServerTarget {
                arch: "x86_64".to_string(),
                libc: "glibc".to_string(),
            },
        )],
        vec![ArtifactBuildGroup {
            build_target_label: "linux-x86_64-glibc".to_string(),
            cache_target_label: "container".to_string(),
            target_labels: vec!["linux-x86_64-glibc".to_string()],
            display_target_label: None,
        }],
        None,
        Some("Ship container update".to_string()),
    ));
    let build_phase = result.unwrap();

    assert_eq!(build_phase.manifest_main, "container");
    let archive = build_phase
        .artifacts_by_target
        .get("linux-x86_64-glibc")
        .unwrap();
    let unpacked = project.path().join("unpacked");
    BuildExecutor::extract_archive(archive, &unpacked).unwrap();
    let manifest_raw = std::fs::read_to_string(unpacked.join("app.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["description"], "Ship container update");
    assert_eq!(manifest["release_kind"], "container");
    assert_eq!(manifest["container_image"], "registry.example/web:v1");
    assert!(manifest["workflow_retention_ms"].is_null());
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "../../../../../tako-server/src/app_command.rs"]
#[allow(dead_code)]
mod server_manifest;

#[test]
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
fn prepare_build_phase_packages_native_artifact_with_start_without_runtime() {
    let project = TempDir::new().unwrap();
    let external = TempDir::new().unwrap();
    let executable = external.path().join("release-binary");
    std::fs::copy("/bin/true", &executable).unwrap();
    let mut tako_config = TakoToml {
        start: vec!["./app".to_string()],
        build: crate::config::BuildConfig {
            run: Some(format!("cp '{}' app", executable.display())),
            ..Default::default()
        },
        ..Default::default()
    };
    tako_config.workflows.retention_ms = Some(3_600_000);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let build = |description| {
        runtime.block_on(prepare_build_phase(
            project.path().to_path_buf(),
            project.path().to_path_buf(),
            project.path().to_path_buf(),
            "app".to_string(),
            "production".to_string(),
            tako_config.clone(),
            "unknown".to_string(),
            BuildAdapter::Unknown,
            vec![(
                "local".to_string(),
                crate::config::ServerTarget {
                    arch: "x86_64".to_string(),
                    libc: "glibc".to_string(),
                },
            )],
            vec![ArtifactBuildGroup {
                build_target_label: "linux-x86_64-glibc".to_string(),
                cache_target_label: "native".to_string(),
                target_labels: vec!["linux-x86_64-glibc".to_string()],
                display_target_label: None,
            }],
            None,
            description,
        ))
    };
    let result = build(None);
    let build_phase = result.unwrap();

    assert_eq!(build_phase.manifest_main, "./app");
    let archive = build_phase
        .artifacts_by_target
        .get("linux-x86_64-glibc")
        .unwrap();
    let unpacked = project.path().join("unpacked-native");
    BuildExecutor::extract_archive(archive, &unpacked).unwrap();
    let parsed_by_server = server_manifest::load_release_manifest(&unpacked).unwrap();
    parsed_by_server.validate_native(&unpacked).unwrap();
    let manifest_raw = std::fs::read_to_string(unpacked.join("app.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["description"], "Local source snapshot");
    assert_eq!(manifest["release_kind"], "native");
    assert_eq!(
        manifest["native"]["http"],
        serde_json::json!({"executable":"app","args":[]})
    );
    assert_eq!(manifest["native"]["target"], "linux-x86_64-glibc");
    assert_eq!(manifest["workflow_retention_ms"], 3_600_000);
    assert!(manifest.get("runtime_version").is_none());
    assert!(unpacked.join("app").is_file());

    // The configured build reads an external file, so changing it must produce a new release.
    std::fs::remove_dir_all(&unpacked).unwrap();
    std::fs::copy("/bin/false", &executable).unwrap();
    let updated = build(Some("Fix reconnect handling".to_string())).unwrap();
    let updated_archive = updated
        .artifacts_by_target
        .get("linux-x86_64-glibc")
        .unwrap();
    let updated_dir = project.path().join("unpacked-updated");
    BuildExecutor::extract_archive(updated_archive, &updated_dir).unwrap();
    let updated_manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(updated_dir.join("app.json")).unwrap()).unwrap();
    assert_ne!(updated_manifest["version"], manifest["version"]);
    assert_eq!(updated_manifest["description"], "Fix reconnect handling");
    assert_eq!(
        std::fs::read(updated_dir.join("app")).unwrap(),
        std::fs::read(&executable).unwrap()
    );
}

#[test]
fn container_release_sdk_is_detected_only_for_sdk_containers_built_from_source() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("Cargo.lock"),
        "[[package]]\nname = \"tako\"\nversion = \"0.2.1\"\n",
    )
    .unwrap();
    let detect = |config: &TakoToml| container_release_sdk(config, temp.path(), temp.path());

    let dockerfile = TakoToml {
        container: Some("Dockerfile".to_string()),
        ..Default::default()
    };
    let sdk = detect(&dockerfile).expect("SDK container built from source");
    assert_eq!(
        (
            sdk.language.as_str(),
            sdk.name.as_str(),
            sdk.version.as_str()
        ),
        ("rust", "tako", "0.2.1")
    );

    // The local files say nothing about a prebuilt image.
    let image = TakoToml {
        image: Some("ghcr.io/example/app:1".to_string()),
        ..Default::default()
    };
    assert_eq!(detect(&image), None);

    let mut plain = dockerfile.clone();
    plain.container_options.sdk = false;
    assert_eq!(detect(&plain), None);
}

#[test]
fn scoped_build_uses_provisioned_bindings_without_requiring_admin_credentials() {
    let project = TempDir::new().unwrap();
    let config = toml::from_str::<TakoToml>(
        r#"
name="app"
[envs.production]
routes=["*.example.test"]
ssl="cloudflare"
"#,
    )
    .unwrap();
    let _ = project;
    // Neither kind of deploy sends the Cloudflare token: servers supply it
    // from the pinned secret snapshot.
    let bindings = deployment_bindings(&config, "production").unwrap();
    assert_eq!(bindings.ssl.provider, config.get_ssl_provider("production"));
    assert!(bindings.ssl.cloudflare_api_token.is_none());
    assert!(bindings.storages.is_empty());
}

#[test]
fn native_snapshot_hashes_selected_gitignored_inputs_only() {
    let source = TempDir::new().unwrap();
    let app = source.path().join("apps/app");
    std::fs::create_dir_all(app.join("private")).unwrap();
    std::fs::create_dir_all(app.join("public")).unwrap();
    std::fs::write(app.join("public/draft.txt"), "local draft").unwrap();
    std::fs::write(app.join(".gitignore"), "private/\npublic/draft.txt\n").unwrap();
    for name in ["selected.txt", "excluded.txt", "unused.txt", ".env"] {
        std::fs::write(app.join("private").join(name), "original").unwrap();
    }

    let snapshot_hash = || {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().join("inputs");
        crate::build::create_workdir(source.path(), &workspace).unwrap();
        packaging::snapshot_native_runtime_files(
            &app,
            &workspace,
            "apps/app",
            &[
                "private/selected.txt".into(),
                "private/excluded.txt".into(),
                "private/.env".into(),
            ],
            &["private/excluded.txt".into()],
        )
        .unwrap();
        assert!(!workspace.join("apps/app/public/draft.txt").exists());
        let snapshot = workspace.join("apps/app/private");
        assert!(snapshot.join("selected.txt").is_file());
        for name in ["excluded.txt", "unused.txt", ".env"] {
            assert!(!snapshot.join(name).exists());
        }
        BuildExecutor::new(source.path())
            .compute_native_source_hash(&workspace)
            .unwrap()
    };
    let original = snapshot_hash();
    std::fs::write(app.join("private/excluded.txt"), "excluded change").unwrap();
    assert_eq!(snapshot_hash(), original);
    std::fs::write(app.join("private/selected.txt"), "selected change").unwrap();
    assert_ne!(snapshot_hash(), original);
}

#[test]
fn native_compiler_identity_uses_the_installed_bun_version() {
    let project = TempDir::new().unwrap();
    let Ok(version) = std::process::Command::new("bun")
        .arg("--version")
        .current_dir(project.path())
        .output()
    else {
        return;
    };
    assert!(version.status.success());
    let version = std::str::from_utf8(&version.stdout).unwrap().trim();
    let identity = native::compiler_identity(BuildAdapter::Bun, project.path()).unwrap();
    assert_eq!(identity.bun_version.as_deref(), Some(version));
    assert!(identity.fingerprint.starts_with(&format!("Bun {version} ")));
}

#[test]
#[cfg(unix)]
fn native_go_archive_uses_a_real_executable_for_each_target() {
    use crate::commands::deploy::manifest::DeployArchiveManifest;
    use tako_core::native_release::NativeTarget;

    if !std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let project = TempDir::new().unwrap();
    let root = project.path();
    std::fs::write(
        root.join("go.mod"),
        "module native-release-test\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(root.join("main.go"), "package main\nfunc main() {}\n").unwrap();
    std::fs::create_dir(root.join("migrations")).unwrap();
    std::fs::write(root.join("migrations/init.sql"), "SELECT 1;").unwrap();
    std::fs::create_dir_all(root.join("public")).unwrap();
    std::fs::write(root.join("public/draft.txt"), "local draft").unwrap();
    std::fs::write(root.join(".gitignore"), "migrations/\npublic/draft.txt\n").unwrap();
    std::fs::write(root.join("migrations/.env.local"), "secret").unwrap();
    std::fs::write(root.join("migrations/scratch.txt"), "excluded seed").unwrap();
    std::fs::write(root.join(".env"), "secret=must-not-ship").unwrap();
    std::fs::create_dir_all(root.join("dist/client")).unwrap();
    std::fs::write(root.join("dist/client/app.js"), "").unwrap();
    std::fs::write(root.join("dist/client/app.js.map"), "").unwrap();
    std::fs::write(root.join("dist/client/original-only.txt"), "").unwrap();
    let config = TakoToml::parse(
        r#"
start = ["bin/app", "argument with spaces", ""]
release = "bin/app hook"
assets = ["dist/client"]

[build]
include = ["migrations/**"]

[[build_stages]]
cwd = "migrations"
run = "test -f init.sql && test ! -e scratch.txt && printf 'SELECT 2;' > generated.sql && touch scratch.txt"
exclude = ["scratch.txt"]

[[build_stages]]
run = "mkdir -p bin && go build -o bin/app . && cp bin/app bin/mail-worker-$GOARCH"
exclude = ["**/*.map", "public/original-only.txt"]

[workflows.mail]
run = ["bin/unbuilt-default-worker"]

[servers.host-0.workflows.mail]
run = ["bin/mail-worker-amd64", "mail", "literal argument"]
workers = 1

[servers.host-1.workflows.mail]
run = ["bin/mail-worker-arm64", "mail", "literal argument"]
workers = 1
"#,
    )
    .unwrap();
    let targets = [
        (NativeTarget::LinuxX86_64Glibc, "x86_64"),
        (NativeTarget::LinuxAarch64Glibc, "aarch64"),
    ];
    let servers = targets
        .iter()
        .enumerate()
        .map(|(index, (_, arch))| {
            (
                format!("host-{index}"),
                crate::config::ServerTarget {
                    arch: (*arch).into(),
                    libc: "glibc".into(),
                },
            )
        })
        .collect::<Vec<_>>();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let build = |servers: Vec<(String, crate::config::ServerTarget)>| {
        let groups = super::super::task_tree::build_artifact_target_groups(&servers, false);
        runtime.block_on(prepare_build_phase(
            root.into(),
            root.into(),
            root.into(),
            "test-app".into(),
            "production".into(),
            config.clone(),
            "go".into(),
            BuildAdapter::Go,
            servers,
            groups,
            None,
            None,
        ))
    };
    let result = build(servers.clone()).unwrap();

    let mut servers_with_default = servers.clone();
    servers_with_default.push(("host-without-override".into(), servers[0].1.clone()));
    let error = build(servers_with_default).err().unwrap();
    assert!(error.contains("unbuilt-default-worker"), "{error}");

    for (index, (target, _)) in targets.into_iter().enumerate() {
        let unpacked = TempDir::new().unwrap();
        BuildExecutor::extract_archive(
            &result.artifacts_by_target[target.label()],
            unpacked.path(),
        )
        .unwrap();
        let manifest: DeployArchiveManifest =
            serde_json::from_slice(&std::fs::read(unpacked.path().join("app.json")).unwrap())
                .unwrap();
        let native = manifest.native.unwrap();
        assert_eq!(native.target, target);
        assert_eq!(native.http.args, ["argument with spaces", ""]);
        assert_eq!(native.hook.as_ref().unwrap().args, ["hook"]);
        let host = format!("host-{index}");
        let other_host = format!("host-{}", 1 - index);
        let mail = &native.workers_for_server(Some(&host))["mail"];
        let (helper, other_helper) = if target == NativeTarget::LinuxX86_64Glibc {
            ("bin/mail-worker-amd64", "bin/mail-worker-arm64")
        } else {
            ("bin/mail-worker-arm64", "bin/mail-worker-amd64")
        };
        assert_eq!(mail.command.executable, helper);
        assert_eq!(mail.command.args, ["mail", "literal argument"]);
        assert!(native.workers_for_server(Some(&other_host)).is_empty());
        assert!(native.workers.is_empty());
        assert!(!unpacked.path().join(other_helper).exists());
        native.validate(unpacked.path()).unwrap();
        assert!(unpacked.path().join("migrations/init.sql").is_file());
        assert_eq!(
            std::fs::read_to_string(unpacked.path().join("migrations/generated.sql")).unwrap(),
            "SELECT 2;"
        );
        assert!(!unpacked.path().join("migrations/scratch.txt").exists());
        assert!(!unpacked.path().join("migrations/.env.local").exists());
        assert!(!unpacked.path().join("public/generated.sql").exists());
        assert!(!unpacked.path().join("public/draft.txt").exists());
        for asset_root in ["dist/client", "public"] {
            assert!(unpacked.path().join(asset_root).join("app.js").is_file());
            assert!(!unpacked.path().join(asset_root).join("app.js.map").exists());
        }
        assert!(
            unpacked
                .path()
                .join("dist/client/original-only.txt")
                .is_file()
        );
        assert!(!unpacked.path().join("public/original-only.txt").exists());
        assert!(!unpacked.path().join("main.go").exists());
        assert!(!unpacked.path().join("go.mod").exists());
        assert!(!unpacked.path().join(".env").exists());
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            let manifest = server_manifest::load_release_manifest(unpacked.path()).unwrap();
            if NativeTarget::host() == Some(target) {
                manifest.validate_native(unpacked.path()).unwrap();
                assert!(
                    std::process::Command::new(unpacked.path().join("bin/app"))
                        .status()
                        .unwrap()
                        .success()
                );
            } else {
                assert!(
                    manifest
                        .validate_native(unpacked.path())
                        .unwrap_err()
                        .contains("incompatible")
                );
            }
        }
    }
}

#[test]
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[ignore = "requires a Bun standalone compiler, the built JavaScript SDK, and its dependencies"]
fn native_bun_archive_loads_all_roles_with_server_code() {
    use crate::commands::deploy::manifest::DeployArchiveManifest;

    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let sdk = repo.join("sdk/javascript");
    assert!(sdk.join("dist/entrypoints/bun-release.mjs").is_file());
    let project = TempDir::new().unwrap();
    let root = project.path();
    crate::build::create_workdir(&repo.join("e2e/fixtures/javascript/bun"), root).unwrap();
    assert!(
        std::process::Command::new("tar")
            .args(["-C", sdk.to_str().unwrap(), "--transform=s,^,package/,"])
            .arg("-czf")
            .arg(root.join("tako-sdk.tgz"))
            .args(["package.json", "dist"])
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"bun-e2e","private":true,"type":"module","dependencies":{"tako.sh":"file:tako-sdk.tgz"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("src/workflows")).unwrap();
    std::fs::write(
        root.join("src/workflows/mail.ts"),
        r#"import { defineWorkflow } from 'tako.sh';
export default defineWorkflow('mail', { worker: 'mail', handler: async () => 'sent' });"#,
    )
    .unwrap();
    assert!(
        std::process::Command::new("bun")
            .args(["install", "--prefer-offline"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    let mut config =
        TakoToml::parse(&std::fs::read_to_string(root.join("tako.toml")).unwrap()).unwrap();
    config
        .workflows
        .groups
        .entry("mail".into())
        .or_default()
        .run = Some(vec!["bin/app".into(), "mail argument".into()]);
    let target = tako_core::native_release::NativeTarget::host().unwrap();
    let servers = vec![(
        "local".into(),
        crate::config::ServerTarget {
            arch: std::env::consts::ARCH.into(),
            libc: "glibc".into(),
        },
    )];
    let groups = super::super::task_tree::build_artifact_target_groups(&servers, false);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let build = |config| {
        runtime
            .block_on(prepare_build_phase(
                root.into(),
                root.into(),
                root.into(),
                "bun-e2e".into(),
                "production".into(),
                config,
                "bun".into(),
                BuildAdapter::Bun,
                servers.clone(),
                groups.clone(),
                None,
                None,
            ))
            .unwrap()
    };
    let result = build(config.clone());
    let unpacked = TempDir::new().unwrap();
    BuildExecutor::extract_archive(&result.artifacts_by_target[target.label()], unpacked.path())
        .unwrap();
    let manifest = server_manifest::load_release_manifest(unpacked.path()).unwrap();
    manifest.validate_native(unpacked.path()).unwrap();
    let builder_manifest: DeployArchiveManifest =
        serde_json::from_slice(&std::fs::read(unpacked.path().join("app.json")).unwrap()).unwrap();
    let sdk = builder_manifest.sdk.unwrap();
    assert_eq!(sdk.name, "tako.sh");
    assert_eq!(sdk.language, "javascript");
    assert!(!sdk.version.is_empty());
    let release = manifest.native().unwrap();
    let compiler_version = std::process::Command::new("bun")
        .arg("--version")
        .current_dir(root)
        .output()
        .unwrap();
    assert!(compiler_version.status.success());
    assert_eq!(
        release.bun_version.as_deref(),
        Some(
            std::str::from_utf8(&compiler_version.stdout)
                .unwrap()
                .trim()
        )
    );
    let hook = release.hook.as_ref().unwrap();
    let mail = &release.workers["mail"].command;
    assert_eq!(release.http.executable, "bin/app");
    assert_eq!(hook.executable, "bin/app");
    assert_eq!(hook.args, ["argument with spaces"]);
    assert_eq!(mail.executable, "bin/app");
    assert_eq!(mail.args, ["mail argument"]);
    assert!(unpacked.path().join("migrations/input.txt").is_file());
    for build_input in [
        "index.ts",
        "src",
        "node_modules",
        "tako-sdk.tgz",
        "bun.lock",
    ] {
        assert!(!unpacked.path().join(build_input).exists(), "{build_input}");
    }

    config.start = vec!["bin/app".into()];
    config.build.run = Some("mkdir -p bin && cp /bin/true bin/app".into());
    config.workflows.groups.get_mut("mail").unwrap().run = None;
    let custom_http = build(config);
    let unpacked = TempDir::new().unwrap();
    BuildExecutor::extract_archive(
        &custom_http.artifacts_by_target[target.label()],
        unpacked.path(),
    )
    .unwrap();
    let manifest = server_manifest::load_release_manifest(unpacked.path()).unwrap();
    manifest.validate_native(unpacked.path()).unwrap();
    let release = manifest.native().unwrap();
    assert_eq!(release.http.executable, "bin/app");
    assert_eq!(
        std::fs::read(unpacked.path().join("bin/app")).unwrap(),
        std::fs::read("/bin/true").unwrap()
    );
    assert_eq!(release.hook.as_ref().unwrap().executable, "bin/tako-bun");
    assert_eq!(release.workers["mail"].command.executable, "bin/tako-bun");
}
