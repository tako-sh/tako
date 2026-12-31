mod runtime_gc;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};
use tako_compose::image_bundle::{retained, transfer};

use crate::release::{
    app_release_root, app_root, current_release_version, validate_app_name,
    validate_release_version,
};
use crate::socket::Response;

const OLD_RELEASE_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub(super) const MAX_RELEASE_RETENTION_COUNT: usize = tako_core::RELEASE_HISTORY_LIMIT;
const MIN_RELEASES_UNDER_PRESSURE: usize = 3;

pub(crate) fn release_disk_pressure(disk: Option<tako_core::DiskStats>, previous: bool) -> bool {
    // Use blocks available to the server user, excluding filesystem reserves.
    let threshold = if previous { 20 } else { 15 };
    disk.is_some_and(|disk| {
        u128::from(disk.available_bytes) * 100 < u128::from(disk.total_bytes) * threshold
    })
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Candidate {
    modified: SystemTime,
    path: PathBuf,
}

#[derive(Default)]
struct Pruning {
    changed: bool,
    oldest: Option<Candidate>,
}

struct ReleasePaths {
    app_root: PathBuf,
    release_path: PathBuf,
    releases_root: PathBuf,
    archive_root: PathBuf,
    shared_logs: PathBuf,
}

impl crate::ServerState {
    #[cfg(target_os = "linux")]
    pub(crate) async fn retained_image_archives(&self, app: &str) -> Vec<PathBuf> {
        let active = self
            .project_manager
            .get_project(app)
            .map(|current| current.version());
        let data_dir = self.runtime.data_dir.clone();
        let app = app.to_owned();
        tokio::task::spawn_blocking(move || {
            retained_image_archives(&data_dir, &app, active.as_deref())
        })
        .await
        .unwrap_or_default()
    }

    pub(crate) async fn prepare_release_upload(&self, app: &str, version: &str) -> Response {
        let paths = match self.release_paths(app, version) {
            Ok(paths) => paths,
            Err(error) => return Response::error(error),
        };
        let current = self.project_manager.get_project(app);
        let active = current.as_ref().map(|app| app.version());
        let already_active = match self.is_release_active(app, version) {
            Ok(active) => active,
            Err(error) => return Response::error(error),
        };
        // An inactive version may still be draining. It must finish
        // preparation before any target runs the hook or switches traffic.
        let reinstall =
            current.is_some_and(|app| !already_active || app.config.read().install_key.is_some());
        let data_dir = self.runtime.data_dir.clone();
        let app = app.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let mut plan = prepare_release_upload_inner(paths, already_active)?;
            plan.preparation_required |= reinstall;
            if plan.upload_required {
                let roots = retained_image_archives(&data_dir, &app, active.as_deref());
                plan.cached_layers =
                    transfer::cached_layers_for_releases(&roots).unwrap_or_default();
            }
            Ok(plan)
        })
        .await
        .unwrap_or_else(|error| Err(format!("release restoration worker failed: {error}")));
        match result {
            Ok(plan) => Response::ok(plan),
            Err(error) => Response::error(error),
        }
    }

    pub(crate) async fn cleanup_release(&self, app: &str, version: &str) -> Response {
        let lock = self.get_deploy_lock(app).await;
        let _guard = lock.lock().await;
        match self.is_release_active(app, version) {
            Ok(true) => return Response::error("Cannot remove the active release"),
            Ok(false) => {}
            Err(error) => return Response::error(error),
        }
        let protected = match self.release_references(app).await {
            Ok(paths) => paths,
            Err(error) => return Response::error(error),
        };
        match self.release_paths(app, version) {
            Ok(paths) => {
                if protected
                    .iter()
                    .any(|used| used.starts_with(&paths.release_path))
                {
                    return Response::error(
                        "Cannot remove release files referenced by running instances, workers, or Compose containers",
                    );
                }
                // A failed redeploy must not destroy an earlier successful release.
                let historical = match self.state_store.release_routing(app, version) {
                    Ok(value) => value.is_some(),
                    Err(error) => {
                        return Response::error(format!("Failed to read release history: {error}"));
                    }
                };
                let release_path = paths.release_path.clone();
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    if historical {
                        remove_expanded_release(&release_path)
                    } else {
                        remove_release(&release_path)
                    }
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
                {
                    return Response::error(format!(
                        "Failed to remove release {}: {error}",
                        paths.release_path.display()
                    ));
                }
                if !historical && paths.archive_root.exists() {
                    if let Err(error) =
                        tokio::task::spawn_blocking(move || remove_directory(&paths.archive_root))
                            .await
                            .unwrap_or_else(|error| Err(error.to_string()))
                    {
                        return Response::error(format!(
                            "Failed to remove release archive: {error}"
                        ));
                    }
                    self.request_image_gc();
                } else {
                    let _ = std::fs::remove_file(paths.archive_root.join("pending"));
                }
                Response::ok(serde_json::json!({ "status": "removed" }))
            }
            Err(error) => Response::error(error),
        }
    }

    pub(crate) async fn finalize_release(&self, app: &str, version: &str) -> Response {
        match self.finalize_release_inner(app, version).await {
            Ok(()) => Response::ok(serde_json::json!({ "status": "finalized" })),
            Err(error) => Response::error(error),
        }
    }

    pub(crate) async fn check_deploy_space(&self, min_free_bytes: u64) -> Response {
        let binding = match crate::network_storage::resolve(&self.runtime.data_dir).await {
            Ok(binding) => binding,
            Err(error) => return Response::error(error),
        };
        if let Err(error) = tako_storage::check_network(&binding).await {
            return Response::error(error);
        }
        match available_bytes(&self.runtime_config().data_dir) {
            Ok(available) if available >= min_free_bytes => Response::ok(serde_json::json!({
                "available_bytes": available
            })),
            Ok(available) => Response::error(format!(
                "Insufficient disk space under {}. Required: at least {} bytes. Available: {} bytes.",
                self.runtime_config().data_dir.display(),
                min_free_bytes,
                available
            )),
            Err(error) => Response::error(format!("Failed to check free disk space: {error}")),
        }
    }

    pub(crate) fn store_uploaded_release_images(
        &self,
        app: &str,
        version: &str,
        upload: &Path,
    ) -> Result<tako_core::ReleaseUploadPlan, String> {
        let paths = self.release_paths(app, version)?;
        std::fs::create_dir_all(&paths.releases_root)
            .map_err(|e| format!("create releases dir {}: {e}", paths.releases_root.display()))?;
        std::fs::create_dir_all(&paths.shared_logs).map_err(|e| {
            format!(
                "create shared logs dir {}: {e}",
                paths.shared_logs.display()
            )
        })?;

        if paths.archive_root.is_dir() {
            let active = self.is_release_active(app, version)?;
            let (_, preparation_required) = restore_release_images(&paths, active)?;
            return Ok(release_upload_plan(
                &paths.release_path,
                false,
                preparation_required,
            ));
        }
        if paths.release_path.exists() {
            return Err(format!(
                "Release {} exists without a retained archive",
                paths.release_path.display()
            ));
        }

        if self
            .state_store
            .release_routing(app, version)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            if self.is_release_active(app, version)? {
                return Err("Cannot replace the active release's missing archive".into());
            }
            self.state_store
                .forget_pruned_release(app, version)
                .map_err(|e| e.to_string())?;
        }

        // Only the authenticated receiver constructs this tree. Publish the
        // private links and control metadata together after verification.
        let archives_root = paths.archive_root.parent().ok_or("Invalid archive path")?;
        let archives = retained::private_dir(archives_root)?;
        let staged = tempfile::Builder::new()
            .prefix(".upload-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(archives_root)
            .map_err(|e| e.to_string())?;
        copy_release_metadata(upload, staged.path())
            .map_err(|e| format!("retain release metadata: {e}"))?;
        if !staged.path().join("app.json").is_file() {
            return Err("Missing release manifest".into());
        }
        std::fs::write(staged.path().join("image-release"), b"oci").map_err(|e| e.to_string())?;
        std::fs::write(staged.path().join("pending"), []).map_err(|e| e.to_string())?;
        // Sync only the small control files here. retain() handles image blobs
        // and indexes separately and can be a no-op for prebuilt images.
        sync_release_metadata(staged.path()).map_err(|e| format!("sync release metadata: {e}"))?;
        let store = self.runtime.data_dir.join("image-store");
        if let Err(error) = retained::retain(upload, staged.path(), &store).and_then(|()| {
            // A first deploy can create the whole apps/project/env/archives
            // path. Persist its parents before publishing the new entry.
            for dir in paths
                .app_root
                .ancestors()
                .take_while(|p| p.starts_with(&self.runtime.data_dir))
            {
                std::fs::File::open(dir)
                    .and_then(|d| d.sync_all())
                    .map_err(|e| format!("sync {}: {e}", dir.display()))?;
            }
            std::fs::rename(staged.path(), &paths.archive_root)
                .map_err(|e| format!("publish release images: {e}"))?;
            archives
                .sync_all()
                .map_err(|e| format!("sync release archive: {e}"))
        }) {
            drop(staged);
            self.request_image_gc();
            return Err(error);
        }
        restore_release_images(&paths, false)?;
        Ok(release_upload_plan(&paths.release_path, true, true))
    }

    pub(crate) async fn restore_release_images(
        &self,
        app: &str,
        version: &str,
    ) -> Result<(PathBuf, bool), String> {
        let paths = self.release_paths(app, version)?;
        let active = self.is_release_active(app, version)?;
        tokio::task::spawn_blocking(move || restore_release_images(&paths, active))
            .await
            .map_err(|error| format!("release restoration worker failed: {error}"))?
    }

    pub(super) async fn discard_restored_release(
        &self,
        app: &str,
        version: &str,
        release_preexisted: bool,
        pending_preexisted: bool,
    ) -> Result<(), String> {
        let paths = self.release_paths(app, version)?;
        if !paths.archive_root.join("image-release").is_file() {
            return Ok(());
        }
        if !release_preexisted {
            let protected = self.release_references(app).await?;
            if !protected
                .iter()
                .any(|used| used.starts_with(&paths.release_path))
            {
                let release_path = paths.release_path.clone();
                tokio::task::spawn_blocking(move || remove_expanded_release(&release_path))
                    .await
                    .map_err(|error| error.to_string())??;
            }
        }
        if !pending_preexisted && paths.archive_root.join("pending").exists() {
            std::fs::remove_file(paths.archive_root.join("pending")).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(crate) async fn finalize_release_inner(
        &self,
        app: &str,
        version: &str,
    ) -> Result<(), String> {
        let lock = self.get_deploy_lock(app).await;
        let _guard = lock.lock().await;
        if let Some(current) = self.project_manager.get_project(app)
            && current.version() != version
        {
            return Err("Cannot finalize a release that is not active".into());
        }
        self.finalize_release_locked(app, version).await
    }

    pub(crate) async fn finalize_release_locked(
        &self,
        app: &str,
        version: &str,
    ) -> Result<(), String> {
        let paths = self.release_paths(app, version)?;
        if !paths.release_path.is_dir() {
            return Err(format!(
                "Release {} does not exist",
                paths.release_path.display()
            ));
        }
        if !paths.archive_root.join("image-release").is_file() {
            return Err("Cannot finalize a release without a retained archive".into());
        }

        let current_link = paths.app_root.join("current");
        let temp_link = paths
            .app_root
            .join(format!(".current-{}", nanoid::nanoid!(8)));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&paths.release_path, &temp_link)
            .map_err(|e| format!("create current symlink {}: {e}", temp_link.display()))?;
        #[cfg(not(unix))]
        return Err("release finalization requires Unix symlinks".to_string());

        std::fs::rename(&temp_link, &current_link)
            .map_err(|e| format!("update current symlink {}: {e}", current_link.display()))?;
        if let Err(error) = clear_pending_marker(&paths.archive_root) {
            tracing::warn!(app, %error, "Could not clear release preparation marker; periodic cleanup will retry");
        }
        let cleanup = async {
            let Some(lease) = self.release_cleanup_lease().await? else {
                return Ok(());
            };
            let protected = self.release_references(app).await?;
            let gc = self.image_gc_pending.clone();
            let changes = self.state_store.release_changes.clone();
            tokio::task::spawn_blocking(move || {
                let _lease = lease;
                if prune_old_releases(&paths.releases_root, Some(&paths.release_path), &protected)
                    .changed
                {
                    gc.store(true, Ordering::Release);
                    changes.send_replace(());
                }
                compact_releases(&paths.releases_root, Some(&paths.release_path), &protected)
            })
            .await
            .map_err(|error| error.to_string())?
        }
        .await;
        if let Err(error) = cleanup {
            tracing::warn!(app, %error, "Could not compact inactive releases; periodic cleanup will retry");
        }
        Ok(())
    }

    pub(super) fn request_image_gc(&self) {
        self.image_gc_pending.store(true, Ordering::Release);
    }

    pub(crate) async fn compact_inactive_releases(&self, disk_pressure: bool) {
        let data_dir = self.runtime.data_dir.clone();
        let apps = tokio::task::spawn_blocking(move || {
            let mut apps = Vec::new();
            for app in release_directories(&data_dir.join("apps")) {
                for environment in release_directories(&app) {
                    let name = format!(
                        "{}/{}",
                        app.file_name().unwrap_or_default().to_string_lossy(),
                        environment
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    );
                    if validate_app_name(&name).is_ok() {
                        apps.push(name);
                    }
                }
            }
            apps
        })
        .await;
        let apps = match apps {
            Ok(apps) => apps,
            Err(error) => {
                tracing::warn!(%error, "Could not discover release directories");
                return;
            }
        };
        let mut oldest = None;
        for app in apps {
            match self.compact_app_releases(&app).await {
                Ok(Some(candidate)) if disk_pressure => {
                    if oldest
                        .as_ref()
                        .is_none_or(|(current, _)| candidate < *current)
                    {
                        oldest = Some((candidate, app));
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%app, %error, "Could not clean up inactive release files")
                }
            }
        }
        // Reclaim ordinary deletions first. Limit pressure pruning to one
        // release per sweep so shared layers and runtime images are collected
        // before we measure free space and give up another rollback target.
        if let Some((candidate, app)) = oldest
            && !self.image_gc_pending.load(Ordering::Acquire)
            && let Err(error) = self.maintain_app_releases(&app, Some(candidate)).await
        {
            tracing::warn!(%app, %error, "Could not prune release under disk pressure");
        }
        // Recover abandoned preparations after restarts too. A concurrent
        // release deletion sets the flag for another blob collection pass.
        if self.image_gc_pending.swap(false, Ordering::AcqRel) {
            let data_dir = self.runtime.data_dir.clone();
            if !matches!(
                tokio::task::spawn_blocking(move || collect_image_store(&data_dir)).await,
                Ok(true)
            ) {
                self.request_image_gc();
            }
        }
        if let Err(error) = self.collect_runtime_images().await {
            tracing::warn!(%error, "Could not collect prepared images; will retry");
        }
    }

    async fn collect_runtime_images(&self) -> Result<(), String> {
        let Some(_lease) = self.release_cleanup_lease().await? else {
            return Ok(());
        };
        let Ok(_management) = self.management_lock.try_lock() else {
            return Ok(());
        };
        // A prepared release spans several management requests. Keep pending
        // archives too, including committed aliases awaiting activation.
        // Keep the management and drain guards through the daemon's sweep.
        let data = self.runtime.data_dir.clone();
        let collection = crate::container_runtime::install::COLLECTION.lock().await;
        let mut pins = tokio::task::spawn_blocking(move || runtime_gc::pins(&data))
            .await
            .map_err(|error| error.to_string())??;
        // A pending activation can replace a version's marker before the
        // committed generation has been superseded (including scale to zero).
        for app in self.state_store.load_apps().map_err(|e| e.to_string())? {
            let config = app.config;
            if let Some(key) = &config.install_key {
                use crate::container_runtime::install;
                let root = app_release_root(
                    &self.runtime.data_dir,
                    &config.deployment_id(),
                    &config.version,
                );
                let repair = install::repair_marker(&root, key)?;
                pins.installs.push(key.clone());
                pins.installs.extend(install::read_record(&repair)?);
            }
        }
        tako_oci::client::gc_installs(&pins.installs).await?;
        drop(collection);
        tako_oci::client::gc(&pins.images).await
    }

    pub(crate) async fn compact_app_releases(
        &self,
        app_name: &str,
    ) -> Result<Option<Candidate>, String> {
        self.maintain_app_releases(app_name, None).await
    }

    async fn maintain_app_releases(
        &self,
        app_name: &str,
        pressure_target: Option<Candidate>,
    ) -> Result<Option<Candidate>, String> {
        validate_app_name(app_name)?;
        let Some(lease) = self.release_cleanup_lease().await? else {
            return Ok(None);
        };
        // Housekeeping yields to operators and bounds the entire Docker inspection,
        // rather than allowing a separate timeout for every container.
        let Ok(management) = self.management_lock.clone().try_lock_owned() else {
            return Ok(None);
        };
        let lock = self.get_deploy_lock(app_name).await;
        let Ok(guard) = lock.try_lock_owned() else {
            return Ok(None);
        };
        let relative = Path::new("apps").join(app_name);
        for tree in ["archives", "releases"] {
            crate::release::validate_managed_directories(
                &self.runtime.data_dir,
                &relative.join(tree),
            )
            .map_err(|_| "Invalid managed release directory".to_string())?;
        }
        let app_root = app_root(&self.runtime.data_dir, app_name);
        let releases_root = app_root.join("releases");
        let current = match std::fs::read_link(app_root.join("current")) {
            Ok(path) => Some(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("inspect current release: {error}")),
        };
        let active = if let Some(app) = self.project_manager.get_project(app_name) {
            let paths = self.release_paths(app_name, &app.version())?;
            // A nonempty marker belongs to a rollback that may be waiting
            // for other servers, even if this server already runs the version.
            if current.as_ref() == Some(&paths.release_path)
                && !paths
                    .archive_root
                    .join("pending")
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
            {
                clear_pending_marker(&paths.archive_root)?;
            }
            Some(paths.release_path)
        } else {
            // Recovery may not have registered a previously finalized app.
            current
        };
        let protected =
            tokio::time::timeout(Duration::from_secs(1), self.release_references(app_name))
                .await
                .map_err(|_| {
                    "Release reference inspection timed out; deferring compaction".to_string()
                })??;
        let gc = self.image_gc_pending.clone();
        let changes = self.state_store.release_changes.clone();
        tokio::task::spawn_blocking(move || {
            let _guards = (lease, management, guard);
            let pruning = prune_old_releases(&releases_root, active.as_deref(), &protected);
            if pruning.changed {
                gc.store(true, Ordering::Release);
                changes.send_replace(());
            }
            if let Some(target) = pressure_target {
                // The app lock was dropped during global selection. Recheck
                // the timestamp, current references and rollback floor.
                if !pruning.changed && pruning.oldest.as_ref() == Some(&target) {
                    remove_retained_release(&target.path)?;
                    gc.store(true, Ordering::Release);
                    changes.send_replace(());
                    tracing::info!(release = %target.path.display(), "Pruned release under disk pressure");
                }
                return Ok(None);
            }
            compact_releases(&releases_root, active.as_deref(), &protected)?;
            Ok(pruning.oldest)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    async fn release_cleanup_lease(
        &self,
    ) -> Result<Option<crate::state_store::DrainLease>, String> {
        if self.is_draining() || *self.server_mode.read().await != tako_core::UpgradeMode::Normal {
            return Ok(None);
        }
        crate::state_store::DrainLease::try_cleanup_in(&self.runtime.data_dir)
            .map_err(|error| error.to_string())
    }

    fn durable_active_release_versions(
        &self,
        app: &str,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let apps = self
            .state_store
            .load_apps()
            .map_err(|error| format!("Failed to read persisted app state: {error}"))?;
        Ok(apps
            .into_iter()
            .filter(|persisted| persisted.config.deployment_id() == app)
            .filter(|persisted| !persisted.config.version.is_empty())
            .map(|persisted| persisted.config.version)
            .collect())
    }

    fn is_release_active(&self, app: &str, version: &str) -> Result<bool, String> {
        if self
            .project_manager
            .get_project(app)
            .is_some_and(|current| current.version() == version)
        {
            return Ok(true);
        }
        if self.durable_active_release_versions(app)?.contains(version) {
            return Ok(true);
        }
        Ok(
            current_release_version(&app_root(&self.runtime.data_dir, app)).as_deref()
                == Some(version),
        )
    }

    async fn release_references(
        &self,
        app: &str,
    ) -> Result<std::collections::BTreeSet<PathBuf>, String> {
        let mut paths = self.workflows.release_paths(app);
        let app_root_dir = app_root(&self.runtime.data_dir, app);
        if let Ok(target) = std::fs::read_link(app_root_dir.join("current")) {
            let target = if target.is_absolute() {
                target
            } else {
                app_root_dir.join(target)
            };
            paths.insert(target);
        }
        for version in self.durable_active_release_versions(app)? {
            paths.insert(app_release_root(&self.runtime.data_dir, app, &version));
        }
        let Some(app) = self.project_manager.get_project(app) else {
            return Ok(paths);
        };
        let config = app.config.read().clone();
        for instance in app.get_instances() {
            paths.insert(app_release_root(
                &self.runtime.data_dir,
                &app.name(),
                instance.build_version(),
            ));
        }
        if config.compose.is_some() {
            let runtime = crate::compose_runtime::for_config(&config)?;
            paths.extend(
                runtime
                    .containers()
                    .await?
                    .into_iter()
                    .filter_map(|container| container.release),
            );
        }
        Ok(paths)
    }

    pub(super) fn pending_release_marker(
        &self,
        app: &str,
        version: &str,
    ) -> Result<PathBuf, String> {
        Ok(self
            .release_paths(app, version)?
            .archive_root
            .join("pending"))
    }

    fn release_paths(&self, app: &str, version: &str) -> Result<ReleasePaths, String> {
        validate_app_name(app)?;
        validate_release_version(version)?;
        let data_dir = &self.runtime.data_dir;
        let relative = Path::new("apps").join(app);
        for tree in ["archives", "releases"] {
            crate::release::validate_managed_directories(
                data_dir,
                &relative.join(tree).join(version),
            )
            .map_err(|_| "Invalid managed release directory".to_string())?;
        }
        let app_root = app_root(data_dir, app);
        let releases_root = app_root.join("releases");
        let release_path = app_release_root(&self.runtime_config().data_dir, app, version);
        let archive_root = app_root.join("archives").join(version);
        let shared_logs = app_root.join("shared").join("logs");
        Ok(ReleasePaths {
            app_root,
            release_path,
            releases_root,
            archive_root,
            shared_logs,
        })
    }
}

/// The shared blob store is private. Neither upload negotiation nor the
/// receiver can use it as a global index of other tenants' layer digests.
fn retained_image_archives(data_dir: &Path, app: &str, active: Option<&str>) -> Vec<PathBuf> {
    let Some((name, environment)) = tako_core::split_project_deployment_id(app) else {
        return Vec::new();
    };
    let relative = Path::new("apps").join(app).join("archives");
    if validate_app_name(app).is_err()
        || crate::release::validate_managed_directories(data_dir, &relative).is_err()
    {
        return Vec::new();
    }
    let mut roots = release_directories(&data_dir.join(relative))
        .filter_map(|root| {
            let version = root.file_name()?.to_str()?;
            if validate_release_version(version).is_err()
                || version.starts_with(".upload-")
                || version.starts_with(".remove-")
                || !root
                    .join("pending")
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                || !root
                    .join("images")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_dir())
            {
                return None;
            }
            Some((Some(version) == active, image_marker_time(&root)?, root))
        })
        .collect::<Vec<_>>();
    // Always favor the active generation. A concurrent prune can only turn
    // an advertised layer into a cache miss at receive time.
    roots.sort_unstable_by(|a, b| b.cmp(a));
    roots
        .into_iter()
        .take(MAX_RELEASE_RETENTION_COUNT)
        .filter_map(|(_, _, root)| {
            let control = root.join("app.json").symlink_metadata().ok()?;
            if !control.is_file() || control.len() > transfer::MAX_CONTROL_BYTES {
                return None;
            }
            let manifest = crate::app_command::load_release_manifest(&root).ok()?;
            (manifest.app_name == name
                && manifest.environment == environment
                && root.file_name()? == manifest.version.as_str())
            .then_some(root)
        })
        .collect()
}

fn image_marker_time(root: &Path) -> Option<SystemTime> {
    let marker = root.join("image-release");
    let info = marker.symlink_metadata().ok()?;
    if !info.is_file() || info.len() != 3 || std::fs::read(marker).ok()? != b"oci" {
        return None;
    }
    info.modified().ok()
}

fn clear_pending_marker(archive_root: &Path) -> Result<(), String> {
    std::fs::remove_file(archive_root.join("pending"))
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(error)
            }
        })
        .map_err(|error| format!("finalize release archive: {error}"))
}

