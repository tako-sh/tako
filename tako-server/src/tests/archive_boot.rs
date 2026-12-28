use super::*;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn release_preparation_rpc_fits_on_a_default_worker_stack() {
    let temp = crate::isolation::fixture::TestDataDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let release = temp.path().join("apps/my-app/production/releases/v1");
    std::fs::create_dir_all(&release).unwrap();
    write_release_manifest(&release, "native", "", &["/bin/true"], None, 300);
    let response = tokio::spawn(async move {
        state
            .handle_command(Command::PrepareRelease {
                app: "my-app/production".into(),
                path: release.to_string_lossy().into_owned(),
                secrets_digest: None,
            })
            .await
    })
    .await
    .unwrap();
    assert!(response.is_ok(), "{response:?}");
}

#[tokio::test]
async fn release_upload_lifecycle_extracts_and_finalizes_release() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let archive_path = temp.path().join("image-release");
    write_test_release_images(&archive_path);

    let response = state
        .handle_command(Command::PrepareReleaseUpload {
            app: "my-app/production".to_string(),
            version: "v1".to_string(),
        })
        .await;
    let Response::Ok { data } = response else {
        panic!("expected upload plan");
    };
    let initial_plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(initial_plan.upload_required);
    assert!(initial_plan.preparation_required);

    let stored_plan = state
        .store_uploaded_release_images("my-app/production", "v1", &archive_path)
        .unwrap();
    assert!(stored_plan.upload_required);
    assert!(stored_plan.preparation_required);
    assert!(Path::new(&stored_plan.path).join("app.json").is_file());
    let retained = temp
        .path()
        .join("apps/my-app/production/archives/v1/image-release");
    assert_eq!(
        std::fs::read(retained.with_file_name("app.json")).unwrap(),
        std::fs::read(archive_path.join("app.json")).unwrap()
    );
    #[cfg(unix)]
    assert!(
        std::fs::symlink_metadata(Path::new(&stored_plan.path).join("logs"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    let response = state
        .handle_command(Command::PrepareReleaseUpload {
            app: "my-app/production".to_string(),
            version: "v1".to_string(),
        })
        .await;
    let Response::Ok { data } = response else {
        panic!("expected cached upload plan");
    };
    let cached_plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(!cached_plan.upload_required);
    assert!(cached_plan.preparation_required);

    let response = state
        .handle_command(Command::FinalizeRelease {
            app: "my-app/production".to_string(),
            version: "v1".to_string(),
        })
        .await;
    assert!(matches!(response, Response::Ok { .. }));
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(temp.path().join("apps/my-app/production/current")).unwrap(),
        Path::new(&stored_plan.path)
    );

    let Response::Ok { data } = state
        .prepare_release_upload("my-app/production", "v1")
        .await
    else {
        panic!("expected prepared release reuse");
    };
    let prepared: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(!prepared.upload_required && !prepared.preparation_required);
    assert!(
        state
            .finalize_release("my-app/production", "v1")
            .await
            .is_ok()
    );

    // A running app can create files in its release. Rollback must restore the original upload.
    std::fs::create_dir_all(Path::new(&stored_plan.path).join("scratch/cache")).unwrap();
    std::fs::write(
        Path::new(&stored_plan.path).join("scratch/cache/results"),
        "generated",
    )
    .unwrap();
    let second = state
        .store_uploaded_release_images("my-app/production", "v2", &archive_path)
        .unwrap();
    assert!(
        state
            .finalize_release("my-app/production", "v2")
            .await
            .is_ok()
    );
    assert!(!Path::new(&stored_plan.path).exists());
    assert!(Path::new(&second.path).is_dir());
    assert_eq!(
        std::fs::read(retained.with_file_name("app.json")).unwrap(),
        std::fs::read(archive_path.join("app.json")).unwrap()
    );

    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        ..Default::default()
    });
    let Response::Ok { data } = state.list_releases("my-app/production").await else {
        panic!("expected release history");
    };
    let history: tako_core::ListReleasesResponse = serde_json::from_value(data).unwrap();
    assert_eq!(history.releases.len(), 2);
    assert!(
        history
            .releases
            .iter()
            .any(|r| r.version == "v1" && !r.current)
    );
    assert!(
        history
            .releases
            .iter()
            .any(|r| r.version == "v2" && r.current)
    );

    let Response::Ok { data } = state
        .prepare_release_upload("my-app/production", "v1")
        .await
    else {
        panic!("expected archive reuse");
    };
    let restored: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(!restored.upload_required);
    assert!(restored.preparation_required);
    assert!(Path::new(&restored.path).join("app.json").is_file());
    assert!(!Path::new(&restored.path).join("scratch").exists());
    // A candidate staged between RPCs must survive periodic cleanup.
    state
        .compact_app_releases("my-app/production")
        .await
        .unwrap();
    assert!(Path::new(&restored.path).is_dir());
    assert_eq!(
        std::fs::read(retained.with_file_name("app.json")).unwrap(),
        std::fs::read(archive_path.join("app.json")).unwrap()
    );
}

