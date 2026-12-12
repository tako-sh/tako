//! Make a private, uncompressed image containing exactly the approved
//! descriptors. Never pass an uploader-controlled tree or tag to umoci.
use super::{Mapping, check, ranges};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use oci_spec::image::{
    Arch, Descriptor, Digest, DigestAlgorithm, ImageConfiguration, ImageManifest, MediaType, Os,
};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Error, Read, Result, Seek, Write},
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::{Component, Path, PathBuf},
};

const METADATA: u64 = 1024 * 1024;
const STORED: u64 = 512 * 1024 * 1024;
const EXPANDED: u64 = 2 * 1024 * 1024 * 1024;
const ENTRIES: usize = 200_000;

fn verified_input(root: &File, digest: &Digest, limit: u64) -> Result<File> {
    check(
        digest.algorithm() == &DigestAlgorithm::Sha256,
        "expected SHA-256 descriptor",
    )?;
    let fd = File::from(sys::openat2(
        root,
        format!("blobs/sha256/{}", digest.digest()),
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
    )?);
    let meta = fd.metadata()?;
    check(
        meta.is_file() && meta.len() <= limit,
        "invalid or oversized OCI blob",
    )?;
    File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn metadata(root: &File, digest: &Digest) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    verified_input(root, digest, METADATA)?
        .take(METADATA + 1)
        .read_to_end(&mut data)?;
    check(
        data.len() as u64 <= METADATA && hex::encode(Sha256::digest(&data)) == digest.digest(),
        "metadata digest or size mismatch",
    )?;
    Ok(data)
}

fn local(desc: &Descriptor) -> Result<()> {
    check(
        desc.urls().is_none() && desc.artifact_type().is_none(),
        "external descriptor unsupported",
    )
}

fn configuration(root: &File, desc: &Descriptor) -> Result<Vec<u8>> {
    let Some(data) = desc.data() else {
        return metadata(root, desc.digest());
    };
    let bytes = STANDARD.decode(data).map_err(Error::other)?;
    check(
        desc.digest().algorithm() == &DigestAlgorithm::Sha256
            && bytes.len() as u64 == desc.size()
            && desc.size() <= METADATA
            && hex::encode(Sha256::digest(&bytes)) == desc.digest().digest(),
        "embedded config digest or size mismatch",
    )?;
    Ok(bytes)
}

fn stream(mut input: impl Read, output: &mut File, max: u64, expected: &str) -> Result<u64> {
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut block = [0; 65536];
    loop {
        let n = input.read(&mut block)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        check(size <= max, "image exceeds size budget")?;
        hash.update(&block[..n]);
        output.write_all(&block[..n])?;
    }
    check(
        format!("sha256:{}", hex::encode(hash.finalize())) == expected,
        "layer digest mismatch",
    )?;
    output.rewind()?;
    Ok(size)
}

fn simple(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| !s.is_empty() && s.len() <= 4096)
        && path.components().count() <= 64
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

// Interpret absolute targets relative to the image root and relative
// targets from the symlink parent. Never resolve them against the host.
fn symlink_target(link: &Path, target: &Path) -> bool {
    if target
        .to_str()
        .is_none_or(|s| s.is_empty() || s.len() > 4096)
        || target.components().count() > 64
    {
        return false;
    }
    let mut result = link.parent().unwrap_or(Path::new("")).to_owned();
    for part in target.components() {
        match part {
            Component::RootDir => result.clear(),
            Component::Normal(value) => result.push(value),
            Component::CurDir => (),
            Component::ParentDir => {
                if !result.pop() {
                    return false;
                }
            }
            Component::Prefix(_) => return false,
        }
        if result.components().count() > 64 {
            return false;
        }
    }
    !["proc", "sys", "dev"]
        .iter()
        .any(|prefix| result.starts_with(prefix))
}