fn release_directories(root: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = match std::fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => match std::fs::read_dir(root) {
            Ok(entries) => Some(entries),
            Err(error) => {
                tracing::warn!(path = %root.display(), %error, "Could not inspect release directories");
                None
            }
        },
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(path = %root.display(), %error, "Could not inspect release directories");
            None
        }
    };
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_ok_and(|kind| kind.is_dir()) => Some(entry.path()),
            _ => None,
        })
}

/// How the starting server relates to other server processes on the same
/// data directory, which decides what startup cleanup may remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryMode {
    /// A normal start while no other server process serves this data
    /// directory (startup checks the drain activity lease every serving
    /// process holds; otherwise it starts as a successor).
    Primary,
    /// Another process holds the activity lease, so skip destructive recovery.
    Successor,
}

pub(crate) fn sweep_release_staging_dirs(data_dir: &Path, mode: RecoveryMode) {
    // Only exclusive recovery can safely remove interrupted uploads.
    if mode != RecoveryMode::Primary {
        return;
    }
    let tmp = data_dir.join("tmp");
    if tmp
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        for path in release_directories(&tmp.join("uploads")) {
            if path
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"images-"))
                && let Err(error) = std::fs::remove_dir_all(&path)
            {
                tracing::warn!(path = %path.display(), %error, "Could not remove interrupted image upload");
            }
        }
    }
    // Interrupted first deployments may have no durable app record yet.
    for app in release_directories(&data_dir.join("apps")) {
        for environment in release_directories(&app) {
            for (subdir, prefixes) in [
                ("releases", [".extract-", ".remove-"]),
                ("archives", [".upload-", ".remove-"]),
            ] {
                for path in release_directories(&environment.join(subdir)) {
                    if path.file_name().is_some_and(|name| {
                        prefixes
                            .iter()
                            .any(|prefix| name.as_encoded_bytes().starts_with(prefix.as_bytes()))
                    }) && let Err(error) = std::fs::remove_dir_all(&path)
                    {
                        tracing::warn!(path = %path.display(), %error, "Could not remove abandoned release staging directory");
                    }
                }
            }
        }
    }
    // The abandoned staging directories above may have owned the last
    // references. A cold boot also recovers a missed maintenance tick.
    collect_image_store(data_dir);
}