#[tokio::test]
async fn periodic_cleanup_expires_archives_without_another_deployment() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app_name = "my-app/production";
    let root = temp.path().join("apps").join(app_name);
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let expired = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60),
    );
    for version in [
        "current",
        "archived",
        "abandoned",
        "pending",
        "referenced",
        "fresh",
    ] {
        state
            .store_uploaded_release_images(app_name, version, &upload)
            .unwrap();
        let archive = root.join("archives").join(version);
        if version != "fresh" {
            filetime::set_file_mtime(archive.join("image-release"), expired).unwrap();
        }
        match version {
            "abandoned" => filetime::set_file_mtime(archive.join("pending"), expired).unwrap(),
            "pending" => {}
            _ => std::fs::remove_file(archive.join("pending")).unwrap(),
        }
    }
    std::fs::remove_dir_all(root.join("releases/archived")).unwrap();
    let app = state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "referenced".into(),
        ..Default::default()
    });
    let draining = app.allocate_instance();
    app.config.write().version = "current".into();

    state.compact_inactive_releases(false).await;

    for version in ["archived", "abandoned"] {
        assert!(!root.join("archives").join(version).exists(), "{version}");
        assert!(!root.join("releases").join(version).exists(), "{version}");
    }
    for version in ["current", "pending", "referenced", "fresh"] {
        assert_eq!(
            std::fs::read(root.join("archives").join(version).join("app.json")).unwrap(),
            std::fs::read(upload.join("app.json")).unwrap(),
            "{version}",
        );
        assert_eq!(
            root.join("releases").join(version).is_dir(),
            version != "fresh",
            "{version}",
        );
    }
    assert!(root.join("archives/pending/pending").is_file());
    app.remove_instance(&draining.id);
    state.compact_inactive_releases(false).await;
    assert!(!root.join("archives/referenced").exists());
    assert!(!root.join("releases/referenced").exists());
}

#[tokio::test]
async fn periodic_cleanup_finds_interrupted_first_deployments() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "unregistered/production";
    let root = temp.path().join("apps").join(app);
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let expired = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60),
    );
    for version in ["abandoned", "pending"] {
        state
            .store_uploaded_release_images(app, version, &upload)
            .unwrap();
        let archive = root.join("archives").join(version);
        filetime::set_file_mtime(archive.join("image-release"), expired).unwrap();
    }
    filetime::set_file_mtime(root.join("archives/abandoned/pending"), expired).unwrap();
    let staged = root.join("releases/.extract-in-progress");
    std::fs::create_dir(&staged).unwrap();
    // Discovery must not follow an app symlink outside the managed tree.
    let outside = temp.path().join("outside/production");
    let outside_archive = outside.join("archives/expired/image-release");
    std::fs::create_dir_all(outside_archive.parent().unwrap()).unwrap();
    std::fs::write(&outside_archive, b"outside").unwrap();
    filetime::set_file_mtime(&outside_archive, expired).unwrap();
    std::os::unix::fs::symlink(temp.path().join("outside"), temp.path().join("apps/linked"))
        .unwrap();
    assert!(state.project_manager.list_projects().is_empty());

    let management = state.management_lock.lock().await;
    state.compact_inactive_releases(false).await;
    assert!(root.join("archives/abandoned/pending").is_file());
    drop(management);
    state.compact_inactive_releases(false).await;

    assert!(!root.join("archives/abandoned").exists());
    assert!(!root.join("releases/abandoned").exists());
    assert!(root.join("releases/pending/app.json").is_file());
    assert!(root.join("archives/pending/pending").is_file());
    assert_eq!(
        std::fs::read(root.join("archives/pending/app.json")).unwrap(),
        std::fs::read(upload.join("app.json")).unwrap(),
    );
    assert!(staged.is_dir());
    assert_eq!(std::fs::read(&outside_archive).unwrap(), b"outside");

    // A finalized release stays protected if recovery has not registered its app.
    assert!(state.finalize_release(app, "pending").await.is_ok());
    state.compact_inactive_releases(false).await;
    assert!(root.join("releases/pending/app.json").is_file());
    assert!(root.join("archives/pending/image-release").is_file());
}

