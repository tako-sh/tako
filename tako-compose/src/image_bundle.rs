//! Portable, tag-free archives for one platform-specific container image.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::process_output::{self, StdoutMode};
pub mod retained;
pub mod transfer;

const IMAGE_COMMAND_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 4096;
const MAX_IMAGE_LAYERS: usize = 1024;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerImage {
    config: PathBuf,
    #[serde(deserialize_with = "docker_layers")]
    layers: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct BundledImage {
    config: PathBuf,
    repo_tags: Vec<String>,
    layers: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct ImageConfig {
    os: String,
    architecture: String,
    rootfs: ImageRootFs,
}

#[derive(Deserialize)]
struct ImageRootFs {
    #[serde(deserialize_with = "docker_layers")]
    diff_ids: Vec<String>,
}

// Docker serializes both layer lists as null for a filesystem-free scratch image.
fn docker_layers<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(de)?.unwrap_or_default())
}

/// Validate a full, canonical OCI config ID and return its filename component.
pub fn validate_image_id(id: &str) -> Result<&str, String> {
    let digest = id.strip_prefix("sha256:").unwrap_or_default();
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("Expected a full sha256 container image ID".into());
    }
    Ok(digest)
}

/// Check the API used by Docker's platform-specific image save before starting a build.
pub async fn check_export_support() -> Result<(), String> {
    let mut command = crate::docker_command();
    command.args([
        "version",
        "--format",
        "{{.Client.APIVersion}} {{.Server.APIVersion}}",
    ]);
    let output = run(command, "Check deploy builder Docker API").await?;
    validate_export_versions(output.trim())
}

fn validate_export_versions(output: &str) -> Result<(), String> {
    let (client, server) = output
        .split_once(' ')
        .ok_or("Docker did not report client and server API versions")?;
    for (name, version) in [("client", client), ("server", server)] {
        let parsed = version.split_once('.').and_then(|(major, minor)| {
            Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
        });
        match parsed {
            Some(api) if api >= (1, 48) => {}
            Some(_) => {
                return Err(format!(
                    "Building release images requires Docker API 1.48 or newer on the deploy machine. Docker {name} reports {version}."
                ));
            }
            None => return Err(format!("Invalid Docker {name} API version '{version}'")),
        }
    }
    Ok(())
}

/// Build on the deploy client's selected builder. Loading a single-platform
/// result also works with Docker's classic image store, which cannot export a
/// Docker tar directly from the default Buildx driver.
pub async fn build_dockerfile(
    context: &Path,
    file: &str,
    platform: &str,
    staging: &Path,
) -> Result<String, String> {
    let attempt = tempfile::tempdir().map_err(|e| e.to_string())?;
    let tag = format!(
        "tako-build:{}",
        crate::digest(&attempt.path().to_string_lossy())
    );
    let mut build = crate::docker_command();
    build
        .current_dir(context)
        .args([
            "buildx",
            "build",
            "--platform",
            platform,
            "--provenance=false",
            "--load",
            "--tag",
            &tag,
            "--file",
            file,
            ".",
        ])
        .process_group(0)
        .kill_on_drop(true);
    let result = async {
        crate::engine_output(build, Duration::from_secs(1800))
            .await
            .map_err(|error| format!("Build Dockerfile for {platform}: {error}"))?;
        let id = local_image_id(&tag).await?;
        export_image_by_id(&id, platform, staging).await
    }
    .await;
    let mut remove = crate::docker_command();
    remove.args(["image", "rm", "--", &tag]);
    let _ = crate::engine_output(remove, Duration::from_secs(30)).await;
    result
}

/// Resolve a local Docker reference to its storage ID, which can name an image
/// index. The platform-specific config ID is determined when exporting.
pub async fn local_image_id(reference: &str) -> Result<String, String> {
    let mut inspect = crate::docker_command();
    inspect.args(["image", "inspect", "--format", "{{.Id}}", "--", reference]);
    let output = run(inspect, "inspect container image").await?;
    let id = output.trim();
    validate_image_id(id)?;
    Ok(id.to_owned())
}