fn collect_image_store(data_dir: &Path) -> bool {
    match retained::collect(&data_dir.join("image-store")) {
        Ok(removed) => {
            if let Ok(stored_bytes) = runtime_gc::stored_bytes(&data_dir.join("image-store")) {
                tracing::debug!(removed, stored_bytes, "Collected retained image blobs");
            }
            true
        }
        Err(error) => {
            tracing::warn!(%error, "Could not collect unreferenced image blobs");
            false
        }
    }
}

fn prepare_release_upload_inner(
    paths: ReleasePaths,
    active: bool,
) -> Result<tako_core::ReleaseUploadPlan, String> {
    std::fs::create_dir_all(&paths.releases_root)
        .map_err(|e| format!("create releases dir {}: {e}", paths.releases_root.display()))?;
    std::fs::create_dir_all(&paths.shared_logs).map_err(|e| {
        format!(
            "create shared logs dir {}: {e}",
            paths.shared_logs.display()
        )
    })?;
    if paths.archive_root.is_dir() {
        let (_, preparation_required) = restore_release_images(&paths, active)?;
        return Ok(release_upload_plan(
            &paths.release_path,
            false,
            preparation_required,
        ));
    }
    Ok(release_upload_plan(&paths.release_path, true, true))
}

// The receiver whitelists app.json, the Compose model and content-addressed images.
// Keep large images solely in service-owned storage. Never link mutable runtime
// files back into retained metadata, or follow links when restoring it.
fn copy_release_metadata(source: &Path, dest: &Path) -> std::io::Result<()> {
    fn copy_dir(source: &Path, dest: &Path, skip_internal: bool) -> std::io::Result<()> {
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            if skip_internal
                && (name == "pending"
                    || name == "image-release"
                    || name == "images"
                    || name == crate::container_runtime::install::MARKER)
            {
                continue;
            }
            let path = dest.join(name);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                std::fs::create_dir(&path)?;
                copy_dir(&entry.path(), &path, false)?;
            } else if kind.is_file() {
                std::fs::copy(entry.path(), path)?;
            } else {
                return Err(std::io::Error::other("Unexpected entry in image release"));
            }
        }
        Ok(())
    }
    copy_dir(source, dest, true)
}

