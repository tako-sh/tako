use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use tokio_util::io::StreamReader;

use super::*;

static UPLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

// Reserve space for private staging and a worst-case store miss. The
// reservation cannot disclose deduplication against another app's blobs.
static RESERVED_BYTES: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);
struct Reservation(u64);

impl Reservation {
    fn acquire(root: &Path, staging: &Path, size: u64) -> Result<Self, String> {
        let mut total = RESERVED_BYTES.lock();
        let bytes = 2 * size;
        if crate::operations::available_bytes(root)? < *total + bytes
            || crate::operations::available_bytes(staging)? < *total / 2 + size
        {
            return Err("Insufficient disk space for release images".into());
        }
        *total += bytes;
        Ok(Self(bytes))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        *RESERVED_BYTES.lock() -= self.0;
    }
}

pub(super) struct Metadata {
    pub app: String,
    version: String,
    size: u64,
    expanded_size: u64,
    sha256: String,
}

impl Metadata {
    pub fn parse(headers: &hyper::HeaderMap) -> Result<Self, &'static str> {
        let get = |name| header(headers, name).ok_or("Invalid image metadata");
        if get("content-type")? != tako_core::RELEASE_IMAGES_MEDIA_TYPE {
            return Err("Expected a Tako image release");
        }
        let metadata = Self {
            app: get("x-tako-app")?.into(),
            version: get("x-tako-version")?.into(),
            size: get("x-tako-images-size")?
                .parse()
                .map_err(|_| "Invalid image size")?,
            expanded_size: get("x-tako-images-expanded-size")?
                .parse()
                .map_err(|_| "Invalid restored image size")?,
            sha256: get("x-tako-images-sha256")?.into(),
        };
        if metadata.size == 0
            || metadata.expanded_size < metadata.size
            || metadata.expanded_size > tako_core::MAX_RELEASE_IMAGES_BYTES
        {
            return Err("Image size exceeds quota");
        }
        if metadata.sha256.len() != 64
            || !metadata
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("Invalid image digest");
        }
        crate::release::validate_app_name(&metadata.app).map_err(|_| "Invalid image app")?;
        crate::release::validate_release_version(&metadata.version)
            .map_err(|_| "Invalid image version")?;
        Ok(metadata)
    }

    pub fn auth_body(&self) -> Vec<u8> {
        tako_core::release_images_upload_auth_body(
            &self.app,
            &self.version,
            self.size,
            self.expanded_size,
            &self.sha256,
        )
    }
}