/// Export a previously resolved storage ID and return its platform-specific config ID.
pub async fn export_image_by_id(
    engine_id: &str,
    platform: &str,
    staging: &Path,
) -> Result<String, String> {
    validate_image_id(engine_id)?;
    let raw = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    let mut save = crate::docker_command();
    save.args(["image", "save", "--platform", platform, "--output"])
        .arg(raw.path())
        .arg("--")
        .arg(engine_id);
    run(save, "save container image").await?;

    let staging = staging.to_owned();
    let platform = platform.to_owned();
    let cancel = process_output::cancellation_flag();
    tokio::task::spawn_blocking(move || {
        let source = File::open(raw.path()).map_err(archive_error)?;
        stage_archive_inner(&source, &platform, &staging, cancel.as_deref())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Stage one platform-specific Docker image archive and return its config ID.
pub fn stage_archive(input: &Path, platform: &str, staging: &Path) -> Result<String, String> {
    let source = File::open(input).map_err(archive_error)?;
    stage_archive_inner(&source, platform, staging, None)
}

fn stage_archive_inner(
    source: &File,
    platform: &str,
    staging: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    let parts = archive_members(source, false, cancel)?;
    let [image]: [DockerImage; 1] =
        serde_json::from_slice(&metadata(source, &parts, Path::new("manifest.json"))?)
            .map_err(|error| format!("Expected Docker to save one image: {error}"))?;
    let config_bytes = metadata(source, &parts, &image.config)?;
    let id = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
    let config = read_config(&config_bytes, &id, platform)?;
    if config.rootfs.diff_ids.len() != image.layers.len() {
        return Err("Image config and Docker archive disagree on the layer count".into());
    }
    let images = staging.join("images");
    std::fs::create_dir_all(&images).map_err(|error| error.to_string())?;
    let target = images.join(format!("{}.tar", validate_image_id(&id)?));
    if target.is_file() {
        return Ok(id);
    }
    let sanitized = tempfile::NamedTempFile::new_in(images).map_err(|error| error.to_string())?;
    write_bundle(
        source,
        &parts,
        image,
        (&config_bytes, &config.rootfs.diff_ids),
        sanitized.as_file(),
        cancel,
    )?;
    match sanitized.persist_noclobber(target) {
        Ok(_) => Ok(id),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(id),
        Err(error) => Err(error.error.to_string()),
    }
}

fn host_platform() -> Result<&'static str, String> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("linux/amd64"),
        "aarch64" => Ok("linux/arm64"),
        arch => Err(format!("Unsupported container image architecture '{arch}'")),
    }
}

/// Verify and load a bundled image, returning the engine's immutable image ID.
pub async fn import_image(release: &Path, id: &str) -> Result<String, String> {
    validate_image_id(id)?;
    let platform = host_platform()?;
    let already_loaded = inspect_image(id, platform)
        .await
        .is_ok_and(|actual| actual == id);
    let release = release.to_owned();
    let expected_id = id.to_owned();
    let cancel = process_output::cancellation_flag();
    let staged = tokio::task::spawn_blocking(move || {
        check_cancellation(cancel.as_deref())?;
        let mut staged = tempfile::NamedTempFile::new().map_err(archive_error)?;
        retained::reconstruct(&release, &expected_id, staged.as_file_mut())?;
        // Load the precise bytes that passed verification even if the
        // release is concurrently pruned or replaced during rollback.
        verify_bundle(
            staged.as_file(),
            &expected_id,
            platform,
            MAX_IMAGE_BYTES,
            cancel.as_deref(),
        )?;
        Ok::<_, String>((!already_loaded).then_some(staged))
    })
    .await
    .map_err(|error| error.to_string())??;
    let Some(staged) = staged else {
        return Ok(id.to_owned());
    };
    let mut load = podman();
    load.args(["image", "load", "--input"]).arg(staged.path());
    run(load, "load bundled container image").await?;
    let actual = inspect_image(id, platform).await?;
    if actual != id {
        return Err("Loaded container image does not match its config ID".into());
    }
    Ok(actual)
}

fn open_archive(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(archive_error)?;
    if !file.metadata().map_err(archive_error)?.is_file() {
        return Err("Bundled image path is not a regular archive".into());
    }
    Ok(file)
}

fn podman() -> Command {
    let mut command = Command::new("podman");
    command.process_group(0).kill_on_drop(true);
    command
}

async fn inspect_image(reference: &str, platform: &str) -> Result<String, String> {
    let mut command = podman();
    command.args([
        "image",
        "inspect",
        "--format",
        "{{.Id}} {{.Os}}/{{.Architecture}}",
        "--",
        reference,
    ]);
    let output = run(command, "inspect container image").await?;
    let mut fields = output.split_whitespace();
    let id = fields.next().ok_or("Container image ID is missing")?;
    let id = if id.starts_with("sha256:") {
        id.to_owned()
    } else {
        format!("sha256:{id}")
    };
    validate_image_id(&id)?;
    if fields.next() != Some(platform) || fields.next().is_some() {
        return Err(format!(
            "Container image does not match platform '{platform}'"
        ));
    }
    Ok(id)
}

async fn run(mut command: Command, label: &str) -> Result<String, String> {
    process_output::check_cancellation().map_err(|error| error.to_string())?;
    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("{label}: {error}"))?;
    let output = process_output::capture(child, Some(IMAGE_COMMAND_TIMEOUT), StdoutMode::Tail)
        .await
        .map_err(|error| format!("{label}: {error}"))?;
    if !output.status.is_some_and(|status| status.success()) {
        return Err(format!(
            "{label} failed or timed out: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn check_cancellation(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err("Server drain cancelled container image preparation".into());
    }
    Ok(())
}

struct CancellableReader<'a, R> {
    inner: R,
    cancel: Option<&'a AtomicBool>,
}

impl<R: Read> Read for CancellableReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_cancellation(self.cancel).map_err(io::Error::other)?;
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for CancellableReader<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        check_cancellation(self.cancel).map_err(io::Error::other)?;
        self.inner.seek(pos)
    }
}