fn sync_release_metadata(root: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_release_metadata(&entry.path())?;
        } else if kind.is_file() {
            std::fs::File::open(entry.path())?.sync_all()?;
        } else {
            return Err(std::io::Error::other(
                "Unexpected entry in release metadata",
            ));
        }
    }
    std::fs::File::open(root)?.sync_all()
}

fn restore_release_images(paths: &ReleasePaths, active: bool) -> Result<(PathBuf, bool), String> {
    let archive = paths.archive_root.join("image-release");
    if image_marker_time(&paths.archive_root).is_none() {
        return Err(format!(
            "Invalid or missing retained image release {}",
            archive.display()
        ));
    }
    let marker = paths.archive_root.join("pending");
    let pending = match marker.symlink_metadata() {
        Ok(info) if info.is_file() => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        _ => return Err("Invalid release preparation marker".into()),
    };
    use std::os::unix::fs::OpenOptionsExt;
    // The pending marker doubles as the rollback phase token file. Keep its
    // contents when it already exists instead of truncating the token.
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(marker)
        .map_err(|e| format!("mark release preparation: {e}"))?;
    if paths.release_path.is_dir() {
        let reinstall = paths
            .release_path
            .join(crate::container_runtime::install::MARKER)
            .try_exists()
            .map_err(|e| e.to_string())?;
        return Ok((
            paths.release_path.clone(),
            reinstall || (pending && !active),
        ));
    }
    std::fs::create_dir_all(&paths.releases_root).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&paths.shared_logs).map_err(|e| e.to_string())?;
    let staged = tempfile::Builder::new()
        .prefix(".extract-")
        .tempdir_in(&paths.releases_root)
        .map_err(|e| e.to_string())?;
    copy_release_metadata(&paths.archive_root, staged.path())
        .map_err(|e| format!("restore image release: {e}"))?;
    replace_logs_with_shared_link(staged.path(), &paths.shared_logs)?;
    std::fs::rename(staged.path(), &paths.release_path)
        .map_err(|e| format!("restore release directory: {e}"))?;
    Ok((paths.release_path.clone(), true))
}

