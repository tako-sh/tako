use super::*;
use std::fs;
use tako_compose::image_bundle::{stage_archive, transfer};
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn signed_upload_restores_layers_from_only_the_current_app_and_environment() {
    let (dir, state) = state();
    let stage = TempDir::new().unwrap();
    let source = stage.path().join("docker.tar");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return,
    };
    let layer = vec![42; 1024 * 1024];
    let diff = format!("sha256:{}", hex::encode(Sha256::digest(&layer)));
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": arch, "os": "linux", "rootfs": {"diff_ids": [diff]}
    }))
    .unwrap();
    let manifest = br#"[{"Config":"config.json","Layers":["base.tar"]}]"#;
    let mut builder = tar::Builder::new(fs::File::create(&source).unwrap());
    for (name, data) in [
        ("manifest.json", manifest.as_slice()),
        ("config.json", config.as_slice()),
        ("base.tar", layer.as_slice()),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, name, data).unwrap();
    }
    builder.finish().unwrap();
    let id = stage_archive(&source, &format!("linux/{arch}"), stage.path()).unwrap();
    let app = "demo/production";
    let file = format!("images/{}.tar", id.strip_prefix("sha256:").unwrap());
    let active = dir.path().join("apps/demo/production/archives/v1");
    fs::create_dir_all(active.join("images")).unwrap();
    fs::copy(stage.path().join(&file), active.join(&file)).unwrap();
    state.app_manager.register_app(crate::instances::AppConfig {
        name: "demo".into(),
        environment: "production".into(),
        version: "v1".into(),
        ..Default::default()
    });
    let mut cached = None;
    for scope in ["other/production", "demo/staging", app] {
        let tako_core::Response::Ok { data } = state.prepare_release_upload(scope, "v2").await
        else {
            panic!("expected an upload plan");
        };
        let plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
        if scope == app {
            assert!(plan.cached_layers.contains_key(&diff));
            cached = Some(plan.cached_layers);
        } else {
            assert!(plan.cached_layers.is_empty());
        }
    }
    fs::write(
        stage.path().join("app.json"),
        serde_json::json!({
            "protocol_version": 0, "release_kind":"container", "app_name":"demo",
            "environment":"production", "version":"v2", "idle_timeout":300, "container_image_id":id
        })
        .to_string(),
    )
    .unwrap();
    let cached = cached.unwrap();
    let mut upload = transfer::prepare_with_cache(stage.path(), app, "v2", &cached).unwrap();
    assert_eq!(upload.expanded_size - upload.size, cached[&diff]);
    let digest = upload.sha256().unwrap();
    let descriptor = tako_core::release_images_upload_auth_body(
        app,
        "v2",
        upload.size,
        upload.expanded_size,
        &digest,
    );
    let signed = signed(ManagementAction::ReleaseImages {
        scope: Some(app.parse().unwrap()),
        sha256: hex::encode(Sha256::digest(&descriptor)),
    });
    let mut bytes = upload.header;
    for image in upload.images {
        image.into_reader().read_to_end(&mut bytes).await.unwrap();
    }
    let grant = authorized(&signed, scoped());
    let mut req = request("/v0/management/release-images", &signed, bytes);
    for (key, value) in [
        ("content-type", tako_core::RELEASE_IMAGES_MEDIA_TYPE),
        ("x-tako-app", app),
        ("x-tako-version", "v2"),
        ("x-tako-images-size", &upload.size.to_string()),
        (
            "x-tako-images-expanded-size",
            &upload.expanded_size.to_string(),
        ),
        ("x-tako-images-sha256", &digest),
    ] {
        req.headers_mut().insert(key, value.parse().unwrap());
    }
    let response = handle_using(req, state, |_| async { Ok(grant) }).await;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    assert_eq!(
        fs::read(active.join(&file)).unwrap(),
        fs::read(
            dir.path()
                .join("apps/demo/production/archives/v2")
                .join(file)
        )
        .unwrap()
    );
}