fn inspect(
    file: &mut File,
    map: &Mapping,
    remaining: &mut usize,
    links: &mut HashSet<PathBuf>,
) -> Result<bool> {
    let owners = ranges(&map.uid)?;
    let groups = ranges(&map.gid)?;
    let editor = file.try_clone()?;
    let mut changed = false;
    let mut regular = HashSet::new();
    let mut archive = tar::Archive::new(&mut *file);
    let mut names = HashSet::new();
    // Raw iteration rejects extension headers before any allocation based
    // on PAX, sparse or GNU long name metadata. No tar paths are extracted.
    for entry in archive.entries()?.raw(true) {
        let entry = entry?;
        *remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| Error::other("too many archive members"))?;
        let hdr = entry.header();
        let ty = hdr.entry_type();
        check(
            (hdr.as_ustar().is_some() || hdr.as_gnu().is_some())
                && (ty.is_file() || ty.is_dir() || ty.is_hard_link() || ty.is_symlink())
                && (ty.is_file() || entry.size() == 0)
                && entry.size() <= EXPANDED,
            "unsupported archive entry or extension",
        )?;
        let uid = hdr.uid()?;
        let gid = hdr.gid()?;
        check(
            owners.iter().any(|r| r.contains(&uid)) && groups.iter().any(|r| r.contains(&gid)),
            "unmapped owner",
        )?;
        // The original stream was already authenticated. Rewrite only the
        // header of our private tar before umoci can create any inode.
        let mode = hdr.mode()?;
        if ty.is_file() && mode & 0o6000 != 0 {
            let mut safe = hdr.clone();
            safe.set_mode(mode & !0o6000);
            safe.set_cksum();
            editor.write_all_at(safe.as_bytes(), entry.raw_header_position())?;
            changed = true;
        } else {
            check(
                mode & 0o6000 == 0 || (ty.is_dir() && mode & 0o4000 == 0),
                "unsafe mode on link or directory",
            )?;
        }
        let path = entry.path()?;
        check(simple(&path), "invalid archive path")?;
        let clean: std::path::PathBuf = path
            .components()
            .filter(|c| *c != Component::CurDir)
            .collect();
        check(
            (!clean.as_os_str().is_empty() || ty.is_dir()) && names.insert(clean.clone()),
            "duplicate or empty archive path",
        )?;
        check(
            !clean.ancestors().skip(1).any(|p| links.contains(p)),
            "archive write through symlink",
        )?;
        if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && let Some(hidden) = name.strip_prefix(".wh.")
        {
            check(
                ty.is_file() && entry.size() == 0 && !matches!(hidden, "" | "." | ".."),
                "invalid whiteout",
            )?;
            continue;
        }
        if ty.is_file() {
            regular.insert(clean);
        } else if ty.is_hard_link() || ty.is_symlink() {
            let target = entry
                .link_name()?
                .ok_or_else(|| Error::other("missing link target"))?;
            if ty.is_symlink() {
                check(symlink_target(&clean, &target), "unsafe symlink target")?;
                links.insert(clean);
            } else {
                // No forward, cross-layer, symlink or parent-based hard links.
                check(
                    simple(&target)
                        && regular.contains(target.as_ref())
                        && !target.ancestors().any(|p| links.contains(p)),
                    "unsafe hard link target",
                )?;
            }
        }
    }
    // The tar iterator consumed its first zero header. Require at least
    // one more, and no hidden archive concatenated after the terminator.
    let rest = archive.into_inner();
    let mut block = [0; 8192];
    let mut padding = 0;
    loop {
        let n = rest.read(&mut block)?;
        if n == 0 {
            break;
        }
        check(block[..n].iter().all(|b| *b == 0), "trailing tar data")?;
        padding += n;
    }
    check(
        padding >= 512 && padding % 512 == 0,
        "incomplete tar termination",
    )?;
    Ok(changed)
}

fn rehash(file: &mut File) -> Result<Digest> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut block = [0; 65536];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
    }
    format!("sha256:{}", hex::encode(hash.finalize()))
        .parse()
        .map_err(Error::other)
}

fn write_json(objects: &Path, value: &serde_json::Value, kind: MediaType) -> Result<Descriptor> {
    let data = serde_json::to_vec(value)?;
    let hex = hex::encode(Sha256::digest(&data));
    fs::write(objects.join(&hex), &data)?;
    Ok(Descriptor::new(
        kind,
        data.len() as u64,
        format!("sha256:{hex}")
            .parse::<Digest>()
            .map_err(Error::other)?,
    ))
}

