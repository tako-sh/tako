//! Publish a bounded inventory after durable changes. Only the local server
//! knows what is actually installed. A report never triggers a deployment.
use super::release_images::{MAX_RELEASE_RETENTION_COUNT, release_entries};
use crate::release::{ReleaseManifestMetadata, app_root, directory_modified_unix_secs};
use crate::state_store::{StateStore, StateStoreError};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc, time::Duration};
use tako_core::{ReleaseArtifact, ReleaseInfo, SharedRelease};

// Extract only source IDs and immutable image references. In particular the
// environment, build arguments and the rest of the Compose model stay local.
#[derive(serde::Deserialize, Default)]
struct Source {
    git_commit: Option<String>,
    cache_platform: Option<String>,
    container_image_id: Option<String>,
    container_image: Option<String>,
    compose: Option<tako_core::compose::ComposeConfig>,
}

impl Source {
    fn cache_platform(&self, artifact: Option<&ReleaseArtifact>) -> Option<String> {
        let platform = self.cache_platform.as_deref()?;
        if platform != tako_compose::image_bundle::host_platform().ok()? {
            return None;
        }
        artifact?.local_digests().next()?;
        Some(platform.to_owned())
    }

    fn artifact(&self, root: &Path) -> Option<ReleaseArtifact> {
        let artifact = if let Some(compose) = &self.compose {
            compose.validate().ok()?;
            let file = crate::app_command::safe_subdir(Path::new("app"), &compose.file).ok()?;
            crate::release::validate_managed_directories(root, file.parent()?).ok()?;
            let path = root.join(file);
            let stat = path.symlink_metadata().ok()?;
            if !stat.is_file()
                || stat.len() > tako_compose::image_bundle::transfer::MAX_CONTROL_BYTES
            {
                return None;
            }
            let model: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
            let services = model
                .get("services")?
                .as_object()?
                .iter()
                .filter_map(|(name, service)| {
                    let image = service.get("image")?.as_str()?;
                    let artifact = match image
                        .strip_prefix("tako-bundle/")
                        .and_then(|s| s.strip_suffix(":release"))
                    {
                        Some(id) => ReleaseArtifact::Local {
                            digest: format!("sha256:{id}"),
                        },
                        None => ReleaseArtifact::registry(image)?,
                    };
                    Some((name.clone(), artifact))
                })
                .collect();
            ReleaseArtifact::Compose { services }
        } else if let Some(digest) = &self.container_image_id {
            ReleaseArtifact::Local {
                digest: digest.clone(),
            }
        } else {
            ReleaseArtifact::registry(self.container_image.as_deref()?)?
        };
        artifact.valid().then_some(artifact)
    }
}

impl crate::ServerState {
    pub(crate) fn start_release_publication(&self) {
        let store = Arc::downgrade(&self.state_store);
        let mut changes = self.state_store.release_changes.subscribe();
        let root = self.runtime.data_dir.clone();
        let brokers = self.databases.brokers.clone();
        tokio::spawn(async move {
            while let Some(db) = store.upgrade() {
                let data = root.clone();
                let publisher = brokers.clone();
                // Rebuild from durable state after a crash or a lost notification.
                // A failed scan leaves the previous inventory intact.
                let scan = tokio::task::spawn_blocking(move || -> tako_broker::Result<()> {
                    publisher.publish_releases(inventory(&db, &data)?)
                })
                .await;
                match scan {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "Could not publish release inventory"),
                    Err(error) => tracing::warn!(%error, "Release inventory task failed"),
                }
                if let Ok(Err(_)) =
                    tokio::time::timeout(Duration::from_secs(60), changes.changed()).await
                {
                    return;
                }
            }
        });
    }
}