#[tokio::test]
async fn interrupted_release_deletion_restores_from_the_unchanged_archive() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let plan = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    assert!(state.finalize_release(app, "v1").await.is_ok());
    let root = temp.path().join("apps").join(app);
    // Simulate a process dying after the atomic rename and partway through deletion.
    let removed = root.join("releases/.remove-interrupted");
    std::fs::create_dir(&removed).unwrap();
    std::fs::rename(&plan.path, removed.join("tree")).unwrap();
    std::fs::remove_file(removed.join("tree/app.json")).unwrap();
    let private_inputs = root.join("compose/old-preparation");
    std::fs::create_dir_all(&private_inputs).unwrap();
    for path in [root.join("compose"), private_inputs.clone()] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(
        private_inputs.join("release.json"),
        serde_json::to_vec(&plan.path).unwrap(),
    )
    .unwrap();
    let Response::Ok { data } = state.prepare_release_upload(app, "v1").await else {
        panic!("expected archived release restoration");
    };
    let restored: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(!restored.upload_required && restored.preparation_required);
    assert!(Path::new(&restored.path).join("app.json").is_file());
    assert_eq!(
        std::fs::read(private_inputs.join("release.json")).unwrap(),
        serde_json::to_vec(&plan.path).unwrap(),
    );
    assert_eq!(
        std::fs::read(root.join("archives/v1/app.json")).unwrap(),
        std::fs::read(upload.join("app.json")).unwrap(),
    );
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        ..Default::default()
    });
    state.compact_app_releases(app).await.unwrap();
    assert!(!removed.exists());
    assert!(Path::new(&restored.path).join("app.json").is_file());
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn standby_recovery_and_compaction_preserve_the_primarys_releases() {
    let temp = crate::isolation::fixture::TestDataDir::new().unwrap();
    let certs = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let primary = ServerState::new(
        temp.path().into(),
        certs.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let root = temp.path().join("apps").join(app);
    for version in ["v1", "v2"] {
        let release = root.join("releases").join(version);
        std::fs::create_dir_all(&release).unwrap();
        write_release_manifest(&release, "native", "", &["/bin/true"], None, 300);
        retain_test_release(&release);
    }
    assert!(primary.finalize_release(app, "v1").await.is_ok());
    // Recreate the second release after v1's initial compaction.
    let release = root.join("releases/v2");
    std::fs::create_dir_all(&release).unwrap();
    write_release_manifest(&release, "native", "", &["/bin/true"], None, 300);
    std::fs::write(root.join("archives/v2/pending"), []).unwrap();
    let config = ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        path: release,
        stopped: true,
        ..Default::default()
    };
    primary
        .state_store
        .upsert_app(&config, &["my-app.localhost".into()])
        .unwrap();
    primary.project_manager.register_project(config);
    let mut runtime = ServerRuntimeConfig::for_defaults(temp.path().into());
    runtime.standby = true;
    let standby = ServerState::new_with_runtime(
        temp.path().into(),
        certs,
        None,
        empty_challenge_tokens(),
        runtime,
    )
    .unwrap();
    standby.restore_from_state_store().await.unwrap();
    assert!(standby.project_manager.get_project(app).is_some());
    standby.compact_app_releases(app).await.unwrap();
    primary.compact_app_releases(app).await.unwrap();
    assert!(root.join("releases/v1/app.json").is_file());
    assert_eq!(
        std::fs::read_link(root.join("current")).unwrap(),
        root.join("releases/v1")
    );
    assert!(root.join("archives/v2/pending").is_file());
    drop(standby);
    assert!(primary.finalize_release(app, "v2").await.is_ok());
    assert!(!root.join("releases/v1").exists());
}

#[test]
fn release_finalization_and_compaction_use_the_blocking_pool() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let temp = TempDir::new().unwrap();
        let state = ServerState::new(
            temp.path().into(),
            Arc::new(CertManager::new(CertManagerConfig {
                cert_dir: temp.path().join("certs"),
                ..Default::default()
            })),
            None,
            empty_challenge_tokens(),
        )
        .unwrap();
        let app = "my-app/production";
        let upload = temp.path().join("upload");
        write_test_release_images(&upload);
        state
            .store_uploaded_release_images(app, "v2", &upload)
            .unwrap();
        state.project_manager.register_project(ProjectConfig {
            name: "my-app".into(),
            environment: "production".into(),
            version: "v2".into(),
            ..Default::default()
        });
        let old = temp.path().join("apps").join(app).join("releases/v1");
        for periodic in [false, true] {
            std::fs::create_dir_all(old.join("scratch")).unwrap();
            let (release_worker, wait) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || wait.recv().unwrap());
            let cleanup = async {
                if periodic {
                    state.compact_app_releases(app).await.map(|_| ())
                } else {
                    state.finalize_release_inner(app, "v2").await
                }
            };
            tokio::pin!(cleanup);
            let queued = tokio::time::timeout(Duration::from_millis(20), &mut cleanup)
                .await
                .is_err();
            let still_present = old.is_dir();
            release_worker.send(()).unwrap();
            blocker.await.unwrap();
            assert!(
                queued && still_present,
                "recursive deletion must wait for the blocking pool"
            );
            cleanup.await.unwrap();
            assert!(!old.exists());
        }
    });
}

#[tokio::test]
async fn directory_only_releases_are_not_history_or_rollback_targets() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let release = crate::release::app_release_root(temp.path(), app, "old");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::write(
        release.join("app.json"),
        serde_json::json!({"protocol_version": tako_core::PROTOCOL_VERSION, "idle_timeout": 300})
            .to_string(),
    )
    .unwrap();
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "current".into(),
        ..Default::default()
    });
    let Response::Ok { data } = state.list_releases(app).await else {
        panic!("expected release list");
    };
    let history: tako_core::ListReleasesResponse = serde_json::from_value(data).unwrap();
    assert!(history.releases.is_empty());
    let Response::Ok { data } = state.prepare_release_upload(app, "old").await else {
        panic!("expected upload plan");
    };
    let plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(plan.upload_required && plan.preparation_required);
    let response = state.rollback_app(app, "old").await;
    assert!(
        response
            .error_message()
            .unwrap()
            .contains("retained image release")
    );
    assert!(release.is_dir());
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    assert!(
        state
            .store_uploaded_release_images(app, "old", &upload)
            .is_err()
    );
    state.compact_app_releases(app).await.unwrap();
    assert!(!release.exists());
}

#[tokio::test]
async fn failed_rollback_preserves_existing_working_files_and_preparation_state() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let old = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    assert!(state.finalize_release(app, "v1").await.is_ok());
    let working_file = Path::new(&old.path).join("scratch/results");
    std::fs::create_dir_all(working_file.parent().unwrap()).unwrap();
    std::fs::write(&working_file, "created before rollback").unwrap();
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        ..Default::default()
    });
    let pending = temp
        .path()
        .join("apps/my-app/production/archives/v1/pending");
    for was_pending in [false, true] {
        if was_pending {
            std::fs::write(&pending, []).unwrap();
        }
        // Route validation fails after restoration, before preparation or activation.
        let Response::Error { message, .. } = state.rollback_app(app, "v1").await else {
            panic!("rollback without routes must fail");
        };
        assert!(message.contains("no routes"), "{message}");
        assert_eq!(
            std::fs::read_to_string(&working_file).unwrap(),
            "created before rollback"
        );
        assert_eq!(pending.exists(), was_pending);
    }
}

