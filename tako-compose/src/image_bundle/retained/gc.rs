//! Servers prune their own immutable manifests in the network bucket. After
//! retirement and a grace period, surviving servers can also unpin the old
//! identity's manifests. Only objects unreachable from every pin are swept.
//!
//! Object-store deletes are unconditional. Close a generation before the
//! final mark instead of relying on a timeout or an expiring distributed lock.
//! With strongly consistent PUT/LIST, either the final mark sees a publisher's
//! pin, or the publisher sees the rotation and retries in the new generation.
//! A delayed DELETE can never target a new incarnation of the same digest.
use super::*;
use std::collections::BTreeSet;

fn owner_hash(owner: &str) -> String {
    hex::encode(Sha256::digest(owner))
}

fn owner_prefix(owner: &str) -> Key {
    Key::from(format!("manifests/{}", owner_hash(owner)))
}

fn manifest_id(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// One immutable, empty object per rotation. Concurrent sweeps can close the
// same generation, but no delayed write can move the frontier backwards.
async fn current(store: &Store) -> Result<u64, String> {
    let mut markers = store.list(Some(&Key::from("generations")));
    let mut generation = 0;
    while let Some(marker) = markers.try_next().await.map_err(error)? {
        let n = marker
            .location
            .as_ref()
            .strip_prefix("generations/")
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| error("invalid generation"))?;
        generation = generation.max(n);
    }
    Ok(generation)
}

pub(super) async fn pin(store: &Store, owner: &str, image: &mut Image) -> Result<Vec<u8>, String> {
    image.generation = current(store).await?;
    loop {
        let bytes = serde_json::to_vec(image).map_err(error)?;
        if bytes.len() as u64 > MAX_INDEX {
            return Err(error("oversized index"));
        }
        let key = owner_prefix(owner).join(manifest_id(&bytes));
        store.put(&key, bytes.clone().into()).await.map_err(error)?;
        let next = current(store).await?;
        if next == image.generation {
            return Ok(bytes);
        }
        // The superseded pin never became a local archive. Normal pruning
        // also removes it if publication is cancelled here.
        store.delete(&key).await.map_err(error)?;
        image.generation = next;
    }
}

/// Read the exact sealed indexes, including pending and historical releases.
pub fn archive_pins(
    archive: &Path,
    app: &str,
    version: &str,
    pins: &mut BTreeSet<String>,
) -> Result<(), String> {
    // A missing images/ tree is valid for registry-only releases. Determine
    // the expected set from the same control metadata verified at upload.
    for id in crate::image_bundle::transfer::archive_image_ids(archive, app, version)? {
        let (_, image, _) = read_index(archive, &id)?;
        pins.insert(manifest_id(&serde_json::to_vec(&image).map_err(error)?));
    }
    Ok(())
}

fn digest_name(value: &str) -> bool {
    validate_image_id(&format!("sha256:{value}")).is_ok()
}

async fn mark(store: &Store, retired: &BTreeSet<String>) -> Result<BTreeSet<Key>, String> {
    let mut obsolete = Vec::new();
    let mut live = BTreeSet::new();
    let mut manifests = store.list(Some(&Key::from("manifests")));
    while let Some(meta) = manifests.try_next().await.map_err(error)? {
        let path = meta.location.as_ref();
        let (owner, id) = path
            .strip_prefix("manifests/")
            .and_then(|p| p.split_once('/'))
            .ok_or_else(|| error("invalid manifest key"))?;
        if !digest_name(owner) || !digest_name(id) || meta.size > MAX_INDEX {
            return Err(error("invalid manifest"));
        }
        if retired.contains(owner) {
            obsolete.push(meta.location);
            continue;
        }
        let object = store.get(&meta.location).await.map_err(error)?;
        if object.meta.size != meta.size {
            return Err(error("manifest size changed"));
        }
        let bytes = object.bytes().await.map_err(error)?;
        if manifest_id(&bytes) != id {
            return Err(error("manifest digest mismatch"));
        }
        let image: Image = serde_json::from_slice(&bytes).map_err(error)?;
        validate_index(&image)?;
        live.insert(blob_key(image.generation, &image.metadata_digest)?);
        for pin in image.layers {
            live.insert(blob_key(image.generation, &pin.digest)?);
        }
    }
    // Finish listing and validating all surviving pins before deleting any
    // retired manifests. On failure the next pass rediscovers the remainder.
    for pin in obsolete {
        store.delete(&pin).await.map_err(error)?;
    }
    Ok(live)
}

