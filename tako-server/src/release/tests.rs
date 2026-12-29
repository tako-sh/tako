use super::*;
use crate::isolation::fixture::TestDataDir as TempDir;

#[test]
fn app_runtime_data_paths_use_nested_app_and_tako_dirs() {
    let data_dir = Path::new("/opt/tako");
    let paths = app_runtime_data_paths(data_dir, "my-app/production");
    assert_eq!(
        paths.root,
        Path::new("/opt/tako/apps/my-app/production/data")
    );
    assert_eq!(
        paths.app,
        Path::new("/opt/tako/apps/my-app/production/data/app")
    );
    assert_eq!(
        paths.tako,
        Path::new("/opt/tako/apps/my-app/production/data/tako")
    );
}

#[test]
fn ensure_app_runtime_data_dirs_creates_both_directories() {
    let temp = TempDir::new().unwrap();
    let paths = ensure_app_runtime_data_dirs(temp.path(), "my-app/production").unwrap();
    assert!(paths.app.is_dir());
    assert!(paths.tako.is_dir());
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
#[cfg(unix)]
fn ensure_app_runtime_data_dirs_makes_app_data_group_writable() {
    let temp = TempDir::new().unwrap();
    let paths = ensure_app_runtime_data_dirs(temp.path(), "my-app/production").unwrap();

    assert_eq!(
        mode(&paths.root),
        if cfg!(target_os = "linux") {
            0o750
        } else {
            0o710
        }
    );
    assert_eq!(mode(&paths.app), 0o2770);
    assert_eq!(mode(&paths.shared), 0o2770);
    assert_eq!(mode(&paths.tako), 0o700);
}

#[test]
#[cfg(unix)]
fn ensure_app_runtime_data_dirs_preserves_workload_file_modes() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let paths = app_runtime_data_paths(temp.path(), "my-app/production");
    std::fs::create_dir_all(&paths.app).unwrap();
    std::fs::create_dir_all(&paths.tako).unwrap();
    let report = paths.app.join("report.json");
    let draft = paths.app.join("draft.json");
    std::fs::write(&report, "{}").unwrap();
    std::fs::write(&draft, "{}").unwrap();
    std::fs::set_permissions(&report, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o600)).unwrap();

    ensure_app_runtime_data_dirs(temp.path(), "my-app/production").unwrap();

    assert_eq!(mode(&report), 0o644);
    assert_eq!(mode(&draft), 0o600);
}

#[test]
fn inject_app_data_dir_env_sets_tako_data_dir() {
    let mut env = HashMap::new();
    let paths = AppRuntimeDataPaths {
        shared: PathBuf::from("/data/shared-data"),
        root: PathBuf::from("/tmp/app/data"),
        app: PathBuf::from("/tmp/app/data/app"),
        tako: PathBuf::from("/tmp/app/data/tako"),
    };
    inject_app_data_dir_env(&mut env, &paths);
    assert_eq!(
        env.get(TAKO_APP_DATA_DIR_ENV).map(String::as_str),
        Some("/tmp/app/data/app")
    );
}

#[test]
fn apply_release_runtime_to_config_sets_container_launch() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("app.json"),
        r#"{"protocol_version":0,"release_kind":"container","app_name":"my-app","environment":"production","version":"v1","idle_timeout":300,"container_image_id":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","container_options":{"port":3000}}"#,
    )
    .unwrap();

    let mut config = ProjectConfig::default();
    apply_release_runtime_to_config(&mut config, temp.path().to_path_buf()).unwrap();

    assert_eq!(
        config.launch,
        ProjectLaunch::Container {
            image: format!("sha256:{}", "a".repeat(64)),
            port: 3000
        }
    );
}

#[test]
fn release_manifest_metadata_preserves_custom_description_and_source() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("app.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "description": "Fix reconnect handling",
            "commit_message": "feat: live stores",
            "git_dirty": true,
        })
        .to_string(),
    )
    .unwrap();
    let metadata = read_release_manifest_metadata(&path);
    assert_eq!(
        metadata,
        ReleaseManifestMetadata {
            commit_message: Some("feat: live stores".to_string()),
            description: Some("Fix reconnect handling".to_string()),
            git_dirty: Some(true),
            sdk: None,
        }
    );
}