#[tokio::test]
async fn release_finalization_succeeds_when_compaction_fails_and_cleanup_retries() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let root = temp.path().join("apps/my-app/production");
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let old = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    assert!(state.finalize_release(app, "v1").await.is_ok());
    let current = state
        .store_uploaded_release_images(app, "v2", &upload)
        .unwrap();
    // Retained releases keep their prepared inputs. An abandoned tree has
    // no archive and must retire its inputs before its version disappears.
    let abandoned = root.join("releases/abandoned");
    std::fs::create_dir(&abandoned).unwrap();
    std::fs::write(abandoned.join("app.json"), b"unarchived").unwrap();
    std::fs::write(root.join("compose"), "not a directory").unwrap();
    assert!(state.finalize_release(app, "v2").await.is_ok());
    assert_eq!(
        std::fs::read_link(root.join("current")).unwrap(),
        Path::new(&current.path)
    );
    assert!(!root.join("archives/v2/pending").exists());
    assert!(abandoned.join("app.json").is_file());
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        ..Default::default()
    });
    std::fs::remove_file(root.join("compose")).unwrap();
    {
        let _operator = state.management_lock.lock().await;
        tokio::time::timeout(Duration::from_millis(100), state.compact_app_releases(app))
            .await
            .unwrap()
            .unwrap();
        assert!(abandoned.is_dir(), "housekeeping must yield to operators");
    }
    state.compact_app_releases(app).await.unwrap();
    assert!(!abandoned.exists());
    assert!(!Path::new(&old.path).exists());
    assert!(root.join("archives/v1/image-release").is_file());
}

#[tokio::test]
async fn release_finalization_succeeds_when_pending_cleanup_fails_and_retries() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let root = temp.path().join("apps").join(app);
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let release = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    let pending = root.join("archives/v1/pending");
    std::fs::remove_file(&pending).unwrap();
    std::fs::create_dir(&pending).unwrap();
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        ..Default::default()
    });
    state.compact_app_releases(app).await.unwrap();
    assert!(
        pending.is_dir(),
        "an unfinalized candidate must stay pending"
    );
    assert!(state.finalize_release(app, "v1").await.is_ok());
    assert_eq!(
        std::fs::read_link(root.join("current")).unwrap(),
        Path::new(&release.path)
    );
    assert!(pending.is_dir());
    std::fs::remove_dir(&pending).unwrap();
    std::fs::write(&pending, []).unwrap();
    state.compact_app_releases(app).await.unwrap();
    assert!(!pending.exists());
    assert!(Path::new(&release.path).is_dir());
}

#[test]
fn archive_restoration_queues_on_the_blocking_pool_for_upload_and_rollback() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let temp = TempDir::new().unwrap();
        let state = ServerState::new(
            temp.path().to_path_buf(),
            Arc::new(CertManager::new(CertManagerConfig {
                cert_dir: temp.path().join("certs"),
                ..Default::default()
            })),
            None,
            empty_challenge_tokens(),
        )
        .unwrap();
        let app = "my-app/production";
        let upload = temp.path().join("upload");
        write_test_release_images(&upload);
        let old = state
            .store_uploaded_release_images(app, "v1", &upload)
            .unwrap();
        state.project_manager.register_project(ProjectConfig {
            name: "my-app".into(),
            environment: "production".into(),
            version: "v2".into(),
            ..Default::default()
        });
        for rollback in [false, true] {
            std::fs::remove_dir_all(&old.path).unwrap();
            let (release_worker, wait) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || wait.recv().unwrap());
            let restore = async {
                if rollback {
                    state.rollback_app(app, "v1").await
                } else {
                    state.prepare_release_upload(app, "v1").await
                }
            };
            tokio::pin!(restore);
            let queued = tokio::time::timeout(Duration::from_millis(20), &mut restore)
                .await
                .is_err();
            let still_absent = !Path::new(&old.path).exists();
            release_worker.send(()).unwrap();
            blocker.await.unwrap();
            assert!(
                queued && still_absent,
                "extraction must wait for the blocking pool while Tokio remains responsive"
            );
            let response = restore.await;
            assert_eq!(response.is_ok(), !rollback);
        }
    });
}

#[tokio::test]
async fn release_compaction_bounds_slow_runtime_inspection_for_waiting_operators() {
    const CHILD: &str = "TAKO_TEST_SLOW_COMPACTION_RUNTIME";
    let temp = TempDir::new().unwrap();
    if std::env::var_os(CHILD).is_none() {
        // Isolate the fake control socket from parallel tests.
        let output = StdCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::archive_boot::release_compaction_bounds_slow_runtime_inspection_for_waiting_operators", "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR",temp.path())
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::compose_runtime::runtime_fixture::delayed_inventory(Duration::from_secs(30)).await;
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let release = crate::release::app_release_root(temp.path(), app, "v1");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::write(release.join("compose.yaml"), "services: {}\n").unwrap();
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        path: release,
        compose: Some(tako_core::compose::ComposeConfig {
            file: "compose.yaml".into(),
            services: Default::default(),
        }),
        env_vars: HashMap::from([(
            crate::release::TAKO_APP_DATA_DIR_ENV.into(),
            temp.path()
                .join("apps/my-app/production/data/app")
                .to_string_lossy()
                .into_owned(),
        )]),
        ..Default::default()
    });
    let waiting_operator = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _guard = tokio::time::timeout(Duration::from_secs(2), state.management_lock.lock())
            .await
            .expect("housekeeping must release the mutation lock promptly");
    };
    let (cleanup, ()) = tokio::join!(state.compact_app_releases(app), waiting_operator);
    assert!(cleanup.unwrap_err().contains("inspection timed out"));
}