fn inventory(store: &StateStore, root: &Path) -> Result<tako_broker::Inventory, StateStoreError> {
    let entries = store.committed_archives(|app| {
        let relative = Path::new("apps").join(app).join("archives");
        crate::release::validate_managed_directories(root, &relative)
            .map_err(|_| std::io::Error::other("invalid archive directory"))?;
        release_entries(&app_root(root, app).join("releases"))
    })?;
    let mut local = tako_broker::Inventory::new();
    for entry in entries {
        // A rollback also writes a pending marker. A committed archive
        // remains history while it is being prepared again. Recheck in case
        // this version was pruned and reuploaded since the initial read.
        if !entry.current
            && entry.path.join("pending").try_exists()?
            && store.release_routing(&entry.app, &entry.version)?.is_none()
        {
            continue;
        }
        let manifest = entry.path.join("app.json");
        let info = manifest.symlink_metadata()?;
        if !info.is_file() || info.len() > tako_compose::image_bundle::transfer::MAX_CONTROL_BYTES {
            return Err(StateStoreError::InvalidData(
                "invalid archived manifest".into(),
            ));
        }
        let raw = std::fs::read(manifest)?;
        let mut meta: ReleaseManifestMetadata = serde_json::from_slice(&raw).unwrap_or_default();
        let source: Source = serde_json::from_slice(&raw).unwrap_or_default();
        // Keep free-form manifest fields within the report budget even when
        // JSON escaping expands them. Never copy env, bindings or the manifest.
        for s in [&mut meta.commit_message, &mut meta.description]
            .into_iter()
            .flatten()
        {
            s.truncate(s.floor_char_boundary(768));
        }
        let sdk = meta
            .sdk
            .filter(|sdk| sdk.language.len() + sdk.name.len() + sdk.version.len() <= 256);
        let artifact = source.artifact(&entry.path);
        local.entry(entry.app).or_default().push(SharedRelease {
            cache_platform: source.cache_platform(artifact.as_ref()),
            artifact,
            git_commit: source.git_commit.filter(|s| {
                matches!(s.len(), 40 | 64)
                    && s.bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            }),
            manifest_sha256: hex::encode(Sha256::digest(&raw)),
            secrets_digest: entry.secrets_digest,
            release: ReleaseInfo {
                current: entry.current,
                version: entry.version,
                deployed_at_unix_secs: directory_modified_unix_secs(
                    &entry.path.join("image-release"),
                ),
                commit_message: meta.commit_message,
                description: meta.description,
                git_dirty: meta.git_dirty,
                sdk,
            },
        });
    }
    // Cleanup can race the commit or temporarily retain a protected archive.
    for releases in local.values_mut() {
        releases.sort_by(|a, b| {
            b.release
                .deployed_at_unix_secs
                .cmp(&a.release.deployed_at_unix_secs)
                .then_with(|| b.release.version.cmp(&a.release.version))
        });
        let mut position = 0;
        releases.retain(|r| {
            position += 1;
            position <= MAX_RELEASE_RETENTION_COUNT || r.release.current
        });
        // Keep the current pin first even after rolling back to an older build.
        releases.sort_by_key(|r| !r.release.current);
    }
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::ProjectConfig;
    use std::fs;

    const APP: &str = "shop/production";

    #[test]
    fn network_cache_only_reports_local_bundles_for_the_host() {
        let host = tako_compose::image_bundle::host_platform().unwrap();
        let other = if host == "linux/amd64" {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        let root = tempfile::tempdir().unwrap();
        let mut source = Source {
            container_image_id: Some(format!("sha256:{}", "a".repeat(64))),
            ..Default::default()
        };
        let local = source.artifact(root.path()).unwrap();
        assert!(source.cache_platform(Some(&local)).is_none());
        source.cache_platform = Some(other.into());
        assert!(source.cache_platform(Some(&local)).is_none());
        source.cache_platform = Some(host.into());
        assert_eq!(source.cache_platform(Some(&local)).as_deref(), Some(host));
        assert!(source.cache_platform(None).is_none());
        let registry =
            ReleaseArtifact::registry(&format!("registry.example/db@sha256:{}", "b".repeat(64)))
                .unwrap();
        assert!(source.cache_platform(Some(&registry)).is_none());
        let mut services = std::collections::BTreeMap::from([("db".into(), registry)]);
        assert!(
            source
                .cache_platform(Some(&ReleaseArtifact::Compose {
                    services: services.clone()
                }))
                .is_none()
        );
        services.insert("api".into(), local);
        assert_eq!(
            source
                .cache_platform(Some(&ReleaseArtifact::Compose { services }))
                .as_deref(),
            Some(host)
        );
    }

    #[test]
    fn immutable_sources_only_include_pins_from_the_retained_release() {
        let root = tempfile::tempdir().unwrap();
        let local = format!("sha256:{}", "1".repeat(64));
        let reference = format!("registry.example:5000/shop/web@sha256:{}", "a".repeat(64));
        let source = Source {
            container_image_id: Some(local.clone()),
            ..Default::default()
        };
        assert_eq!(
            source.artifact(root.path()),
            Some(ReleaseArtifact::Local {
                digest: local.clone()
            })
        );
        let source = Source {
            container_image: Some(reference.clone()),
            ..Default::default()
        };
        assert_eq!(
            source.artifact(root.path()),
            Some(ReleaseArtifact::Registry {
                reference: reference.clone()
            })
        );
        for bad in [
            "shop:latest",
            "registry.example/shop@sha256:abc",
            &format!("user:private@{reference}"),
            &format!("https://{reference}"),
            &format!("{reference}?token=x"),
        ] {
            assert!(ReleaseArtifact::registry(bad).is_none());
        }
        fs::create_dir(root.path().join("app")).unwrap();
        fs::write(
            root.path().join("app/compose.yml"),
            serde_json::to_vec(&serde_json::json!({
                "services": {
                    "job": { "image": format!("tako-bundle/{}:release", "1".repeat(64)) },
                    "web": { "image": reference, "environment": {"PRIVATE": "ignored"} },
                    "mutable": { "image": "app:latest" }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let source: Source =
            serde_json::from_value(serde_json::json!({"compose": {"file":"compose.yml"}})).unwrap();
        assert_eq!(
            source.artifact(root.path()),
            Some(ReleaseArtifact::Compose {
                services: [
                    ("job".into(), ReleaseArtifact::Local { digest: local }),
                    ("web".into(), ReleaseArtifact::Registry { reference }),
                ]
                .into()
            })
        );
    }

    #[test]
    fn commit_rotation_restart_rollback_retention_and_deletion() {
        let root = tempfile::tempdir().unwrap();
        let open = || StateStore::open(root.path().join("state.redb"), [0; 32]).unwrap();
        let store = open();
        let mut changes = store.release_changes.subscribe();
        let archives = app_root(root.path(), APP).join("archives");
        for version in ["v1", "v2", "staged"] {
            let dir = archives.join(version);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("image-release"), b"oci").unwrap();
            fs::write(
                dir.join("app.json"),
                br#"{"description":"checkout","env":{"PRIVATE":"never-export-this"}}"#,
            )
            .unwrap();
        }
        let read = |db: &StateStore| inventory(db, root.path()).unwrap();
        let mut cfg = ProjectConfig {
            name: "shop".into(),
            environment: "production".into(),
            version: "v1".into(),
            secrets_digest: Some("a".repeat(64)),
            secrets: [("API_KEY".into(), "fake-canary-value".into())].into(),
            ..Default::default()
        };
        let commit =
            |db: &StateStore, cfg: &ProjectConfig| db.commit_deployment(cfg, &[], None, None);
        assert!(read(&store).is_empty());
        commit(&store, &cfg).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        let original = read(&store);
        assert_eq!(original[APP].len(), 1);
        assert_eq!(original[APP][0].secrets_digest, cfg.secrets_digest);
        assert_eq!(
            original[APP][0].release.description.as_deref(),
            Some("checkout")
        );
        let wire = serde_json::to_string(&original).unwrap();
        for forbidden in [
            "fake-canary-value",
            "API_KEY",
            "never-export-this",
            "PRIVATE",
        ] {
            assert!(!wire.contains(forbidden));
        }
        cfg.version = "v2".into();
        cfg.secrets_digest = Some("b".repeat(64));
        store.fail_app_commits(true);
        assert!(commit(&store, &cfg).is_err());
        assert!(!changes.has_changed().unwrap());
        assert_eq!(read(&store), original);
        store.fail_app_commits(false);
        commit(&store, &cfg).unwrap();
        let v2 = read(&store);
        assert_eq!(v2[APP].len(), 2);
        assert_eq!(v2[APP][0].release.version, "v2");
        assert!(v2[APP][0].release.current);
        assert!(!v2[APP][1].release.current);
        assert_eq!(v2[APP][1].secrets_digest, original[APP][0].secrets_digest);
        cfg.secrets_digest = Some("c".repeat(64));
        cfg.secrets.insert("API_KEY".into(), "rotated".into());
        commit(&store, &cfg).unwrap();
        drop(store);
        let store = open();
        assert_eq!(
            store.load_apps().unwrap()[0].config.secrets_digest,
            cfg.secrets_digest
        );
        assert_eq!(read(&store)[APP][0].secrets_digest, cfg.secrets_digest);
        cfg.version = "v1".into();
        cfg.secrets_digest = None;
        commit(&store, &cfg).unwrap();
        let rolled = read(&store);
        assert_eq!(rolled[APP][0].release.version, "v1");
        assert_eq!(rolled[APP][0].secrets_digest, Some("c".repeat(64)));
        assert_eq!(store.get_secrets(APP).unwrap()["API_KEY"], "rotated");
        fs::write(archives.join("v2/pending"), b"rollback").unwrap();
        assert_eq!(read(&store), rolled);
        fs::remove_dir_all(archives.join("v2")).unwrap();
        assert_eq!(read(&store)[APP].len(), 1);
        store.delete_app("shop", "production").unwrap();
        assert!(read(&store).is_empty());
    }
}