pub(super) async fn receive<B, Check>(
    state: Arc<ServerState>,
    scope: ProjectEnv,
    metadata: Metadata,
    body: B,
    dispatch: Option<crate::native_management_ownership::NativeDispatchGuard>,
    recheck: Check,
) -> HttpResponse
where
    B: Body<Data = Bytes> + Unpin + Send + 'static,
    B::Error: std::fmt::Display + Send + Sync + 'static,
    Check: Future<Output = Result<Permissions, HttpResponse>> + Send + 'static,
{
    if state.is_draining() {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Server is draining");
    }
    let Ok(slot) = UPLOAD_SLOTS.try_acquire() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Image upload capacity exhausted",
        );
    };
    let data_dir = &state.runtime_config().data_dir;
    let store = match crate::network_storage::images(data_dir).await {
        Ok(store) => store,
        Err(reason) => return error(StatusCode::SERVICE_UNAVAILABLE, &reason),
    };
    let upload_dir = data_dir.join("tmp/uploads");
    if confined_directory(&upload_dir).is_err()
        || std::fs::create_dir_all(data_dir.join("tmp")).is_err()
        || tako_compose::image_bundle::retained::private_dir(&upload_dir).is_err()
    {
        return error(StatusCode::BAD_REQUEST, "Upload directory unavailable");
    }
    let slot = match Reservation::acquire(data_dir, &upload_dir, metadata.expanded_size) {
        Ok(reservation) => (slot, reservation),
        Err(reason) => return error(StatusCode::INSUFFICIENT_STORAGE, &reason),
    };
    let staging = match tempfile::Builder::new()
        .prefix("images-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&upload_dir)
    {
        Ok(dir) => dir,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "Upload unavailable"),
    };
    let mut received = 0_u64;
    let timeout = tako_core::release_images_upload_timeout(metadata.size);
    let body_received = tokio::time::timeout(timeout, async {
        let size = metadata.size;
        let expected = metadata.sha256.as_str();
        // Empty and trailer frames do not count as progress. Keep the idle
        // deadline independent from the overall upload time limit.
        let stream = futures_util::stream::try_unfold(
            (body, &mut received, Sha256::new()),
            |(mut body, received, mut digest)| async move {
                let deadline = tokio::time::Instant::now() + BODY_TIMEOUT;
                while let Some(frame) = tokio::time::timeout_at(deadline, body.frame())
                    .await
                    .map_err(|_| io::Error::new(ErrorKind::TimedOut, "Image upload stalled"))?
                {
                    let frame = frame.map_err(|err| {
                        tracing::debug!(%err, "Failed to read image body");
                        io::Error::new(ErrorKind::InvalidData, "Image upload interrupted")
                    })?;
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    if data.is_empty() {
                        continue;
                    }
                    if data.len() as u64 > size - *received {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "Image exceeds declared size",
                        ));
                    }
                    *received += data.len() as u64;
                    digest.update(&data);
                    return Ok(Some((data, (body, received, digest))));
                }
                if *received != size {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "Image ended before declared size",
                    ));
                }
                if hex::encode(digest.finalize()) != expected {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "Image SHA-256 mismatch",
                    ));
                }
                Ok(None)
            },
        );
        let roots = if metadata.expanded_size > metadata.size {
            state.retained_image_archives(&metadata.app).await
        } else {
            Vec::new()
        };
        tako_compose::image_bundle::transfer::receive_from_releases(
            StreamReader::new(Box::pin(stream)),
            &staging,
            &metadata.app,
            &metadata.version,
            metadata.size,
            &roots,
            store.clone(),
            metadata.expanded_size,
        )
        .await
    })
    .await
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            ErrorKind::TimedOut,
            "Image upload deadline exceeded",
        ))
    });
    let pending = match body_received {
        Ok(images) => images,
        Err(err) => {
            let status = match err.kind() {
                ErrorKind::TimedOut => StatusCode::REQUEST_TIMEOUT,
                ErrorKind::InvalidData | ErrorKind::UnexpectedEof => StatusCode::BAD_REQUEST,
                _ => {
                    tracing::error!(%err, "Failed to stage release images");
                    return error(StatusCode::INTERNAL_SERVER_ERROR, "Image staging failed");
                }
            };
            return error(
                status,
                &format!("{err} ({received} of {} bytes received)", metadata.size),
            );
        }
    };
    // Hashing and decompressing layers can be expensive. Keep the upload slot
    // through verification without serializing unrelated management requests.
    let drain = state.drain_flag();
    let (staging, slot) = match tokio::task::spawn_blocking(move || {
        crate::app_command::load_release_manifest(staging.path()).map_err(|reason| {
            tracing::debug!(%reason, "Invalid release manifest");
            "Invalid release manifest".to_string()
        })?;
        pending.verify(staging.path(), &drain)?;
        Ok::<_, String>((staging, slot))
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(reason)) => return error(StatusCode::BAD_REQUEST, &reason),
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Image verification failed",
            );
        }
    };
    // Keep bucket transfers out of the management lock. No release can reference
    // these objects until the authorization recheck below succeeds.
    // Hold through the archive rename, even if the request is cancelled.
    // GC takes the exclusive side for its local inventory only.
    let root = data_dir.to_owned();
    let publication = match tokio::task::spawn_blocking(move || {
        let guard = std::fs::File::open(root)?;
        guard.lock_shared()?;
        Ok::<_, io::Error>(guard)
    })
    .await
    {
        Ok(Ok(file)) => file,
        _ => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Image inventory unavailable",
            );
        }
    };
    let indexes = staging.path().join("indexes");
    let publish = async {
        tako_compose::image_bundle::retained::private_dir(&indexes)?;
        let owner = crate::network_storage::image_owner(data_dir)?;
        tako_compose::image_bundle::retained::publish(staging.path(), &indexes, &store, &owner)
            .await
    };
    match tokio::time::timeout(timeout, publish).await {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => {
            tracing::warn!(%reason,"Image storage failed");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Image publication to network storage failed",
            );
        }
        Err(_) => {
            return error(
                StatusCode::GATEWAY_TIMEOUT,
                "Image publication to network storage timed out",
            );
        }
    }
    match tokio::spawn(async move {
        let guard = state.management_lock.clone().lock_owned().await;
        if state.is_draining() {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Server is draining");
        }
        let permissions = match recheck.await {
            Ok(permissions) => permissions,
            Err(response) => return response,
        };
        if state.is_draining() {
            return error(StatusCode::SERVICE_UNAVAILABLE, "Server is draining");
        }
        let command = Command::PrepareReleaseUpload {
            app: metadata.app.clone(),
            version: metadata.version.clone(),
        };
        if authorize_command(&state, &permissions, Some(&scope), &command).is_err() {
            return error(StatusCode::FORBIDDEN, "Image destination denied");
        }
        // Blocking publication retains both the guard and private directory if its waiter is dropped.
        tokio::task::spawn_blocking(move || {
            let _dispatch = dispatch;
            let _publication = publication;
            let _slot = slot;
            let _guard = guard;
            if confined_directory(
                &crate::release::app_root(&state.runtime_config().data_dir, &metadata.app)
                    .join("shared/logs"),
            )
            .is_err()
            {
                return error(StatusCode::BAD_REQUEST, "Invalid image release destination");
            }
            if state.is_draining() {
                return error(StatusCode::SERVICE_UNAVAILABLE, "Server is draining");
            }
            match state.store_uploaded_release_images(
                &metadata.app,
                &metadata.version,
                staging.path(),
            ) {
                Ok(plan) => json_response(StatusCode::OK, &tako_core::Response::ok(plan)),
                Err(reason) => {
                    tracing::debug!(%reason, "Image publication failed");
                    error(StatusCode::BAD_REQUEST, "Image publication failed")
                }
            }
        })
        .await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Image worker failed"))
    })
    .await
    {
        Ok(response) => response,
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Image worker failed"),
    }
}

pub(super) fn confined_directory(path: &Path) -> Result<(), ()> {
    if !path.is_absolute() {
        return Err(());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::RootDir | Component::Normal(_)) {
            return Err(());
        }
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                return Err(());
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(()),
        }
    }
    Ok(())
}

pub(super) fn confined_logs(data_dir: &Path, app: &str) -> Result<(), ()> {
    let directory = crate::release::app_root(data_dir, app).join("logs");
    confined_directory(&directory)?;
    for name in ["previous.log", "current.log"] {
        match std::fs::symlink_metadata(directory.join(name)) {
            Ok(metadata)
                if !metadata.is_file()
                    || metadata.file_type().is_symlink()
                    || metadata.nlink() != 1 =>
            {
                return Err(());
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(()),
        }
    }
    Ok(())
}
