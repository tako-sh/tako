//! Build the proxy's cold static cache from a stopped, verified image.
use crate::app_command::ReleaseManifest;
use crate::container_runtime::{ContainerEngine, remove_container, run_image_command};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncReadExt;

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
    let engine = ContainerEngine::Podman;
    let name = format!("tako-assets-{}", nanoid::nanoid!(16));
    let image = crate::container_runtime::release_image(manifest)?;
    let source = manifest
        .public_dir
        .as_deref()
        .unwrap()
        .trim_end_matches('/');
    // Supply a dummy command for images without a CMD. Never start it.
    let result = async {
        run_image_command(
            engine,
            &[
                "--runtime=crun",
                "create",
                "--pull=never",
                "--image-volume=ignore",
                "--name",
                &name,
                &image,
                "/unused",
            ],
        )
        .await?;
        let archive = copy_assets(engine, &format!("{name}:{source}/.")).await?;
        let stage = tempfile::tempdir_in(dir).map_err(|error| error.to_string())?;
        tokio::task::spawn_blocking(move || {
            extract(archive, &stage.path().join("public"))?;
            Ok::<_, io::Error>(stage)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
    }
    .await;
    remove_container(engine, &name)
        .await
        .map_err(|error| error.to_string())?;
    let stage = result?;
    crate::process_output::check_cancellation().map_err(|error| error.to_string())?;
    // Publish only the complete directory. Concurrent prepares have identical content.
    match fs::rename(stage.path(), &root) {
        Ok(()) => Ok(()),
        Err(_) if root.is_dir() => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

async fn copy_assets(engine: ContainerEngine, source: &str) -> Result<File, String> {
    let mut child = tokio::process::Command::new(engine.binary())
        .args(["cp", source, "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut input = child.stdout.take().unwrap().take(MAX_ARCHIVE + 1);
    let mut archive = tokio::fs::File::from_std(tempfile::tempfile().map_err(|e| e.to_string())?);
    let copy = async {
        let size = tokio::io::copy(&mut input, &mut archive).await?;
        if size > MAX_ARCHIVE {
            return Err(io::Error::other("Public assets exceed the 1 GiB limit"));
        }
        if !child.wait().await?.success() {
            return Err(io::Error::other(
                "Podman could not read public_dir from the image",
            ));
        }
        Ok(archive.into_std().await)
    };
    let cancelled = async {
        loop {
            if let Err(error) = crate::process_output::check_cancellation() {
                break error;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        result = tokio::time::timeout(crate::process_output::PREPARATION_TIMEOUT, copy) =>
            result.map_err(|_| "Timed out reading public assets")?.map_err(|error| error.to_string()),
        error = cancelled => Err(error.to_string()),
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
