//! BuildKit owns Docker fallback storage. Give generated recipes a dedicated
//! worker so its GC policies cannot evict cache records from unrelated builds.
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tako_compose::{docker_command, engine_output};

use super::TakoToml;

const CONFIG: &str = r#"
[worker.oci]
  gc = true
  [[worker.oci.gcpolicy]]
    filters = ["type==source.local", "type==source.git.checkout"]
    keepDuration = "1h"
  [[worker.oci.gcpolicy]]
    filters = ["type==exec.cachemount"]
    keepDuration = "48h"
  [[worker.oci.gcpolicy]]
    all = true
    keepDuration = "336h"
  [[worker.oci.gcpolicy]]
    all = true
    maxUsedSpace = "4GiB"
    reservedSpace = "3GiB"
    minFreeSpace = "1GiB"
"#;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Builder {
    name: String,
    driver: String,
    #[serde(default)]
    current: bool,
    #[serde(default)]
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Node {
    proxy_config: Option<std::collections::HashMap<String, String>>,
}

impl Builder {
    // Neither the native builder nor a separate BuildKit worker inherits
    // registry proxy settings from the selected Docker daemon.
    fn requires_docker(&self) -> bool {
        self.driver != "docker"
            || self.nodes.iter().any(|node| {
                node.proxy_config
                    .as_ref()
                    .is_some_and(|proxy| proxy.values().any(|value| !value.is_empty()))
            })
    }
}

async fn builders() -> Option<Vec<Builder>> {
    let mut list = docker_command();
    list.args(["buildx", "ls", "--format", "{{json .}}"]);
    let output = engine_output(list, Duration::from_secs(15)).await.ok()?;
    serde_json::Deserializer::from_slice(&output)
        .into_iter::<Builder>()
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

fn custom_images(config: &TakoToml) -> bool {
    config.container.is_some()
        || config.build.builder_image.is_some()
        || config.build.runtime_image.is_some()
}

fn explicit_builder() -> Option<String> {
    std::env::var("BUILDX_BUILDER")
        .ok()
        .filter(|s| !s.is_empty())
}

pub(super) async fn prefers_docker(config: &TakoToml) -> bool {
    // Only Docker can resolve local-only FROM images. Honor both
    // BUILDX_BUILDER and a builder selected with `docker buildx use`.
    if custom_images(config) || explicit_builder().is_some() {
        return true;
    }
    builders()
        .await
        .is_some_and(|items| items.iter().any(|b| b.current && b.requires_docker()))
}

pub(super) async fn select(config: &TakoToml) -> Option<String> {
    if let Some(name) = explicit_builder() {
        return Some(name);
    }
    if custom_images(config) {
        return None;
    }
    let all = builders().await?;
    let current = all.iter().find(|b| b.current)?;
    if current.requires_docker() {
        return None;
    }
    let digest = Sha256::new()
        .chain_update(&current.name)
        .chain_update([0])
        .chain_update(
            std::env::var_os("DOCKER_HOST")
                .unwrap_or_default()
                .as_encoded_bytes(),
        )
        .finalize();
    let name = format!("tako-{}", hex::encode(&digest[..12]));
    let exists = |items: &[Builder]| {
        items
            .iter()
            .any(|b| b.name == name && b.driver == "docker-container")
    };
    if !exists(&all) {
        let file = tempfile::Builder::new().suffix(".toml").tempfile().ok()?;
        std::fs::write(file.path(), CONFIG).ok()?;
        let mut create = docker_command();
        create
            .args([
                "buildx",
                "create",
                "--name",
                &name,
                "--driver",
                "docker-container",
                "--buildkitd-config",
            ])
            .arg(file.path());
        // Two first builds can race to register the same worker. Never switch
        // the user's default builder or remove a concurrent build's worker.
        if engine_output(create, Duration::from_secs(30))
            .await
            .is_err()
            && !exists(&builders().await?)
        {
            return None;
        }
    }
    Some(name)
}
