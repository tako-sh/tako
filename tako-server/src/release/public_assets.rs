//! Build the proxy's cold static cache from a stopped, verified image.
use crate::app_command::ReleaseManifest;

use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};

const MAX_ARCHIVE: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;

pub(super) fn cache_root(
    dir: &Path,
    manifest: &ReleaseManifest,
) -> Result<Option<PathBuf>, String> {
    if manifest.public_dir.is_none() {
        return Ok(None);
    }
    let digest = tako_compose::image_bundle::validate_image_id(
        manifest
            .container_image_id
            .as_deref()
            .or_else(|| {
                manifest
                    .container_image
                    .as_deref()?
                    .rsplit_once('@')
                    .map(|(_, id)| id)
            })
            .ok_or("Static cache requires a verified image ID or registry digest")?,
    )?;
    Ok(Some(dir.join(format!(".static-{digest}"))))
}

pub(super) async fn prepare(dir: &Path, manifest: &ReleaseManifest) -> Result<(), String> {
    let Some(root) = cache_root(dir, manifest)? else {
        return Ok(());
    };
    if root.is_dir() {
        return Ok(());
    }
    let image = crate::container_runtime::release_image(manifest)?;
    let source = manifest
        .public_dir
        .as_deref()
        .unwrap()
        .trim_end_matches('/');
    let archive = tokio::time::timeout(
        crate::process_output::PREPARATION_TIMEOUT,
        tako_oci::client::copy_assets(&image, source),
    )
    .await
    .map_err(|_| "Timed out reading public assets")??;
    let stage = tempfile::tempdir_in(dir).map_err(|error| error.to_string())?;
    let stage = tokio::task::spawn_blocking(move || {
        extract(archive, &stage.path().join("public"))?;
        Ok::<_, io::Error>(stage)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    crate::process_output::check_cancellation().map_err(|error| error.to_string())?;
    // Publish only the complete directory. Concurrent prepares have identical content.
    match fs::rename(stage.path(), &root) {
        Ok(()) => Ok(()),
        Err(_) if root.is_dir() => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn extract(mut source: File, root: &Path) -> io::Result<()> {
    source.rewind()?;
    fs::create_dir(root)?;
    let mut remaining = MAX_ARCHIVE;
    for (index, item) in tar::Archive::new(source).entries()?.enumerate() {
        let mut entry = item?;
        let path = entry.path()?;
        if index >= MAX_ENTRIES
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(io::Error::other(
                "Unsafe or excessive static archive entries",
            ));
        }
        let target = root.join(path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(&target)?;
        } else if kind.is_file() {
            let size = entry.size();
            remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| io::Error::other("Static assets too large"))?;
            fs::create_dir_all(target.parent().unwrap())?;
            let mut file = File::create_new(&target)?;
            if io::copy(&mut entry.by_ref().take(size), &mut file)? != size {
                return Err(io::Error::other("Truncated public asset"));
            }
            let mut permissions = file.metadata()?.permissions();
            permissions.set_readonly(true);
            file.set_permissions(permissions)?;
        } else {
            return Err(io::Error::other(
                "Links and special files are not permitted in public assets",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(path: &[u8], kind: tar::EntryType) -> File {
        let mut archive = tar::Builder::new(tempfile::tempfile().unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.as_mut_bytes()[..path.len()].copy_from_slice(path);
        header.set_size(3);
        header.set_cksum();
        archive.append(&header, &b"abc"[..]).unwrap();
        archive.into_inner().unwrap()
    }

    #[test]
    fn extracts_regular_files_read_only_and_rejects_escapes_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("public");
        extract(archive(b"./css/main.css", tar::EntryType::Regular), &root).unwrap();
        let file = root.join("css/main.css");
        assert_eq!(fs::read(&file).unwrap(), b"abc");
        assert!(file.metadata().unwrap().permissions().readonly());
        for (index, (path, kind)) in [
            (b"../bad".as_slice(), tar::EntryType::Regular),
            (b"/abs", tar::EntryType::Regular),
            (b"link", tar::EntryType::Symlink),
            (b"hard", tar::EntryType::Link),
            (b"pipe", tar::EntryType::Fifo),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(extract(archive(path, kind), &dir.path().join(index.to_string())).is_err());
        }
        assert!(!dir.path().join("bad").exists());
    }
}