fn release_upload_plan(
    release_path: &Path,
    upload_required: bool,
    preparation_required: bool,
) -> tako_core::ReleaseUploadPlan {
    tako_core::ReleaseUploadPlan {
        path: release_path.to_string_lossy().to_string(),
        upload_required,
        preparation_required,
        cached_layers: Default::default(),
    }
}

fn replace_logs_with_shared_link(release_path: &Path, shared_logs: &Path) -> Result<(), String> {
    let logs_path = release_path.join("logs");
    if let Ok(metadata) = std::fs::symlink_metadata(&logs_path) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            std::fs::remove_dir_all(&logs_path)
                .map_err(|e| format!("remove release logs dir {}: {e}", logs_path.display()))?;
        } else {
            std::fs::remove_file(&logs_path)
                .map_err(|e| format!("remove release logs path {}: {e}", logs_path.display()))?;
        }
    }

    #[cfg(unix)]
    std::os::unix::fs::symlink(shared_logs, &logs_path)
        .map_err(|e| format!("link release logs {}: {e}", logs_path.display()))?;
    #[cfg(not(unix))]
    return Err("release log linking requires Unix symlinks".to_string());
    Ok(())
}

pub(super) fn release_entries(
    releases_root: &Path,
) -> Result<std::collections::BTreeMap<String, PathBuf>, std::io::Error> {
    let mut releases = std::collections::BTreeMap::new();
    let entries = match std::fs::read_dir(releases_root.with_file_name("archives")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(releases),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let Some(version) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !entry.file_type()?.is_dir()
            || version.starts_with(".upload-")
            || validate_release_version(&version).is_err()
            || !entry.path().join("image-release").is_file()
        {
            continue;
        }
        releases.insert(version, entry.path());
    }
    Ok(releases)
}