fn archive_error(error: std::io::Error) -> String {
    format!("Read container image archive: {error}")
}

fn archive_members(
    mut file: &File,
    strict: bool,
    cancel: Option<&AtomicBool>,
) -> Result<BTreeMap<PathBuf, (u64, u64)>, String> {
    file.rewind().map_err(archive_error)?;
    let length = file.metadata().map_err(archive_error)?.len();
    if length > MAX_IMAGE_BYTES {
        return Err("Container image archive exceeds the size limit".into());
    }
    let mut archive = tar::Archive::new(CancellableReader {
        inner: file,
        cancel,
    });
    archive.set_ignore_zeros(true);
    let mut files = BTreeMap::new();
    let mut next_header = 0;
    for (count, member) in archive
        .entries_with_seek()
        .map_err(archive_error)?
        .raw(strict)
        .enumerate()
    {
        if count >= MAX_ARCHIVE_ENTRIES {
            return Err("Container image archive contains too many entries".into());
        }
        let member = member.map_err(archive_error)?;
        if member
            .raw_file_position()
            .checked_add(member.size())
            .is_none_or(|end| end > length)
        {
            return Err("Container image archive contains a truncated member".into());
        }
        if strict {
            // The image writer emits contiguous regular entries and exactly
            // two zero blocks at EOF. Neither gaps nor trailing bytes may
            // smuggle additional payloads through an otherwise valid image.
            use std::os::unix::fs::FileExt;
            if member.raw_file_position() != next_header + 512 {
                return Err("Unexpected gap between bundled image members".into());
            }
            let end = member.raw_file_position() + member.size();
            next_header = end.next_multiple_of(512);
            let mut padding = [0; 512];
            file.read_exact_at(&mut padding[..(next_header - end) as usize], end)
                .map_err(archive_error)?;
            if padding != [0; 512] {
                return Err("Unexpected data in bundled image padding".into());
            }
        }
        if member.header().entry_type().is_dir() && !strict {
            continue;
        }
        if !member.header().entry_type().is_file() {
            return Err("Container image archive contains a non-regular member".into());
        }
        let path = member.path().map_err(archive_error)?.into_owned();
        if !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err("Container image archive contains an invalid member path".into());
        }
        if files
            .insert(path, (member.raw_file_position(), member.size()))
            .is_some()
        {
            return Err("Container image archive contains a duplicate member".into());
        }
    }
    if strict && length != next_header + 1024 {
        return Err("Invalid bundled image end or trailing payload".into());
    }
    Ok(files)
}