pub(super) fn stage(layout: &Path, image: &Path, pin: &str, map: &Mapping) -> Result<()> {
    let root = File::from(sys::openat2(
        sys::CWD,
        layout,
        OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::PATH,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let pin = pin.parse::<Digest>().map_err(Error::other)?;
    let image_manifest: ImageManifest = serde_json::from_slice(&metadata(&root, &pin)?)?;
    let config = image_manifest.config();
    local(config)?;
    check(
        image_manifest.schema_version() == 2
            && image_manifest
                .media_type()
                .as_ref()
                .is_none_or(|v| *v == MediaType::ImageManifest)
            && image_manifest.artifact_type().is_none()
            && image_manifest.subject().is_none()
            && config.media_type() == &MediaType::ImageConfig
            && (1..=1024).contains(&image_manifest.layers().len()),
        "invalid OCI image manifest",
    )?;
    let bytes = configuration(&root, config)?;
    let metadata: ImageConfiguration = serde_json::from_slice(&bytes)?;
    let diffs = metadata.rootfs().diff_ids();
    check(
        config.size() == bytes.len() as u64
            && metadata.os() == &Os::Linux
            && matches!(
                (std::env::consts::ARCH, metadata.architecture()),
                ("x86_64", Arch::Amd64) | ("aarch64", Arch::ARM64)
            )
            && metadata.rootfs().typ() == "layers"
            && diffs.len() == image_manifest.layers().len(),
        "invalid image platform, config or diff ID count",
    )?;
    let objects = image.join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    let mut stored = STORED;
    let mut expanded = EXPANDED;
    let mut entries = ENTRIES;
    let mut links = HashSet::new();
    let mut layers = Vec::new();
    for (desc, diff) in image_manifest.layers().iter().zip(diffs) {
        local(desc)?;
        check(desc.data().is_none(), "embedded layer unsupported")?;
        let digest = diff.parse::<Digest>().map_err(Error::other)?;
        check(
            digest.algorithm() == &DigestAlgorithm::Sha256 && desc.size() <= stored,
            "invalid layer size or diff ID",
        )?;
        let input = verified_input(&root, desc.digest(), desc.size())?;
        let mut blob = tempfile::tempfile_in(image)?;
        let size = stream(input, &mut blob, desc.size(), desc.digest().as_ref())?;
        check(size == desc.size(), "blob length mismatch")?;
        stored -= size;
        let decoded: Box<dyn Read> = match desc.media_type() {
            MediaType::ImageLayer => Box::new(blob),
            MediaType::ImageLayerGzip => Box::new(flate2::read::MultiGzDecoder::new(blob)),
            MediaType::ImageLayerZstd => {
                let mut reader = zstd::stream::read::Decoder::new(blob)?;
                reader.window_log_max(26)?;
                Box::new(reader)
            }
            _ => return Err(Error::other("unsupported layer media type")),
        };
        let mut raw = tempfile::NamedTempFile::new_in(image)?;
        let size = stream(decoded, raw.as_file_mut(), expanded, diff)?;
        expanded -= size;
        let digest = if inspect(raw.as_file_mut(), map, &mut entries, &mut links)? {
            rehash(raw.as_file_mut())?
        } else {
            digest
        };
        raw.persist(objects.join(digest.digest()))
            .map_err(|e| e.error)?;
        layers.push(Descriptor::new(MediaType::ImageLayer, size, digest));
    }
    // Preserve the authenticated config in the release store. Expose only
    // filesystem information to the unpacker. Never consume generated hooks,
    // mounts or process arguments from an image.
    let staged_diffs: Vec<_> = layers.iter().map(Descriptor::digest).collect();
    let config = write_json(
        &objects,
        &json!({
            "architecture":metadata.architecture(),"os":"linux",
            "rootfs":{"type":"layers","diff_ids":staged_diffs}
        }),
        MediaType::ImageConfig,
    )?;
    let mut manifest = write_json(
        &objects,
        &json!({
            "schemaVersion":2,"mediaType":MediaType::ImageManifest,"config":config,"layers":layers
        }),
        MediaType::ImageManifest,
    )?;
    manifest.set_annotations(Some(
        [(
            "org.opencontainers.image.ref.name".into(),
            "verified".into(),
        )]
        .into(),
    ));
    fs::write(
        image.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    fs::write(
        image.join("index.json"),
        serde_json::to_vec(&json!({"schemaVersion":2,"manifests":[manifest]}))?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