fn compact_releases(
    releases_root: &Path,
    active_release: Option<&Path>,
    protected: &std::collections::BTreeSet<PathBuf>,
) -> Result<(), String> {
    let entries = match std::fs::read_dir(releases_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let version = entry.file_name();
        let Some(version) = version.to_str() else {
            continue;
        };
        if version.starts_with(".remove-") && entry.file_type().map_err(|e| e.to_string())?.is_dir()
        {
            std::fs::remove_dir_all(entry.path()).map_err(|e| e.to_string())?;
            continue;
        }
        if version.starts_with(".extract-")
            || version.starts_with(".upload-")
            || validate_release_version(version).is_err()
            || !entry.file_type().map_err(|e| e.to_string())?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        let metadata_root = releases_root.with_file_name("archives").join(version);
        if active_release == Some(path.as_path())
            || protected.iter().any(|used| used.starts_with(&path))
            || metadata_root.join("pending").exists()
        {
            continue;
        }
        if metadata_root.join("image-release").is_file() {
            // Keep immutable Compose source and image choices while the archive can be restored.
            remove_expanded_release(&path)?;
        } else {
            remove_release(&path)?;
        }
    }
    Ok(())
}

fn prune_old_releases(
    releases_root: &Path,
    active_release: Option<&Path>,
    protected: &std::collections::BTreeSet<PathBuf>,
) -> Pruning {
    let mut pruning = Pruning::default();
    let Ok(entries) = release_entries(releases_root) else {
        return pruning;
    };
    let now = SystemTime::now();
    let expired = |time| {
        now.duration_since(time)
            .is_ok_and(|age| age > OLD_RELEASE_RETENTION)
    };
    let mut retained = Vec::new();
    for (version, metadata_root) in entries {
        let path = releases_root.join(version);
        let in_use = active_release == Some(path.as_path())
            || protected.iter().any(|used| used.starts_with(&path));
        match metadata_root.join("pending").symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(marker) if marker.is_file() && marker.modified().is_ok_and(expired) && !in_use => {
                pruning.changed |= remove_retained_release(&path).is_ok();
                continue;
            }
            _ => continue,
        }
        let Some(modified) = image_marker_time(&metadata_root) else {
            continue;
        };
        if !in_use && expired(modified) {
            pruning.changed |= remove_retained_release(&path).is_ok();
        } else {
            retained.push((Candidate { modified, path }, in_use));
        }
    }

    // Rolling back outside the newest ten must not displace a newer archive.
    retained.sort_unstable();
    let mut remaining = retained.len();
    let excess = remaining.saturating_sub(MAX_RELEASE_RETENTION_COUNT);
    let keep = MAX_RELEASE_RETENTION_COUNT
        + usize::from(
            retained[..excess]
                .iter()
                .any(|(entry, _)| Some(entry.path.as_path()) == active_release),
        );
    retained.truncate(remaining.saturating_sub(MIN_RELEASES_UNDER_PRESSURE));
    for (candidate, in_use) in retained {
        if in_use {
            continue;
        }
        if remaining > keep {
            if remove_retained_release(&candidate.path).is_ok() {
                remaining -= 1;
                pruning.changed = true;
            }
        } else {
            pruning.oldest = Some(candidate);
            break;
        }
    }
    pruning
}

fn remove_retained_release(path: &Path) -> Result<(), String> {
    remove_release(path)?;
    let archive = path
        .parent()
        .and_then(Path::parent)
        .ok_or("Invalid release path")?
        .join("archives")
        .join(path.file_name().ok_or("Invalid release version")?);
    if archive.exists() {
        remove_directory(&archive)?;
    }
    Ok(())
}

fn remove_expanded_release(path: &Path) -> Result<(), String> {
    if path.exists() {
        remove_directory(path)?;
    }
    Ok(())
}

fn remove_release(path: &Path) -> Result<(), String> {
    let app_root = path
        .parent()
        .and_then(Path::parent)
        .ok_or("Invalid release path")?;
    // Keep the version discoverable for a retry if private input cleanup fails.
    tako_compose::remove_release_preparations(path, &app_root.join("data/app"))?;
    remove_expanded_release(path)
}

fn remove_directory(path: &Path) -> Result<(), String> {
    stage_directory_removal(path)?
        .close()
        .map_err(|error| error.to_string())
}

fn stage_directory_removal(path: &Path) -> Result<tempfile::TempDir, String> {
    let parent = path.parent().ok_or("Invalid release directory")?;
    let removed = tempfile::Builder::new()
        .prefix(".remove-")
        .tempdir_in(parent)
        .map_err(|error| error.to_string())?;
    // Never expose a partially deleted tree at a reusable release/archive path.
    std::fs::rename(path, removed.path().join("tree")).map_err(|error| error.to_string())?;
    Ok(removed)
}

#[cfg(unix)]
pub(crate) fn available_bytes(path: &Path) -> Result<u64, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("path contains interior nul: {}", path.display()))?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize))
}