#[tokio::test]
async fn corrupt_archived_rollback_preserves_current_release_and_original_archive() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let source = temp.path().join("upload");
    write_test_release_images(&source);
    let old = state
        .store_uploaded_release_images("my-app/production", "v1", &source)
        .unwrap();
    assert!(
        state
            .finalize_release("my-app/production", "v1")
            .await
            .is_ok()
    );
    let current = state
        .store_uploaded_release_images("my-app/production", "v2", &source)
        .unwrap();
    assert!(
        state
            .finalize_release("my-app/production", "v2")
            .await
            .is_ok()
    );
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        ..Default::default()
    });
    let archive = temp
        .path()
        .join("apps/my-app/production/archives/v1/image-release");
    std::fs::write(&archive, b"broken archive").unwrap();
    let response = state.rollback_app("my-app/production", "v1").await;
    assert!(!response.is_ok(), "{response:?}");
    assert_eq!(
        state
            .project_manager
            .get_project("my-app/production")
            .unwrap()
            .version(),
        "v2"
    );
    assert!(Path::new(&current.path).is_dir());
    assert!(!Path::new(&old.path).exists());
    assert_eq!(std::fs::read(&archive).unwrap(), b"broken archive");
    assert!(!archive.parent().unwrap().join("pending").exists());
    assert_eq!(
        std::fs::read_dir(temp.path().join("apps/my-app/production/releases"))
            .unwrap()
            .count(),
        1
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn archived_rollback_invalid_image_keeps_current_release_and_history() {
    let temp = crate::isolation::fixture::TestDataDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app_id = "my-app/production";
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    write_release_manifest(&source, "native", "", &["/bin/true"], None, 300);
    mutate_release_manifest(&source, |manifest| {
        manifest["container_image_id"] = serde_json::json!("invalid")
    });
    let upload = source;
    let old = state
        .store_uploaded_release_images(app_id, "v1", &upload)
        .unwrap();
    assert!(state.finalize_release(app_id, "v1").await.is_ok());
    let current = state
        .store_uploaded_release_images(app_id, "v2", &upload)
        .unwrap();
    assert!(state.finalize_release(app_id, "v2").await.is_ok());
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        ..Default::default()
    });
    state
        .routes
        .write()
        .set_app_routes(app_id.into(), vec!["my-app.localhost".into()]);
    let Response::Error { message, .. } = state.rollback_app(app_id, "v1").await else {
        panic!("rollback must fail when the image id is invalid");
    };
    assert!(message.to_lowercase().contains("image"), "{message}");
    assert_eq!(
        state.project_manager.get_project(app_id).unwrap().version(),
        "v2"
    );
    assert!(Path::new(&current.path).is_dir());
    assert!(!Path::new(&old.path).exists());
    let retained = temp
        .path()
        .join("apps/my-app/production/archives/v1/image-release");
    assert_eq!(
        std::fs::read(retained.with_file_name("app.json")).unwrap(),
        std::fs::read(upload.join("app.json")).unwrap()
    );
}

#[test]
fn install_rustls_crypto_provider_is_idempotent() {
    install_rustls_crypto_provider();
    assert!(rustls::crypto::CryptoProvider::get_default().is_some());

    install_rustls_crypto_provider();
    assert!(rustls::crypto::CryptoProvider::get_default().is_some());
}

#[test]
fn should_signal_parent_on_ready_defaults_to_false() {
    let _guard = signal_parent_env_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    unsafe {
        std::env::remove_var(SIGNAL_PARENT_ON_READY_ENV);
    }
    assert!(!should_signal_parent_on_ready());
}

#[test]
fn should_signal_parent_on_ready_reads_env_toggle() {
    let _guard = signal_parent_env_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    unsafe {
        std::env::set_var(SIGNAL_PARENT_ON_READY_ENV, "1");
    }
    assert!(should_signal_parent_on_ready());

    unsafe {
        std::env::set_var(SIGNAL_PARENT_ON_READY_ENV, "0");
    }
    assert!(!should_signal_parent_on_ready());

    unsafe {
        std::env::remove_var(SIGNAL_PARENT_ON_READY_ENV);
    }
}

#[test]
fn validate_deploy_routes_rejects_empty_routes() {
    let err = validate_deploy_routes(&[]).unwrap_err();
    assert!(err.contains("at least one route"));
}

#[test]
fn validate_deploy_routes_rejects_empty_route_entry() {
    let err = validate_deploy_routes(&["".to_string()]).unwrap_err();
    assert!(err.contains("non-empty"));
}

#[test]
fn validate_deploy_routes_rejects_path_escaping_hosts() {
    let err = validate_deploy_routes(&["..".to_string()]).unwrap_err();
    assert!(err.contains("invalid route host"));
    let err = validate_deploy_routes(&["../evil.example.com".to_string()]).unwrap_err();
    assert!(err.contains("invalid route host"));
}

