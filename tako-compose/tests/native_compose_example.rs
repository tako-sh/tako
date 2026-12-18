use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde_json::Value;

#[tokio::test]
#[ignore = "requires registry access, TAKO_NATIVE_BUILDER=1 and a writable TAKO_BUILDER_STORE"]
async fn packages_bun_redis_example_with_native_compose() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("examples/compose/bun-redis");
    let config = tako_compose::load_config(&root, "compose.yaml").unwrap();
    let staging = tempfile::tempdir().unwrap();
    let platform = if cfg!(target_arch = "aarch64") {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    tako_compose::package_compose_images(
        &root,
        &root,
        &config,
        platform,
        &BTreeMap::new(),
        staging.path(),
    )
    .await
    .unwrap();
    let model: Value =
        serde_json::from_slice(&fs::read(staging.path().join("app/compose.yaml")).unwrap())
            .unwrap();
    assert!(
        model["services"]["web"]["image"]
            .as_str()
            .unwrap()
            .starts_with("tako-bundle/")
    );
    assert_eq!(
        model["services"]["redis"]["image"],
        "docker.io/library/redis:7-alpine@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe"
    );
    assert!(model["services"]["web"].get("build").is_none());
    assert_eq!(
        fs::read_dir(staging.path().join("images")).unwrap().count(),
        1
    );
}