#[test]
fn release_manifest_metadata_reports_the_recorded_sdk() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("app.json");
    let write = |sdk: serde_json::Value| {
        std::fs::write(
            &path,
            serde_json::json!({ "description": "Ship it", "sdk": sdk }).to_string(),
        )
        .unwrap();
    };

    write(serde_json::json!({
        "language": "javascript",
        "name": "tako.sh",
        "version": "1.4.2",
    }));
    assert_eq!(
        read_release_manifest_metadata(&path).sdk,
        Some(tako_core::ReleaseSdk {
            language: "javascript".to_string(),
            name: "tako.sh".to_string(),
            version: "1.4.2".to_string(),
        })
    );

    // The field is informational: an entry this server cannot read is
    // unknown, and the rest of the metadata is still reported.
    for unreadable in [
        serde_json::json!("tako.sh@1.4.2"),
        serde_json::json!({ "name": "tako.sh" }),
        serde_json::Value::Null,
    ] {
        write(unreadable);
        let metadata = read_release_manifest_metadata(&path);
        assert_eq!(metadata.sdk, None);
        assert_eq!(metadata.description.as_deref(), Some("Ship it"));
    }

    assert_eq!(
        read_release_manifest_metadata(&temp.path().join("missing.json")),
        ReleaseManifestMetadata::default()
    );
}

#[test]
fn release_version_rejects_internal_staging_names() {
    for reserved in [
        ".upload-partial",
        ".extract-in-progress",
        ".remove-cleanup",
        ".upload-",
        ".extract-",
        ".remove-",
    ] {
        let error = validate_release_version(reserved).unwrap_err();
        assert!(error.contains("reserved"), "{reserved}: {error}");
    }
    for valid in ["v1", "2026.12.16", "release_1-rc.2", ".hidden-not-prefix"] {
        assert!(validate_release_version(valid).is_ok(), "{valid}");
    }
}

#[test]
fn failed_release_runtime_application_preserves_previous_config() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("app.json"),
        serde_json::json!({
            "protocol_version": tako_core::PROTOCOL_VERSION,
            "release_kind": "compose",
            "app_name": "my-app",
            "environment": "production",
            "version": "v2",
            "idle_timeout": 300,
        })
        .to_string(),
    )
    .unwrap();
    let mut config = ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        command: vec!["/bin/true".into()],
        compose: Some(tako_core::compose::ComposeConfig {
            file: "compose.yaml".into(),
            services: Default::default(),
        }),
        compose_replicas: [("web".to_string(), 3)].into_iter().collect(),
        compose_stopped: ["worker".to_string()].into_iter().collect(),
        health_check_path: "/health".into(),
        health_check_host: "internal".into(),
        startup_timeout: Duration::from_secs(42),
        min_instances: 2,
        max_instances: 5,
        stopped: true,
        ..Default::default()
    };
    let before = (
        config.version.clone(),
        config.launch.clone(),
        config.compose.clone(),
        config.compose_replicas.clone(),
        config.compose_stopped.clone(),
        config.health_check_path.clone(),
        config.health_check_host.clone(),
        config.startup_timeout,
        config.min_instances,
        config.max_instances,
        config.stopped,
    );
    let error =
        apply_release_runtime_to_config(&mut config, temp.path().to_path_buf()).unwrap_err();
    assert!(error.contains("missing compose settings"));
    let after = (
        config.version.clone(),
        config.launch.clone(),
        config.compose.clone(),
        config.compose_replicas.clone(),
        config.compose_stopped.clone(),
        config.health_check_path.clone(),
        config.health_check_host.clone(),
        config.startup_timeout,
        config.min_instances,
        config.max_instances,
        config.stopped,
    );
    assert_eq!(before, after);
    assert!(config.compose_replicas.contains_key("web"));
    assert!(config.compose_stopped.contains("worker"));
}