#[test]
fn validate_app_name_accepts_app_env_identifier() {
    assert!(validate_app_name("my-app/staging").is_ok());
    assert!(validate_app_name("broker").is_err());
    assert!(validate_app_name("broker/production").is_err());
    assert!(validate_app_name("broker-api/broker").is_ok());
}

#[test]
fn read_server_config_from_json() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        r#"{"server_name":"prod","trusted_proxy":{"proxy_protocol":true,"trusted_cidrs":["127.0.0.1/32"],"client_ip_headers":["cf-connecting-ip"]}}"#,
    )
    .unwrap();
    let config = read_server_config(dir.path());
    assert_eq!(config.server_name.as_deref(), Some("prod"));
    let trusted_proxy = config.trusted_proxy.unwrap();
    assert!(trusted_proxy.proxy_protocol);
    assert_eq!(trusted_proxy.trusted_cidrs, vec!["127.0.0.1/32"]);
    assert_eq!(trusted_proxy.client_ip_headers, vec!["cf-connecting-ip"]);
}

#[test]
fn read_server_config_returns_defaults_when_missing() {
    let dir = TempDir::new().unwrap();
    let config = read_server_config(dir.path());
    assert!(config.server_name.is_none());
}

#[test]
fn server_name_command_distinguishes_missing_flag_read_and_write() {
    let parse = |args: &[&str]| {
        Args::try_parse_from(["tako-server"].into_iter().chain(args.iter().copied()))
            .unwrap()
            .server_name
    };
    assert_eq!(parse(&[]), None);
    assert_eq!(parse(&["--server-name"]), Some(None));
    assert_eq!(parse(&["--server-name", "prod"]), Some(Some("prod".into())));
    assert_eq!(parse(&["--server-name=-prod"]), Some(Some("-prod".into())));
}