#[cfg(not(unix))]
pub(crate) fn available_bytes(_path: &Path) -> Result<u64, String> {
    Err("disk space checks require Unix".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_release(root: &Path, name: &str, modified: SystemTime) -> PathBuf {
        let path = root.join(name);
        std::fs::create_dir_all(&path).expect("create release dir");
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(modified)
            .expect("set release mtime");
        path
    }

    fn release_dirs(root: &Path) -> usize {
        std::fs::read_dir(root)
            .expect("read releases root")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count()
    }

    fn create_retained_release(root: &Path, name: &str, modified: SystemTime) -> PathBuf {
        let release = create_release(root, name, modified);
        let archive_root = create_release(&root.with_file_name("archives"), name, modified);
        let archive = archive_root.join("image-release");
        std::fs::write(&archive, b"oci").unwrap();
        std::fs::File::open(archive)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        release
    }

    #[test]
    fn disk_pressure_starts_below_fifteen_and_stops_at_twenty_percent() {
        let disk = |available_bytes| {
            Some(tako_core::DiskStats {
                path: String::new(),
                total_bytes: 1_000,
                used_bytes: 1_000 - available_bytes,
                available_bytes,
            })
        };
        assert!(!release_disk_pressure(disk(150), false));
        assert!(release_disk_pressure(disk(149), false));
        assert!(release_disk_pressure(disk(199), true));
        assert!(!release_disk_pressure(disk(200), true));
        assert!(!release_disk_pressure(disk(199), false));
        assert!(!release_disk_pressure(None, true));
    }

    #[test]
    fn pressure_excludes_pending_and_in_use_releases_from_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("releases");
        let now = SystemTime::now();
        for (index, version) in ["pending", "one", "two", "three", "old", "worker", "active"]
            .into_iter()
            .enumerate()
        {
            create_retained_release(&root, version, now - Duration::from_secs(index as u64));
        }
        let archives = root.with_file_name("archives");
        std::fs::write(archives.join("pending/pending"), b"rollback").unwrap();
        let active = root.join("active");
        let protected = std::collections::BTreeSet::from([root.join("worker/app")]);
        let prune = || prune_old_releases(&root, Some(&active), &protected);
        let candidate = prune().oldest.unwrap();
        assert_eq!(candidate.path, root.join("old"));
        // A rollback starts after selection. Rechecking must protect both
        // pending releases without counting either toward the rollback floor.
        std::fs::write(archives.join("old/pending"), b"rollback").unwrap();
        assert!(prune().oldest.is_none());
        assert_eq!(release_entries(&root).unwrap().len(), 7);
    }

    #[test]
    fn archive_retention_counts_each_release_once_and_removes_expired_archives() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("releases");
        let archives = temp.path().join("archives");
        let now = SystemTime::now();
        let active = create_retained_release(&root, "active", now);
        for index in 0..15 {
            let version = format!("r{index:03}");
            let archive_root = create_release(&archives, &version, now);
            let archive = archive_root.join("image-release");
            std::fs::write(&archive, b"oci").unwrap();
            std::fs::File::open(&archive)
                .unwrap()
                .set_modified(now - Duration::from_secs(index))
                .unwrap();
            if index % 2 == 0 {
                create_release(&root, &version, now);
            }
        }
        let expired = create_release(&archives, "expired", now);
        std::fs::write(expired.join("image-release"), b"oci").unwrap();
        std::fs::File::open(expired.join("image-release"))
            .unwrap()
            .set_modified(now - OLD_RELEASE_RETENTION * 2)
            .unwrap();
        prune_old_releases(&root, Some(&active), &Default::default());
        assert_eq!(
            release_entries(&root).unwrap().len(),
            MAX_RELEASE_RETENTION_COUNT
        );
        assert!(!expired.exists());
        assert!(archives.join("r008/image-release").is_file());
        assert!(!archives.join("r009").exists());
        assert!(!root.join("r010").exists());
    }

    #[test]
    fn compaction_waits_for_release_references_and_keeps_original_archives() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("releases");
        let active = create_release(&root, "active", SystemTime::now());
        let old = create_release(&root, "old", SystemTime::now());
        let unarchived = create_release(&root, "unarchived", SystemTime::now());
        std::fs::write(
            unarchived.join("image-release"),
            b"app-owned file, not a retained upload",
        )
        .unwrap();
        let archive_root = create_release(&temp.path().join("archives"), "old", SystemTime::now());
        std::fs::write(archive_root.join("image-release"), b"original").unwrap();
        let protected = std::collections::BTreeSet::from([old.join("app")]);
        compact_releases(&root, Some(&active), &protected).unwrap();
        assert!(old.is_dir());
        compact_releases(&root, Some(&active), &Default::default()).unwrap();
        assert!(!old.exists());
        assert!(active.is_dir());
        assert!(!unarchived.exists());
        assert_eq!(
            std::fs::read(archive_root.join("image-release")).unwrap(),
            b"original"
        );
    }

    #[tokio::test]
    async fn compaction_preserves_compose_registry_pins_and_source_until_eviction() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let paths = ReleasePaths {
            app_root: temp.path().into(),
            releases_root: temp.path().join("releases"),
            release_path: temp.path().join("releases/old"),
            archive_root: temp.path().join("archives/old"),
            shared_logs: temp.path().join("logs"),
        };
        let app = paths.release_path.join("app");
        let preparation_key =
            hex::encode(Sha256::digest(format!("{}\ncompose.yaml", app.display())));
        let prepared = paths.app_root.join("compose").join(&preparation_key[..24]);
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&paths.archive_root).unwrap();
        std::fs::create_dir_all(prepared.join("prepared-test/source")).unwrap();
        for directory in [prepared.parent().unwrap(), &prepared] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let compose = b"services:\n  web:\n    image: example.invalid/web:mutable\n";
        std::fs::write(app.join("compose.yaml"), compose).unwrap();
        std::fs::write(
            prepared.join("release.json"),
            serde_json::to_vec(&app).unwrap(),
        )
        .unwrap();
        let pin = prepared.join("oci.json");
        let record = br#"{"attempt":"prepared-test","images":{"web":"tako-compose/demo:previously-pulled-image"}}"#;
        std::fs::write(&pin, record).unwrap();
        let source = prepared.join("prepared-test/source/runtime.txt");
        std::fs::write(&source, "retained mount").unwrap();
        std::fs::write(paths.archive_root.join("image-release"), b"oci").unwrap();
        std::fs::create_dir_all(paths.archive_root.join("app")).unwrap();
        std::fs::write(paths.archive_root.join("app/compose.yaml"), compose).unwrap();
        // Neither a retained layer link nor a transfer tar belongs in the
        // expanded runtime directory, even when restoring a compacted release.
        std::fs::create_dir_all(paths.archive_root.join("images/config")).unwrap();
        std::fs::write(paths.archive_root.join("images/config/layer"), b"layer").unwrap();
        std::fs::write(paths.archive_root.join("images/config.tar"), b"transfer").unwrap();

        compact_releases(&paths.releases_root, None, &Default::default()).unwrap();
        assert!(!paths.release_path.exists());
        restore_release_images(&paths, false).unwrap();
        assert!(!paths.release_path.join("images").exists());
        assert_eq!(std::fs::read(app.join("compose.yaml")).unwrap(), compose);
        let runtime = tako_compose::ComposeRuntime::new(
            app,
            tako_core::compose::ComposeConfig {
                file: "compose.yaml".into(),
                services: Default::default(),
            },
            [(
                "TAKO_DATA_DIR".into(),
                paths.app_root.join("data/app").display().to_string(),
            )]
            .into(),
        )
        .unwrap();
        // The registry is deliberately unreachable. The first preparation's
        // image choice must remain authoritative when this release returns.
        runtime.prepare(&paths.release_path).await.unwrap();
        assert_eq!(std::fs::read(pin).unwrap(), record);
        assert_eq!(std::fs::read_to_string(source).unwrap(), "retained mount");

        remove_retained_release(&paths.release_path).unwrap();
        assert!(!paths.release_path.exists());
        assert!(!paths.archive_root.exists());
        assert!(!prepared.exists());
    }

    #[test]
    fn cache_prefers_active_and_skips_unfinished_mismatched_or_redirected_archives() {
        use std::os::unix::fs::symlink;
        let data = tempfile::tempdir().unwrap();
        let app = "demo/production";
        let archives = app_root(data.path(), app).join("archives");
        let make =
            |version: &str, env: &str| {
                let root = archives.join(version);
                std::fs::create_dir_all(root.join("images")).unwrap();
                std::fs::write(root.join("image-release"), b"oci").unwrap();
                std::fs::write(root.join("app.json"), serde_json::json!({
                "protocol_version": tako_core::PROTOCOL_VERSION,
                "release_kind": "container",
                "app_name": "demo", "environment": env, "version": version,
                "container_image_id": format!("sha256:{}", "a".repeat(64)), "idle_timeout": 300
            }).to_string()).unwrap();
                root
            };
        let active = make("v1", "production");
        let retained = make("v2", "production");
        make("v3", "staging");
        make(".upload-partial", "production");
        let pending = make("v4", "production");
        symlink("missing", pending.join("pending")).unwrap();
        let redirected = make("v5", "production");
        std::fs::remove_dir(redirected.join("images")).unwrap();
        symlink(active.join("images"), redirected.join("images")).unwrap();
        let invalid = make("v6", "production");
        std::fs::remove_file(invalid.join("image-release")).unwrap();
        symlink(active.join("image-release"), invalid.join("image-release")).unwrap();
        let wrong_version = make("v7", "production");
        std::fs::copy(active.join("app.json"), wrong_version.join("app.json")).unwrap();
        assert_eq!(
            retained_image_archives(data.path(), app, Some("v1")),
            vec![active, retained]
        );

        let outside = data.path().join("outside");
        std::fs::rename(&archives, &outside).unwrap();
        symlink(outside, archives).unwrap();
        assert!(retained_image_archives(data.path(), app, Some("v1")).is_empty());
    }

    #[test]
    fn startup_sweeps_abandoned_release_staging_without_touching_retained_releases() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("apps/unregistered/production");
        let staged = [
            temp.path().join("tmp/uploads/images-interrupted"),
            app.join("releases/.extract-interrupted"),
            app.join("archives/.upload-interrupted"),
            app.join("releases/.remove-interrupted"),
            app.join("archives/.remove-interrupted"),
        ];
        let retained = [
            temp.path().join("tmp/uploads/unrelated"),
            app.join("releases/v1"),
            app.join("archives/v1"),
            app.join("archives/pending"),
        ];
        for path in staged.iter().chain(&retained) {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("payload"), b"unchanged").unwrap();
        }
        std::fs::write(app.join("archives/pending/pending"), []).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(outside.join("production/releases/.extract-keep")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, temp.path().join("apps/redirected")).unwrap();
        sweep_release_staging_dirs(temp.path(), super::super::RecoveryMode::Successor);
        assert!(staged.iter().all(|path| path.is_dir()));
        sweep_release_staging_dirs(temp.path(), super::super::RecoveryMode::Primary);
        assert!(staged.iter().all(|path| !path.exists()));
        for path in retained {
            assert_eq!(std::fs::read(path.join("payload")).unwrap(), b"unchanged");
        }
        assert!(app.join("archives/pending/pending").is_file());
        assert!(outside.join("production/releases/.extract-keep").is_dir());
    }

    #[test]
    fn prune_old_releases_keeps_the_newest_ten_and_an_older_active_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = &temp.path().join("releases");
        let now = SystemTime::now();
        let active = create_retained_release(root, "r014", now - Duration::from_secs(14));

        for index in 0..14 {
            create_retained_release(
                root,
                &format!("r{index:03}"),
                now - Duration::from_secs(index),
            );
        }

        prune_old_releases(root, Some(&active), &Default::default());

        assert_eq!(release_dirs(root), MAX_RELEASE_RETENTION_COUNT + 1);
        assert!(active.is_dir());
        assert!(root.join("r009").is_dir());
        assert!(!root.join("r010").exists());
        assert!(!root.join("r013").exists());
    }

    #[test]
    fn prune_keeps_release_files_still_mounted_by_unchanged_compose_services() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("releases");
        let now = SystemTime::now();
        let active = create_retained_release(&root, "current", now);
        let referenced = create_retained_release(
            &root,
            "referenced",
            now - OLD_RELEASE_RETENTION - Duration::from_secs(1),
        );
        let obsolete = create_retained_release(
            &root,
            "obsolete",
            now - OLD_RELEASE_RETENTION - Duration::from_secs(1),
        );
        let private = temp.path().join("compose");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        for release in [&referenced, &obsolete] {
            let preparation = private.join(release.file_name().unwrap());
            std::fs::create_dir(&preparation).unwrap();
            std::fs::set_permissions(&preparation, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(
                preparation.join("release.json"),
                serde_json::to_vec(&release.join("app")).unwrap(),
            )
            .unwrap();
            std::fs::write(preparation.join("source.txt"), "mounted input").unwrap();
        }
        let protected = std::collections::BTreeSet::from([referenced.join("app")]);
        prune_old_releases(&root, Some(&active), &protected);
        assert!(referenced.is_dir());
        assert!(private.join("referenced/source.txt").is_file());
        assert!(!obsolete.exists());
        assert!(!private.join("obsolete").exists());
        prune_old_releases(&root, Some(&active), &Default::default());
        assert!(!referenced.exists());
        assert!(!private.join("referenced").exists());
    }

    #[test]
    fn prune_old_releases_removes_non_active_releases_by_age() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = &temp.path().join("releases");
        let now = SystemTime::now();
        let active = create_retained_release(root, "active", now - OLD_RELEASE_RETENTION * 2);
        let expired = create_retained_release(root, "expired", now - OLD_RELEASE_RETENTION * 2);
        let fresh = create_retained_release(root, "fresh", now - Duration::from_secs(60));

        prune_old_releases(root, Some(&active), &Default::default());

        assert!(active.is_dir());
        assert!(fresh.is_dir());
        assert!(!expired.exists());
    }
}