fn open_member<'a>(
    file: &'a File,
    parts: &BTreeMap<PathBuf, (u64, u64)>,
    name: &Path,
) -> Result<std::io::Take<&'a File>, String> {
    let (position, size) = parts
        .get(name)
        .copied()
        .ok_or_else(|| format!("Container image archive is missing '{}'", name.display()))?;
    let mut file = file;
    file.seek(SeekFrom::Start(position))
        .map_err(archive_error)?;
    Ok(file.take(size))
}

fn metadata(
    file: &File,
    parts: &BTreeMap<PathBuf, (u64, u64)>,
    path: &Path,
) -> Result<Vec<u8>, String> {
    let mut member = open_member(file, parts, path)?;
    if member.limit() > MAX_METADATA_BYTES {
        return Err("Container image metadata exceeds the size limit".into());
    }
    let mut bytes = Vec::new();
    member.read_to_end(&mut bytes).map_err(archive_error)?;
    if member.limit() != 0 {
        return Err("Container image metadata is truncated".into());
    }
    Ok(bytes)
}

fn read_config(bytes: &[u8], id: &str, platform: &str) -> Result<ImageConfig, String> {
    if hex::encode(Sha256::digest(bytes)) != validate_image_id(id)? {
        return Err("Container image config digest does not match its release ID".into());
    }
    let config: ImageConfig = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if format!("{}/{}", config.os, config.architecture) != platform {
        return Err(format!(
            "Container image does not match platform '{platform}'"
        ));
    }
    if config.rootfs.diff_ids.len() > MAX_IMAGE_LAYERS {
        return Err("Container image contains too many layers".into());
    }
    for id in &config.rootfs.diff_ids {
        validate_image_id(id)?;
    }
    Ok(config)
}

fn manifest_for_layers(count: usize) -> BundledImage {
    BundledImage {
        config: "config.json".into(),
        repo_tags: Vec::new(),
        layers: (0..count)
            .map(|index| format!("layers/{index}.tar").into())
            .collect(),
    }
}

fn append(
    tar: &mut tar::Builder<&File>,
    name: &Path,
    len: u64,
    data: impl Read,
) -> Result<(), String> {
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(len);
    tar.append_data(&mut header, name, data)
        .map_err(|error| format!("Write bundled image: {error}"))
}

fn write_bundle(
    source: &File,
    parts: &BTreeMap<PathBuf, (u64, u64)>,
    image: DockerImage,
    (config_bytes, diff_ids): (&[u8], &[String]),
    destination: &File,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let manifest = manifest_for_layers(image.layers.len());
    let manifest_bytes = serde_json::to_vec(&[&manifest]).map_err(|error| error.to_string())?;
    let mut tar = tar::Builder::new(destination);
    // Reserve the two end blocks, and each fixed-size entry header and padding.
    let mut remaining = MAX_IMAGE_BYTES - 1024;
    for size in [manifest_bytes.len(), config_bytes.len()] {
        reserve_tar_entry(&mut remaining, size as u64)?;
    }
    append(
        &mut tar,
        Path::new("manifest.json"),
        manifest_bytes.len() as u64,
        manifest_bytes.as_slice(),
    )?;
    append(
        &mut tar,
        &manifest.config,
        config_bytes.len() as u64,
        config_bytes,
    )?;
    // Docker saves can contain raw, gzip or Zstd layers. Normalize each
    // separately, preserving the uncompressed OCI diff IDs. Backfill each
    // tar header so even large layers need no intermediate file or buffer.
    let mut expanded = MAX_IMAGE_BYTES;
    for ((source_path, dest_path), expected) in
        image.layers.iter().zip(&manifest.layers).zip(diff_ids)
    {
        check_cancellation(cancel)?;
        let layer = BufReader::new(CancellableReader {
            inner: open_member(source, parts, source_path)?,
            cancel,
        });
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        let entry = tar
            .append_writer(&mut header, dest_path)
            .map_err(archive_error)?;
        let mut encoder = zstd::stream::write::Encoder::new(entry, 3).map_err(archive_error)?;
        let actual = copy_layer(layer, &mut expanded, cancel, &mut encoder)?;
        if actual != validate_image_id(expected)? {
            return Err(format!(
                "Container image layer '{}' failed digest verification",
                source_path.display()
            ));
        }
        encoder
            .finish()
            .map_err(archive_error)?
            .finish()
            .map_err(archive_error)?;
        reserve_tar_entry(&mut remaining, header.size().map_err(archive_error)?)?;
    }
    tar.finish().map_err(|error| error.to_string())
}