#[test]
fn server_name_updates_only_the_requested_setting() {
    use crate::boot::server_name;
    let dir = crate::isolation::fixture::private_tempdir();
    let path = dir.path().join("config.json");
    assert_eq!(server_name(dir.path(), None).unwrap(), "");
    assert!(!path.exists());

    let mut expected = serde_json::json!({
        "server_name": "original",
        "trusted_proxy": {"proxy_protocol": true, "future_option": 42},
        "custom": [true, null]
    });
    std::fs::write(&path, expected.to_string()).unwrap();
    assert_eq!(server_name(dir.path(), None).unwrap(), "original");
    let name = r#"-a "server" \ name"#;
    server_name(dir.path(), Some(name)).unwrap();
    assert_eq!(server_name(dir.path(), None).unwrap(), name);
    assert_eq!(
        read_server_config(dir.path()).server_name.as_deref(),
        Some(name)
    );
    expected["server_name"] = name.into();
    let actual: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn server_name_refuses_malformed_oversized_and_unsafe_config() {
    use crate::boot::server_name;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = crate::isolation::fixture::private_tempdir();
    let path = dir.path().join("config.json");
    let reject = || {
        assert!(server_name(dir.path(), None).is_err());
        assert!(server_name(dir.path(), Some("new")).is_err());
    };
    for contents in [
        "invalid".into(),
        "[]".into(),
        format!("{{}}{}", " ".repeat(1024 * 1024)),
    ] {
        fs::write(&path, &contents).unwrap();
        reject();
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
    }
    fs::write(&path, "{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    reject();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let target = dir.path().join("target");
    fs::hard_link(&path, &target).unwrap();
    reject();
    fs::remove_file(&path).unwrap();
    symlink(&target, &path).unwrap();
    reject();
    assert!(path.is_symlink());
    assert_eq!(fs::read_to_string(target).unwrap(), "{}");
}

#[tokio::test]
async fn installs_once_per_activation_and_keeps_current_on_failed_rollback() {
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Isolate the control socket from parallel tests. Talk to the real client
    // and inspect the command, mounts, and environment at the RPC boundary.
    const CHILD: &str = "TAKO_TEST_INSTALL_RUNTIME";
    if std::env::var_os(CHILD).is_none() {
        let dir = TempDir::new().unwrap();
        let status = StdCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::archive_boot::installs_once_per_activation_and_keeps_current_on_failed_rollback", "--nocapture"])
            .env(CHILD, "1").env("XDG_RUNTIME_DIR", dir.path()).status().unwrap();
        assert!(status.success());
        return;
    }
    let temp = crate::isolation::fixture::TestDataDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_owned(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let release = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    let root = Path::new(&release.path);
    let manifest = crate::app_command::load_release_manifest(root).unwrap();
    let image = crate::container_runtime::release_image(&manifest).unwrap();
    let cache = tako_oci::install_scope(
        &crate::release::app_runtime_data_paths(temp.path(), app)
            .app
            .to_string_lossy(),
    );
    let dir = tako_oci::run_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let listener = tokio::net::UnixListener::bind(dir.join("control.sock")).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let jobs = count.clone();
    let runtime = tokio::spawn(async move {
        let mut active = String::new();
        while let Ok((mut io, _)) = listener.accept().await {
            let mut bytes = vec![0; io.read_u32().await.unwrap() as usize];
            io.read_exact(&mut bytes).await.unwrap();
            let req: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let value = if req == "CheckRuntimeWithTcp" {
                json!("tako-run")
            } else if req.get("Image").is_some() {
                json!({"Config":{"Labels":{"sh.tako.install":r#"["npm","ci","--omit=dev"]"#}}})
            } else if let Some(create) = req.get("Create") {
                assert_eq!(create["job"], true);
                assert_eq!(create["installation"], json!({"Install": {"cache": cache}}));
                assert_eq!(create["health"]["disabled"], true);
                for field in ["mounts", "networks", "ports", "secrets"] {
                    assert_eq!(create[field], json!([]), "installer has {field}");
                }
                assert_eq!(create["program"]["entrypoint"], json!(["npm"]));
                assert_eq!(create["program"]["command"], json!(["ci", "--omit=dev"]));
                assert_eq!(
                    create["env"],
                    json!(tako_core::container::INSTALL_CACHE_ENV)
                );
                json!(format!("{:064x}", jobs.fetch_add(1, Ordering::SeqCst) + 1))
            } else if let Some(query) = req.get("HasInstall") {
                assert_eq!(query["scope"], cache);
                json!(query["key"] == active)
            } else if req.get("Wait").is_some() {
                json!(0)
            } else if let Some(key) = req.get("CommitInstall") {
                active = key.as_str().unwrap().to_owned();
                json!(null)
            } else {
                json!(null)
            };
            let reply = if req.get("Start").is_some() && jobs.load(Ordering::SeqCst) == 3 {
                json!({"Err":"installer failed"})
            } else {
                json!({"Ok":value})
            }
            .to_string();
            io.write_u32(reply.len() as u32).await.unwrap();
            io.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let secrets = HashMap::from([("TOKEN".into(), "private".into())]);
    let prepare = || state.prepare_release(app, &release.path, secrets.clone());
    let result = prepare().await;
    assert!(result.is_ok(), "{result:?}");
    let start =
        || crate::container_runtime::ensure_release_image(temp.path(), app, "v1", &image, None);
    let key = start().await.unwrap().unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // A lost record is repaired once, even when multiple replicas wake up.
    std::fs::remove_file(root.join(crate::container_runtime::install::MARKER)).unwrap();
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        install_key: Some(key.clone()),
        ..Default::default()
    });
    let Response::Ok { data } = state.prepare_release_upload(app, "v1").await else {
        panic!("expected a redeploy plan");
    };
    let plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(!plan.upload_required && plan.preparation_required);
    let (a, b) = tokio::join!(start(), start());
    let repaired = a.unwrap().unwrap();
    assert_ne!(repaired, key);
    assert_eq!(b.unwrap().unwrap(), repaired);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        ..Default::default()
    });
    state
        .routes
        .write()
        .set_app_routes(app.into(), vec!["my-app.localhost".into()]);
    let response = state.rollback_app(app, "v1").await;
    assert!(
        response
            .error_message()
            .unwrap()
            .contains("installer failed"),
        "{response:?}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert_eq!(
        state.project_manager.get_project(app).unwrap().version(),
        "v2"
    );
    assert_eq!(
        crate::container_runtime::install::read_key(root)
            .unwrap()
            .unwrap(),
        repaired
    );
    // Other servers may still be installing. Only the matching activation
    // can use this preparation, and cancellation keeps v2 serving.
    use tako_core::RollbackPhase;
    let stage = |phase| {
        state.handle_command(Command::StageRollback {
            app: app.into(),
            version: "v1".into(),
            phase,
        })
    };
    let response = stage(RollbackPhase::Prepare).await;
    let Response::Ok { data } = response else {
        panic!("unexpected rollback preparation response: {response:?}");
    };
    let prepared = data["token"].as_str().unwrap().to_owned();
    assert_eq!(prepared.len(), 32);
    assert_eq!(count.load(Ordering::SeqCst), 4);
    assert_eq!(
        state.project_manager.get_project(app).unwrap().version(),
        "v2"
    );
    assert!(
        !stage(RollbackPhase::Activate {
            token: "x".repeat(32)
        })
        .await
        .is_ok()
    );
    assert!(
        stage(RollbackPhase::Cancel {
            token: prepared.clone()
        })
        .await
        .is_ok()
    );
    assert!(
        !stage(RollbackPhase::Activate { token: prepared })
            .await
            .is_ok()
    );
    assert_eq!(count.load(Ordering::SeqCst), 4);
    assert_eq!(
        state.project_manager.get_project(app).unwrap().version(),
        "v2"
    );

    // A cancelled installation cannot replace the committed generation
    // when its original layer is lost. Repairs have their own record.
    let cancelled = crate::container_runtime::install::read_key(root)
        .unwrap()
        .unwrap();
    let repair = || {
        crate::container_runtime::ensure_release_image(temp.path(), app, "v1", &image, Some(&key))
    };
    let restored = repair().await.unwrap().unwrap();
    assert_ne!(restored, cancelled);
    assert_eq!(repair().await.unwrap().unwrap(), restored);
    assert_eq!(count.load(Ordering::SeqCst), 5);
    assert_eq!(
        crate::container_runtime::install::read_key(root)
            .unwrap()
            .unwrap(),
        cancelled
    );

    // A member can already be on the target version after a partial
    // rollout. Even without an install, each attempt has its own token.
    let record = root.join("app.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    metadata["install"] = json!([]);
    std::fs::write(&record, metadata.to_string()).unwrap();
    std::fs::remove_file(root.join(crate::container_runtime::install::MARKER)).unwrap();
    let Response::Ok { data } = state.prepare_release_upload(app, "v1").await else {
        panic!("expected a plan for the inactive release");
    };
    let plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(!plan.upload_required && plan.preparation_required);
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        ..Default::default()
    });
    assert!(state.finalize_release(app, "v1").await.is_ok());
    let attempt = || async {
        let Response::Ok { data } = stage(RollbackPhase::Prepare).await else {
            panic!("expected a prepared rollback");
        };
        data["token"].as_str().unwrap().to_owned()
    };
    let first = attempt().await;
    let second = attempt().await;
    assert_ne!(first, second);
    state.compact_app_releases(app).await.unwrap();
    assert!(!stage(RollbackPhase::Cancel { token: first }).await.is_ok());
    assert!(stage(RollbackPhase::Cancel { token: second }).await.is_ok());
    assert_eq!(count.load(Ordering::SeqCst), 5);
    runtime.abort();
}

#[tokio::test]
async fn cleanup_release_protects_persisted_active_release_without_registered_app() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let plan = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    assert!(state.finalize_release(app, "v1").await.is_ok());
    state
        .state_store
        .upsert_app(
            &ProjectConfig {
                name: "my-app".into(),
                environment: "production".into(),
                version: "v1".into(),
                ..Default::default()
            },
            &["my-app.localhost".into()],
        )
        .unwrap();

    let response = state.cleanup_release(app, "v1").await;
    let Response::Error { message, .. } = response else {
        panic!("durable active release must not be removable");
    };
    assert!(
        message.contains("Cannot remove the active release"),
        "{message}"
    );
    assert!(Path::new(&plan.path).is_dir());
    let archive = temp.path().join("apps/my-app/production/archives/v1");
    assert!(archive.join("image-release").is_file());

    // With no durable owner or current link, the same cleanup succeeds.
    state
        .state_store
        .delete_app("my-app", "production")
        .unwrap();
    let app_root = temp.path().join("apps/my-app/production");
    std::fs::remove_file(app_root.join("current")).unwrap();
    let response = state.cleanup_release(app, "v1").await;
    assert!(matches!(response, Response::Ok { .. }), "{response:?}");
    assert!(!Path::new(&plan.path).exists());
}

#[tokio::test]
async fn compaction_preserves_persisted_active_release_without_app_or_current_link() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let plan = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    let root = temp.path().join("apps/my-app/production");
    std::fs::remove_file(root.join("archives/v1/pending")).unwrap();
    match std::fs::remove_file(root.join("current")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove current: {error}"),
    }
    let expired = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60),
    );
    filetime::set_file_mtime(root.join("archives/v1/image-release"), expired).unwrap();
    filetime::set_file_mtime(&plan.path, expired).unwrap();
    state
        .state_store
        .upsert_app(
            &ProjectConfig {
                name: "my-app".into(),
                environment: "production".into(),
                version: "v1".into(),
                ..Default::default()
            },
            &["my-app.localhost".into()],
        )
        .unwrap();

    state.compact_app_releases(app).await.unwrap();
    assert!(Path::new(&plan.path).is_dir());
    assert!(root.join("archives/v1/image-release").is_file());
}

#[tokio::test]
async fn restoring_release_keeps_rollback_phase_token_marker() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let upload = temp.path().join("upload");
    write_test_release_images(&upload);
    let plan = state
        .store_uploaded_release_images(app, "v1", &upload)
        .unwrap();
    let root = temp.path().join("apps/my-app/production");
    let pending = root.join("archives/v1/pending");
    let token = r#"["rollback-token","install-key"]"#;
    std::fs::write(&pending, token).unwrap();
    std::fs::remove_dir_all(&plan.path).unwrap();

    let (restored, _) = state.restore_release_images(app, "v1").await.unwrap();
    assert_eq!(restored, Path::new(&plan.path));
    assert!(restored.join("app.json").is_file());
    assert_eq!(std::fs::read_to_string(&pending).unwrap(), token);
}

