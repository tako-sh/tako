use super::*;
use std::collections::BTreeMap;
use std::fs;

use std::path::{Path, PathBuf};
use tako_compose::image_bundle::{retained, stage_archive, transfer};
use tokio::io::AsyncReadExt;

const APP: &str = "demo/production";
type Inventory = BTreeMap<String, u64>;

struct Image {
    stage: TempDir,
    id: String,
    diff: String,
}

impl Image {
    fn new(byte: u8, tag: &str) -> Self {
        let stage = TempDir::new().unwrap();
        let source = stage.path().join("docker.tar");
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            arch => panic!("unsupported image architecture {arch}"),
        };
        let layer = vec![byte; 1024 * 1024];
        let diff = format!("sha256:{}", hex::encode(Sha256::digest(&layer)));
        let config = serde_json::to_vec(&serde_json::json!({
            "architecture": arch, "os": "linux", "rootfs": {"diff_ids": [diff]},
            "config": {"Labels": {"version": tag}}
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
        Self { stage, id, diff }
    }

    async fn assert_reconstructs(&self, archive: &Path) {
        let store = crate::network_storage::archive_store(archive)
            .await
            .unwrap();
        let output = retained::reconstruct(archive, &self.id, &store)
            .await
            .unwrap();
        let bundle = format!("images/{}.tar", self.id.strip_prefix("sha256:").unwrap());
        assert_eq!(
            fs::read(output.path()).unwrap(),
            fs::read(self.stage.path().join(bundle)).unwrap()
        );
    }

    async fn upload(
        &self,
        state: &Arc<ServerState>,
        app: &str,
        version: &str,
        cache: &Inventory,
    ) -> HttpResponse {
        let (name, env) = app.split_once('/').unwrap();
        fs::write(
            self.stage.path().join("app.json"),
            serde_json::json!({
                "protocol_version": tako_core::PROTOCOL_VERSION, "release_kind":"container",
                "app_name":name, "environment":env, "version":version,
                "idle_timeout":300, "container_image_id":self.id
            })
            .to_string(),
        )
        .unwrap();
        let mut upload =
            transfer::prepare_with_cache(self.stage.path(), app, version, cache).unwrap();
        assert_eq!(
            upload.expanded_size - upload.size,
            cache.get(&self.diff).copied().unwrap_or(0)
        );
        let digest = upload.sha256().unwrap();
        let descriptor = tako_core::release_images_upload_auth_body(
            app,
            version,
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
        let grant = authorized(&signed, permission(app));
        let mut req = request("/v0/management/release-images", &signed, bytes);
        for (key, value) in [
            ("content-type", tako_core::RELEASE_IMAGES_MEDIA_TYPE),
            ("x-tako-app", app),
            ("x-tako-version", version),
            ("x-tako-images-size", &upload.size.to_string()),
            (
                "x-tako-images-expanded-size",
                &upload.expanded_size.to_string(),
            ),
            ("x-tako-images-sha256", &digest),
        ] {
            req.headers_mut().insert(key, value.parse().unwrap());
        }
        handle_using(req, state.clone(), |_| async { Ok(grant) }).await
    }

    async fn publish(
        &self,
        state: &Arc<ServerState>,
        app: &str,
        version: &str,
        cache: &Inventory,
    ) -> PathBuf {
        let response = self.upload(state, app, version, cache).await;
        assert_eq!(response.status(), StatusCode::OK, "{response:?}");
        let archive = state
            .runtime_config()
            .data_dir
            .join("apps")
            .join(app)
            .join("archives")
            .join(version);
        // Complete publication without launching OCI runtime in a transport test.
        fs::remove_file(archive.join("pending")).unwrap();
        self.assert_reconstructs(&archive).await;
        archive
    }
}

fn permission(app: &str) -> Permissions {
    Permissions::Deploy([app.parse().unwrap()].into_iter().collect())
}

async fn inventory(state: &Arc<ServerState>, app: &str) -> Inventory {
    let body = serde_json::to_vec(&Command::PrepareReleaseUpload {
        app: app.into(),
        version: "v3".into(),
    })
    .unwrap();
    let signed = rpc(&body, Some(app));
    let grant = authorized(&signed, permission(app));
    let response = handle_using(
        request("/v0/management/rpc", &signed, body),
        state.clone(),
        |_| async { Ok(grant) },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let tako_core::Response::Ok { data } = serde_json::from_slice(&bytes).unwrap() else {
        panic!("expected upload plan");
    };
    let plan: tako_core::ReleaseUploadPlan = serde_json::from_value(data).unwrap();
    assert!(plan.upload_required);
    plan.cached_layers
}

#[tokio::test]
async fn signed_upload_reuses_older_releases_only_within_the_same_app_and_environment() {
    let (dir, state) = state();
    let old = Image::new(42, "old");
    let active = Image::new(43, "active");
    let next = Image::new(42, "next");
    old.publish(&state, APP, "v1", &Inventory::new()).await;
    active.publish(&state, APP, "v2", &Inventory::new()).await;
    state
        .project_manager
        .register_project(crate::instances::ProjectConfig {
            name: "demo".into(),
            environment: "production".into(),
            version: "v2".into(),
            ..Default::default()
        });
    let cached = inventory(&state, APP).await;
    assert!(cached.contains_key(&old.diff));
    assert!(cached.contains_key(&active.diff));
    assert_ne!(next.id, old.id);
    for scope in ["other/production", "demo/staging"] {
        assert!(inventory(&state, scope).await.is_empty());
        // Even a client that guesses another deployment's layer and compressed
        // size must send its own bytes before gaining access to the layer.
        let response = next.upload(&state, scope, "v3", &cached).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
        let message = response.into_body().collect().await.unwrap().to_bytes();
        assert!(
            std::str::from_utf8(&message)
                .unwrap()
                .contains("Image layer cache miss")
        );
        assert!(
            !dir.path()
                .join("apps")
                .join(scope)
                .join("archives/v3")
                .exists()
        );
    }
    next.publish(&state, APP, "v3", &cached).await;
}

#[tokio::test]
async fn disk_pressure_prunes_local_indexes_without_deleting_shared_bucket_objects() {
    let (dir, state) = state();
    let store = dir.path().join("test-bucket/blobs/sha256/0");
    let shared = Image::new(17, "shared");
    let unique = Image::new(18, "unique");
    let other = "other/staging";
    let now = std::time::SystemTime::now();
    let mut archives = Vec::new();
    for (app, image, age) in [(APP, &shared, 60), (other, &unique, 120)] {
        let old = image.publish(&state, app, "v1", &Inventory::new()).await;
        fs::File::open(old.join("image-release"))
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(age))
            .unwrap();
        archives.push(old);
        for version in ["v2", "v3", "v4"] {
            shared
                .publish(&state, app, version, &Inventory::new())
                .await;
        }
    }
    let count = store.read_dir().unwrap().count();
    assert!(!dir.path().join("image-store").exists());
    state.compact_inactive_releases(false).await;
    assert!(count > 0);
    assert!(archives.iter().all(|archive| archive.exists()));

    state.compact_inactive_releases(true).await;
    assert!(!archives[1].exists());
    assert_eq!(store.read_dir().unwrap().count(), count);
    shared.assert_reconstructs(&archives[0]).await;

    state.compact_inactive_releases(true).await;
    assert!(!archives[0].exists());
    state.compact_inactive_releases(true).await;
    // Server pruning never does synchronous bucket deletion. The independent
    // collector can retire v1's unique layer and metadata, but all six shared
    // archives must remain cold-readable.
    let guard = state.image_publication.read().await;
    assert!(
        crate::network_storage::collect_images(&state)
            .await
            .is_err()
    );
    drop(guard);
    assert_eq!(
        crate::network_storage::collect_images(&state)
            .await
            .unwrap(),
        2
    );
    assert_eq!(store.read_dir().unwrap().count(), count - 2);
    for archive in archives {
        for version in ["v2", "v3", "v4"] {
            shared
                .assert_reconstructs(&archive.with_file_name(version))
                .await;
        }
    }
}

#[tokio::test]
async fn remote_collection_keeps_pending_and_fails_closed_on_corrupt_indexes() {
    let (dir, state) = state();
    // Mirror startup::claim_node. Neither upload nor GC may contend for it.
    let ownership = fs::File::open(dir.path()).unwrap();
    ownership.try_lock().unwrap();
    let shared = Image::new(13, "pending");
    let archive = shared.publish(&state, APP, "v1", &Inventory::new()).await;
    fs::write(archive.join("pending"), []).unwrap();
    assert_eq!(
        crate::network_storage::collect_images(&state)
            .await
            .unwrap(),
        0
    );
    shared.assert_reconstructs(&archive).await;
    let index = fs::read_dir(archive.join("images"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("index.json");
    fs::remove_file(index).unwrap();
    assert!(
        crate::network_storage::collect_images(&state)
            .await
            .is_err()
    );
    assert_eq!(
        dir.path()
            .join("test-bucket/blobs/sha256/0")
            .read_dir()
            .unwrap()
            .count(),
        2
    );
}