async fn sweep(store: &Store, generation: u64, mut live: BTreeSet<Key>) -> Result<usize, String> {
    let mut blobs = store.list(Some(&Key::from("blobs/sha256")));
    let mut garbage = vec![];
    let mut rotate = false;
    while let Some(meta) = blobs.try_next().await.map_err(error)? {
        let Some((number, digest)) = meta
            .location
            .as_ref()
            .strip_prefix("blobs/sha256/")
            .and_then(|s| s.split_once('/'))
        else {
            continue;
        };
        let Ok(n) = number.parse::<u64>() else {
            continue;
        };
        if n > generation
            || !digest_name(digest)
            || n.to_string() != number
            || live.contains(&meta.location)
        {
            continue;
        }
        rotate |= n == generation;
        garbage.push(meta.location);
    }
    if rotate {
        let next = generation
            .checked_add(1)
            .ok_or("Image generation exhausted")?;
        store
            .put(&Key::from(format!("generations/{next}")), Vec::new().into())
            .await
            .map_err(error)?;
        live = mark(store, &BTreeSet::new()).await?;
    }
    let mut deleted = 0;
    for key in garbage {
        if !live.contains(&key) {
            store.delete(&key).await.map_err(error)?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Snapshot the owner's remote names *before* reading disk. The inventory
/// callback must exclude concurrent publication through the archive rename.
/// New pins have unique names, so no network request needs the local lock.
pub async fn collect(
    store: &Store,
    owner: &str,
    retired_owners: &[String],
    inventory: impl AsyncFnOnce() -> Result<BTreeSet<String>, String>,
) -> Result<usize, String> {
    if retired_owners.iter().any(|id| id == owner) {
        return Err(error("cannot retire the local image owner"));
    }
    let retired = retired_owners.iter().map(|id| owner_hash(id)).collect();
    let prefix = owner_prefix(owner);
    let remote: Vec<_> = store
        .list(Some(&prefix))
        .try_collect()
        .await
        .map_err(error)?;
    let local = inventory().await?;
    let mut stale = vec![];
    let mut missing = local;
    for meta in remote {
        let id = meta.location.filename().ok_or("Missing manifest ID")?;
        if !digest_name(id) || meta.location != prefix.clone().join(id.to_owned()) {
            return Err(error("invalid server manifest key"));
        }
        if !missing.remove(id) {
            stale.push(meta.location);
        }
    }
    if !missing.is_empty() {
        return Err(error("incomplete manifest inventory"));
    }
    for key in stale {
        store.delete(&key).await.map_err(error)?;
    }
    let generation = current(store).await?;
    sweep(store, generation, mark(store, &retired).await?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rotation_rechecks_a_shared_layer_pinned_after_the_first_mark() {
        let store: Store = Arc::new(object_store::memory::InMemory::new());
        let source = tempfile::tempdir().unwrap();
        let (id, bytes) = super::super::tests::upload(source.path(), &[super::super::tests::RAW]);
        let target = tempfile::tempdir().unwrap();
        let first = mark(&store, &BTreeSet::new()).await.unwrap();
        publish(source.path(), target.path(), &store, "b")
            .await
            .unwrap();
        // The collector now sees candidate objects absent from its snapshot.
        assert_eq!(sweep(&store, 0, first).await.unwrap(), 0);
        assert_eq!(current(&store).await.unwrap(), 1);
        let file = reconstruct(target.path(), &id, &store).await.unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
    }
}
