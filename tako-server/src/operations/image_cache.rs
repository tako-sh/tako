//! Warm missing local builds from verified network peers. A cache pin is
//! never a deployment, an authorization to run code, or a rollback target.
use super::release_images::release_disk_pressure;
use crate::{ServerState, native_proxy::NativeProxy, release};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tako_broker::{ActiveImage, PeerMap, Result};
use tako_compose::image_bundle::{host_platform, retained, transfer, validate_image_id};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    task::JoinSet,
    time::{sleep, timeout},
};

const PORT: u16 = 9858;
const TRANSFER: Duration = Duration::from_secs(300);

impl ServerState {
    pub(crate) fn start_image_cache(self: &Arc<Self>, id: u64, proxy: Arc<NativeProxy>) {
        let Ok(platform) = host_platform() else {
            return;
        };
        let cache = Arc::new(Cache {
            id,
            platform,
            root: proxy.image_cache_dir(),
            proxy,
            state: self.clone(),
        });
        tokio::spawn(async move {
            tokio::select! {
                _ = cache.state.databases.brokers.stopped() => {}
                _ = cache.listen() => {}
                _ = cache.reconcile() => {}
            }
        });
    }

    // Both the initial layer offer and the upload receiver must use the same
    // app-scoped inventory. A concurrent eviction falls back to a full upload.
    pub(super) fn peer_image_archives(&self, app: &str) -> Vec<PathBuf> {
        let Some(proxy) = self.native_services.get().and_then(|p| p.upgrade()) else {
            return Vec::new();
        };
        let images = host_platform()
            .ok()
            .and_then(|platform| self.databases.brokers.active_images(platform))
            .unwrap_or_default();
        roots_for_app(&proxy.image_cache_dir(), &images, app)
    }
}

fn roots_for_app(root: &Path, images: &[ActiveImage], app: &str) -> Vec<PathBuf> {
    images
        .iter()
        .filter(|image| image.app == app)
        .filter_map(|image| validate_image_id(&image.digest).ok())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|hex| root.join(hex))
        .filter(|path| path.symlink_metadata().is_ok_and(|m| m.is_dir()))
        .collect()
}

struct Cache {
    id: u64,
    platform: &'static str,
    root: PathBuf,
    proxy: Arc<NativeProxy>,
    state: Arc<ServerState>,
}

impl Cache {
    fn view(&self) -> Option<(PeerMap, Vec<ActiveImage>)> {
        let mut peers = self.proxy.broker_peers().peers;
        if peers.remove(&self.id)? != self.proxy.address {
            return None;
        }
        let mut images = self.state.databases.brokers.active_images(self.platform)?;
        images.retain(|i| i.server == self.id || peers.contains_key(&i.server));
        Some((peers, images))
    }

    // Dedicated WireGuard listener. Slow transfers never consume consensus
    // transport permits, frame budgets or a position in the Raft queue.
    async fn listen(self: &Arc<Self>) {
        let mut serving = JoinSet::new();
        loop {
            match TcpListener::bind((self.proxy.address, PORT)).await {
                Ok(listener) => loop {
                    tokio::select! {
                        _ = serving.join_next(), if !serving.is_empty() => {}
                        accepted = listener.accept() => {
                            let Ok((stream, peer)) = accepted else { break };
                            if serving.len() >= 2 || peer.ip() == self.proxy.address
                                || !self.proxy.broker_peers().peers.values().any(|ip| *ip == peer.ip()) {
                                continue;
                            }
                            let cache = self.clone();
                            serving.spawn(async move {
                                if let Ok(Err(error)) = timeout(TRANSFER, cache.serve(stream, peer.ip())).await {
                                    tracing::debug!(%error, "Peer image unavailable");
                                }
                            });
                        }
                    }
                },
                Err(error) => tracing::debug!(%error, "Waiting for private image interface"),
            }
            sleep(Duration::from_secs(5)).await;
        }
    }

    async fn serve(&self, mut stream: TcpStream, from: IpAddr) -> Result<()> {
        // Request one config digest. The caller never supplies a path.
        let mut bytes = [0; 32];
        timeout(Duration::from_secs(3), stream.read_exact(&mut bytes)).await??;
        let (peers, images) = self.view().ok_or("catalog not ready")?;
        if !peers.values().any(|ip| *ip == from) {
            return Err("unknown peer".into());
        }
        let digest = format!("sha256:{}", hex::encode(bytes));
        let data = self.state.runtime.data_dir.clone();
        let root = self.root.clone();
        let id = self.id;
        let (path, digest) = tokio::task::spawn_blocking(move || {
            source(&data, &root, &images, id, &digest).map(|path| (path, digest))
        })
        .await?
        .ok_or("image is not available")?;
        retained::send_image(&path, &digest, &mut stream).await?;
        Ok(())
    }

    async fn reconcile(&self) {
        loop {
            if let Err(error) = self.sync().await {
                tracing::warn!(%error, "Image cache refresh failed");
            }
            sleep(Duration::from_secs(30)).await;
        }
    }