fn reserve_tar_entry(remaining: &mut u64, size: u64) -> Result<(), String> {
    let padded = 512 + size.div_ceil(512) * 512;
    *remaining = remaining
        .checked_sub(padded)
        .ok_or("Container image archive exceeds the size limit")?;
    Ok(())
}

fn verify_bundle(
    file: &File,
    expected_id: &str,
    platform: &str,
    mut remaining: u64,
    cancel: Option<&AtomicBool>,
) -> Result<u64, String> {
    let parts = archive_members(file, true, cancel)?;
    let [image]: [BundledImage; 1] =
        serde_json::from_slice(&metadata(file, &parts, Path::new("manifest.json"))?)
            .map_err(|error| format!("Expected one bundled image: {error}"))?;
    if image.layers.len() > MAX_IMAGE_LAYERS {
        return Err("Container image contains too many layers".into());
    }
    let policy = manifest_for_layers(image.layers.len());
    if image.config != policy.config || !image.repo_tags.is_empty() || image.layers != policy.layers
    {
        return Err("Container image archive has unexpected paths or image tags".into());
    }
    let expected_files: BTreeSet<_> = [Path::new("manifest.json"), policy.config.as_path()]
        .into_iter()
        .chain(policy.layers.iter().map(PathBuf::as_path))
        .collect();
    if expected_files
        .into_iter()
        .ne(parts.keys().map(PathBuf::as_path))
    {
        // Keys and expected members must be exactly the same, including count.
        return Err("Container image archive has unexpected members".into());
    }
    let config = read_config(
        &metadata(file, &parts, &policy.config)?,
        expected_id,
        platform,
    )?;
    if config.rootfs.diff_ids.len() != policy.layers.len() {
        return Err("Image config and archive disagree on the layer count".into());
    }
    for (path, expected) in policy.layers.iter().zip(&config.rootfs.diff_ids) {
        let source = BufReader::new(CancellableReader {
            inner: open_member(file, &parts, path)?,
            cancel,
        });
        let actual = copy_layer(source, &mut remaining, cancel, io::sink())?;
        if actual != validate_image_id(expected)? {
            return Err(format!(
                "Container image layer '{}' failed digest verification",
                path.display()
            ));
        }
    }
    Ok(remaining)
}