#[test]
fn validate_deploy_routes_uses_shared_route_syntax() {
    assert!(validate_deploy_routes(&["example.com/api*".into()]).is_ok());
    assert!(validate_deploy_routes(&["example.com/api/*".into()]).is_ok());
    for invalid in [
        "api*.example.com",
        "*.foo*.example.com",
        "example.com/api/*/more",
        "example.com/api**",
    ] {
        let error = validate_deploy_routes(&[invalid.into()]).unwrap_err();
        assert!(error.contains("invalid route"), "{invalid}: {error}");
    }
}

#[tokio::test]
async fn uploading_a_pruned_version_does_not_inherit_a_previous_commit() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app = "my-app/production";
    let mut config = ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "old".into(),
        secrets_digest: Some("a".repeat(64)),
        ..Default::default()
    };
    state
        .state_store
        .upsert_app(&config, &["retired.example".into()])
        .unwrap();
    config.version = "live".into();
    state.state_store.upsert_app(&config, &[]).unwrap();
    state.project_manager.register_project(config);
    let upload = temp.path().join("image-release");
    write_test_release_images(&upload);
    assert!(
        state
            .store_uploaded_release_images(app, "live", &upload)
            .is_err()
    );
    assert!(
        state
            .state_store
            .release_routing(app, "live")
            .unwrap()
            .is_some()
    );
    state
        .store_uploaded_release_images(app, "old", &upload)
        .unwrap();
    assert!(
        state
            .state_store
            .release_routing(app, "old")
            .unwrap()
            .is_none()
    );
    let Response::Ok { data } = state.list_releases(app).await else {
        panic!("expected local history");
    };
    let history: tako_core::ListReleasesResponse = serde_json::from_value(data).unwrap();
    assert!(history.releases.is_empty());
}