    async fn sync(&self) -> Result<()> {
        let Some((peers, images)) = self.view() else {
            return Ok(());
        };
        let data = &self.state.runtime.data_dir;
        // Release disposable pins below 15% free. Only warm the cache again
        // above the normal release cleanup recovery threshold (20%).
        let wanted = if release_disk_pressure(crate::host_stats::disk_stats(data), false) {
            BTreeMap::new()
        } else {
            missing_from_local_archives(&images, self.id)
        };
        if wanted.is_empty() && !self.root.exists() {
            return Ok(());
        }
        let dir = retained::private_dir(&self.root)?;
        // An agent handoff may briefly leave two agents alive.
        dir.try_lock()?;
        let root = self.root.clone();
        let keep = wanted
            .keys()
            .map(|digest| validate_image_id(digest).map(str::to_owned))
            .collect::<std::result::Result<_, _>>()?;
        if tokio::task::spawn_blocking(move || prune(&root, &keep)).await?? {
            self.state.request_image_gc();
        }
        for (digest, owners) in wanted {
            let hex = validate_image_id(digest)?;
            let target = self.root.join(hex);
            if target.is_dir() {
                continue;
            }
            // Allow for the incoming archive and the verified layer pins.
            let disk = crate::host_stats::disk_stats(data);
            if disk
                .as_ref()
                .is_none_or(|d| d.available_bytes < 2 * tako_core::MAX_RELEASE_IMAGES_BYTES)
                || release_disk_pressure(disk, true)
            {
                break;
            }
            let mut sources: Vec<_> = peers.iter().collect();
            sources.sort_by_key(|(id, _)| !owners.contains(id));
            for (&server, &ip) in sources {
                let Some((live, current)) = self.view() else {
                    return Ok(());
                };
                if live.get(&server) != Some(&ip) || !current.iter().any(|i| i.digest == digest) {
                    continue;
                }
                let result = timeout(
                    TRANSFER,
                    fetch(
                        self.proxy.address.into(),
                        (ip, PORT).into(),
                        digest,
                        &self.root,
                        &data.join("image-store"),
                    ),
                )
                .await;
                let Ok(Ok(tmp)) = result else {
                    tracing::debug!(%digest, server, ?result, "Trying next image source");
                    continue;
                };
                let Some((live, current)) = self.view() else {
                    return Ok(());
                };
                if live.get(&server) == Some(&ip) && current.iter().any(|i| i.digest == digest) {
                    fs::rename(tmp.path(), &target)?;
                    dir.sync_all()?;
                    tracing::info!(%digest, server, "Cached network image");
                }
                break;
            }
        }
        Ok(())
    }
}

fn missing_from_local_archives(images: &[ActiveImage], id: u64) -> BTreeMap<&str, BTreeSet<u64>> {
    let mut wanted = BTreeMap::<&str, BTreeSet<_>>::new();
    for image in images {
        wanted
            .entry(&image.digest)
            .or_default()
            .insert(image.server);
    }
    wanted.retain(|_, owners| !owners.contains(&id));
    wanted
}

fn source(
    data: &Path,
    cache: &Path,
    images: &[ActiveImage],
    id: u64,
    digest: &str,
) -> Option<PathBuf> {
    let hex = validate_image_id(digest).ok()?;
    let mut matching = images.iter().filter(|i| i.digest == digest).peekable();
    matching.peek()?;
    matching
        .filter(|image| image.server == id)
        .find_map(|image| archive_for(data, image))
        .or_else(|| {
            let path = cache.join(hex);
            path.symlink_metadata().ok()?.is_dir().then_some(path)
        })
}

// A concurrently removed archive must not hide another copy of the same build.
fn archive_for(data: &Path, image: &ActiveImage) -> Option<PathBuf> {
    release::validate_app_name(&image.app).ok()?;
    release::validate_release_version(&image.version).ok()?;
    let relative = Path::new("apps")
        .join(&image.app)
        .join("archives")
        .join(&image.version);
    release::validate_managed_directories(data, &relative).ok()?;
    let archive = data.join(relative);
    let manifest = archive.join("app.json");
    let meta = manifest.symlink_metadata().ok()?;
    (meta.is_file()
        && meta.len() <= transfer::MAX_CONTROL_BYTES
        && hex::encode(Sha256::digest(fs::read(manifest).ok()?)) == image.manifest_sha256)
        .then_some(archive)
}

async fn fetch(
    src: IpAddr,
    dst: SocketAddr,
    digest: &str,
    cache: &Path,
    store: &Path,
) -> Result<tempfile::TempDir> {
    let mut request = [0; 32];
    hex::decode_to_slice(validate_image_id(digest)?, &mut request)?;
    let socket = if src.is_ipv6() {
        TcpSocket::new_v6()?
    } else {
        TcpSocket::new_v4()?
    };
    socket.bind((src, 0).into())?;
    let mut stream = timeout(Duration::from_secs(3), socket.connect(dst)).await??;
    stream.write_all(&request).await?;
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(cache)?;
    retained::receive_image(&mut stream, digest, tmp.path(), store).await?;
    Ok(tmp)
}

fn prune(root: &Path, keep: &BTreeSet<String>) -> std::io::Result<bool> {
    let mut changed = false;
    for entry in root.read_dir()? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && !keep.contains(entry.file_name().to_string_lossy().as_ref())
        {
            fs::remove_dir_all(entry.path())?;
            changed = true;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests;