fn copy_layer(
    mut source: impl BufRead,
    remaining: &mut u64,
    cancel: Option<&AtomicBool>,
    mut destination: impl io::Write,
) -> Result<String, String> {
    let prefix = source.fill_buf().map_err(archive_error)?;
    let mut unpacked: Box<dyn Read + '_> = if prefix.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::bufread::MultiGzDecoder::new(source))
    } else if prefix.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let mut decoder =
            zstd::stream::read::Decoder::with_buffer(source).map_err(archive_error)?;
        decoder.window_log_max(27).map_err(archive_error)?;
        Box::new(decoder)
    } else {
        Box::new(source)
    };
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancellation(cancel)?;
        let request = (buffer.len() as u64).min(remaining.saturating_add(1)) as usize;
        let read = unpacked
            .read(&mut buffer[..request])
            .map_err(archive_error)?;
        if read == 0 {
            break;
        }
        *remaining = remaining
            .checked_sub(read as u64)
            .ok_or("Expanded container image layers exceed the total size limit")?;
        destination
            .write_all(&buffer[..read])
            .map_err(archive_error)?;
        hash.update(&buffer[..read]);
    }
    Ok(hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_export_requires_api_1_48_on_both_ends() {
        for versions in ["1.48 1.48", "1.100 1.51", "2.0 1.48"] {
            assert!(validate_export_versions(versions).is_ok());
        }
        for versions in ["1.47 1.56", "1.56 1.47", "unknown 1.48", "1.48"] {
            assert!(validate_export_versions(versions).is_err());
        }
    }
    use std::io::Write;

    fn fixture(
        repo_tags: &[&str],
        layer: &[u8],
        expected_layer: &[u8],
        extra: Option<&str>,
    ) -> (tempfile::NamedTempFile, String) {
        fixture_for_arch("amd64", repo_tags, layer, expected_layer, extra)
    }

    fn fixture_for_arch(
        architecture: &str,
        repo_tags: &[&str],
        layer: &[u8],
        expected_layer: &[u8],
        extra: Option<&str>,
    ) -> (tempfile::NamedTempFile, String) {
        let mut source = tempfile::NamedTempFile::new().unwrap();
        let diff_id = hex::encode(Sha256::digest(expected_layer));
        let config = serde_json::to_vec(&serde_json::json!({
            "os": "linux",
            "architecture": architecture,
            "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{diff_id}")]},
        }))
        .unwrap();
        let digest = hex::encode(Sha256::digest(&config));
        let manifest = serde_json::to_vec(&[serde_json::json!({
            "Config": "config.json",
            "RepoTags": repo_tags,
            "Layers": ["layers/0.tar"],
        })])
        .unwrap();
        {
            let mut tar = tar::Builder::new(source.as_file());
            for (name, contents) in [
                ("manifest.json", manifest.as_slice()),
                ("config.json", config.as_slice()),
                ("layers/0.tar", layer),
            ] {
                append(&mut tar, Path::new(name), contents.len() as u64, contents).unwrap();
            }
            if let Some(extra) = extra {
                append(&mut tar, Path::new(extra), 2, &b"{}"[..]).unwrap();
            }
            tar.finish().unwrap();
        }
        source.as_file_mut().rewind().unwrap();
        (source, format!("sha256:{digest}"))
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires rootless Podman, no registry or builder"]
    async fn offline_import_from_retained_layers_survives_engine_pruning() {
        crate::check_runtime().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("image-store");
        let stage = tempfile::tempdir_in(root.path()).unwrap();
        let release = tempfile::tempdir_in(root.path()).unwrap();

        // Give the synthetic image a unique ID so cleanup can only affect
        // this test. The payload is a valid, entirely offline filesystem.
        let marker = root.path().as_os_str().as_encoded_bytes();
        let mut layer = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(marker.len() as u64);
        layer.append_data(&mut header, "marker", marker).unwrap();
        let layer = layer.into_inner().unwrap();
        let platform = host_platform().unwrap();
        let (source, id) = fixture_for_arch(
            platform.strip_prefix("linux/").unwrap(),
            &[],
            &layer,
            &layer,
            None,
        );
        assert_eq!(
            stage_archive(source.path(), platform, stage.path()).unwrap(),
            id
        );
        retained::retain(stage.path(), release.path(), &store).unwrap();
        drop(stage);
        drop(source);
        for _ in 0..2 {
            assert_eq!(retained::collect(&store).unwrap(), 0);
            assert_eq!(import_image(release.path(), &id).await.unwrap(), id);
            let mut remove = podman();
            remove.args(["image", "rm", "--", &id]);
            run(remove, "remove test image").await.unwrap();
        }
        drop(release);
        assert_eq!(retained::collect(&store).unwrap(), 1);
    }

    #[test]
    fn zero_layer_docker_image_preserves_config_and_normalizes_the_bundle_manifest() {
        let config =
            br#"{"os":"linux","architecture":"amd64","rootfs":{"type":"layers","diff_ids":null}}"#;
        let manifest = br#"[{"Config":"config.json","RepoTags":[],"Layers":null}]"#;
        let input = tempfile::NamedTempFile::new().unwrap();
        let mut tar = tar::Builder::new(input.as_file());
        for (name, bytes) in [
            ("config.json", config.as_slice()),
            ("manifest.json", manifest.as_slice()),
        ] {
            append(&mut tar, Path::new(name), bytes.len() as u64, bytes).unwrap();
        }
        tar.finish().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let id = stage_archive(input.path(), "linux/amd64", stage.path()).unwrap();
        let hash = hex::encode(Sha256::digest(config));
        assert_eq!(id, format!("sha256:{hash}"));
        let archive = File::open(stage.path().join("images").join(format!("{hash}.tar"))).unwrap();
        verify_bundle(&archive, &id, "linux/amd64", MAX_IMAGE_BYTES, None).unwrap();
        // The server accepts only the canonical list emitted by Tako.
        assert!(serde_json::from_slice::<[BundledImage; 1]>(manifest).is_err());
    }

    #[test]
    fn staging_removes_tags_and_indexes_and_deduplicates() {
        let layer = b"test bytes in an image layer";
        let (source, id) = fixture(
            &["registry.example/app:production"],
            layer,
            layer,
            Some("index.json"),
        );
        let staging = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            assert_eq!(
                stage_archive(source.path(), "linux/amd64", staging.path()).unwrap(),
                id
            );
        }
        let name = format!("images/{}.tar", validate_image_id(&id).unwrap());
        let saved = File::open(staging.path().join(name)).unwrap();
        verify_bundle(&saved, &id, "linux/amd64", MAX_IMAGE_BYTES, None).unwrap();
        assert_eq!(
            std::fs::read_dir(staging.path().join("images"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn import_rejects_platform_layer_tag_and_index_mismatches() {
        let layer = b"test bytes in an image layer";
        let (source, id) = fixture(&[], layer, layer, None);
        assert!(
            verify_bundle(source.as_file(), &id, "linux/arm64", MAX_IMAGE_BYTES, None)
                .unwrap_err()
                .contains("platform")
        );

        let (source, id) = fixture(&[], b"other bytes", layer, None);
        assert!(
            verify_bundle(source.as_file(), &id, "linux/amd64", MAX_IMAGE_BYTES, None)
                .unwrap_err()
                .contains("layer")
        );

        let (source, id) = fixture(&["registry.example/app:production"], layer, layer, None);
        assert!(
            verify_bundle(source.as_file(), &id, "linux/amd64", MAX_IMAGE_BYTES, None)
                .unwrap_err()
                .contains("tags")
        );

        let (source, id) = fixture(&[], layer, layer, Some("index.json"));
        assert!(
            verify_bundle(source.as_file(), &id, "linux/amd64", MAX_IMAGE_BYTES, None)
                .unwrap_err()
                .contains("unexpected members")
        );
    }

    #[test]
    fn import_verifies_uncompressed_content_of_supported_compressed_layers() {
        let layer = b"test bytes in an image layer";
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(layer).unwrap();
        for compressed in [
            gzip.finish().unwrap(),
            zstd::stream::encode_all(layer.as_slice(), 1).unwrap(),
        ] {
            let (source, id) = fixture(&[], &compressed, layer, None);
            verify_bundle(source.as_file(), &id, "linux/amd64", MAX_IMAGE_BYTES, None).unwrap();
        }
    }

    #[test]
    fn staging_normalizes_each_input_encoding_to_zstd_three() {
        let layer = b"a compressible filesystem layer".repeat(10000);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&layer).unwrap();
        let expected = zstd::stream::encode_all(layer.as_slice(), 3).unwrap();
        for original in [
            layer.clone(),
            gzip.finish().unwrap(),
            zstd::stream::encode_all(layer.as_slice(), 1).unwrap(),
        ] {
            let (source, id) = fixture(&[], &original, &layer, None);
            let stage = tempfile::tempdir().unwrap();
            assert_eq!(
                stage_archive(source.path(), "linux/amd64", stage.path()).unwrap(),
                id
            );
            let name = format!("images/{}.tar", validate_image_id(&id).unwrap());
            let saved = File::open(stage.path().join(name)).unwrap();
            let parts = archive_members(&saved, true, None).unwrap();
            assert_eq!(
                metadata(&saved, &parts, Path::new("layers/0.tar")).unwrap(),
                expected
            );
            verify_bundle(&saved, &id, "linux/amd64", MAX_IMAGE_BYTES, None).unwrap();
        }
    }

    #[test]
    fn total_layer_budget_stops_decompression() {
        let layer = b"test bytes in an image layer";
        let compressed = zstd::stream::encode_all(layer.as_slice(), 1).unwrap();
        let (source, id) = fixture(&[], &compressed, layer, None);
        let error = verify_bundle(source.as_file(), &id, "linux/amd64", 8, None).unwrap_err();
        assert!(error.contains("exceed the total size limit"));
    }
}
