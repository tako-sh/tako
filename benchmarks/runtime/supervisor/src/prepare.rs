//! Accept only the exact raw USTAR / OCI format emitted by workloads/scratch.ts.
//! The caller pins a trusted manifest. A digest obtained from an untrusted
//! index does not authenticate its publisher. Never use this as a layer applier.
use oci_spec::image::{Descriptor, DigestAlgorithm, ImageIndex, ImageManifest, MediaType};
use rustix::fs::{self, Mode, OFlags, RenameFlags, ResolveFlags};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Error, ErrorKind, Read, Result, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
};

const JSON_LIMIT: u64 = 16 * 1024;
const LAYER_LIMIT: u64 = 64 * 1024 * 1024;
const RECORD: u64 = 10 * 1024;
const PROGRAM: &str = "go-http";

fn require(valid: bool, message: &'static str) -> Result<()> {
    if !valid {
        return Err(Error::new(ErrorKind::InvalidData, message));
    }
    Ok(())
}

fn directory(path: &Path) -> Result<File> {
    Ok(fs::openat2(
        fs::CWD,
        path,
        OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

// O_PATH avoids opening a device or FIFO even if a layout entry changes.
// Reopen the pinned regular inode through the supervisor's own procfs.
fn input(layout: &File, name: &str, limit: u64) -> Result<(File, u64)> {
    let fd = fs::openat2(
        layout,
        name,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let meta = File::from(fd);
    let stat = meta.metadata()?;
    require(
        stat.is_file() && stat.nlink() == 1 && stat.len() <= limit,
        "invalid fixture file",
    )?;
    let reader = File::open(format!("/proc/self/fd/{}", meta.as_raw_fd()))?;
    Ok((reader, stat.len()))
}

fn read_json(file: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(JSON_LIMIT + 1).read_to_end(&mut bytes)?;
    require(bytes.len() as u64 <= JSON_LIMIT, "oversized OCI metadata")?;
    Ok(bytes)
}

fn blob(layout: &File, desc: &Descriptor, kind: MediaType, limit: u64) -> Result<File> {
    require(
        desc.media_type() == &kind && desc.digest().algorithm() == &DigestAlgorithm::Sha256,
        "unexpected descriptor type or digest algorithm",
    )?;
    let path = format!("blobs/sha256/{}", desc.digest().digest());
    let (file, size) = input(layout, &path, limit)?;
    require(size == desc.size(), "OCI descriptor size mismatch")?;
    Ok(file)
}

fn metadata(layout: &File, desc: &Descriptor, kind: MediaType) -> Result<Vec<u8>> {
    let bytes = read_json(blob(layout, desc, kind, JSON_LIMIT)?)?;
    require(
        bytes.len() as u64 == desc.size()
            && hex::encode(Sha256::digest(&bytes)) == desc.digest().digest(),
        "OCI metadata digest mismatch",
    )?;
    Ok(bytes)
}

fn platform() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        _ => Err(Error::new(
            ErrorKind::Unsupported,
            "unsupported benchmark platform",
        )),
    }
}

fn verified_layer(layout: &File, pin: &str) -> Result<Descriptor> {
    let arch = platform()?;
    require(
        read_json(input(layout, "oci-layout", JSON_LIMIT)?.0)?
            == br#"{"imageLayoutVersion":"1.0.0"}"#,
        "invalid OCI layout",
    )?;
    let bytes = read_json(input(layout, "index.json", JSON_LIMIT)?.0)?;
    let index: ImageIndex = serde_json::from_slice(&bytes)?;
    let [entry] = index.manifests().as_slice() else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "expected one OCI manifest",
        ));
    };
    // Compare canonical fixture encodings to reject extra fields, overrides,
    // embedded blobs, foreign URLs and any configuration we do not implement.
    require(
        bytes
            == serde_json::to_vec(&json!({
                "schemaVersion": 2, "manifests": [{
                    "digest": pin, "size": entry.size(), "mediaType": MediaType::ImageManifest,
                    "platform": {"os":"linux","architecture":arch},
                    "annotations": {"org.opencontainers.image.ref.name":"latest"}
                }]
            }))?,
        "wrong platform, manifest pin or index format",
    )?;
    let bytes = metadata(layout, entry, MediaType::ImageManifest)?;
    let manifest: ImageManifest = serde_json::from_slice(&bytes)?;
    let [layer] = manifest.layers().as_slice() else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "expected one scratch layer",
        ));
    };
    let config = manifest.config();
    require(
        bytes
            == serde_json::to_vec(&json!({
                "schemaVersion":2,"mediaType": MediaType::ImageManifest,
                "config": {"digest": config.digest(), "size": config.size(), "mediaType": MediaType::ImageConfig},
                "layers": [{"digest":layer.digest(), "size":layer.size(), "mediaType": MediaType::ImageLayer}]
            }))?,
        "unexpected image manifest",
    )?;
    let bytes = metadata(layout, config, MediaType::ImageConfig)?;
    require(
        bytes
            == serde_json::to_vec(&json!({
                "architecture": arch, "os": "linux",
                "config": {"Entrypoint": ["/go-http"], "ExposedPorts": {"3000/tcp": {}}},
                "rootfs": {"type":"layers","diff_ids":[layer.digest()]},
                "history": [{"created_by": "COPY go-http /go-http"}]
            }))?,
        "unexpected image config or diff ID",
    )?;
    Ok(layer.clone())
}

fn header(size: u64) -> Result<tar::Header> {
    let mut entry = tar::Header::new_ustar();
    entry.set_path(PROGRAM)?;
    entry.set_entry_type(tar::EntryType::Regular);
    entry.set_size(size);
    entry.set_uid(0);
    entry.set_gid(0);
    entry.set_mode(0o755);
    entry.set_cksum();
    // The USTAR fixture format writes six octal digits followed by NUL and space.
    let checksum = &mut entry.as_old_mut().cksum;
    checksum.copy_within(1..8, 0);
    checksum[7] = b' ';
    Ok(entry)
}

fn extract(mut source: File, layer: &Descriptor, output: &mut File) -> Result<()> {
    let mut raw = [0; 512];
    source.read_exact(&mut raw)?;
    let size = tar::Header::from_byte_slice(&raw).entry_size()?;
    require(
        size > 0
            && size < LAYER_LIMIT
            && layer.size() == (size + 3 * 512).next_multiple_of(RECORD)
            && &raw == header(size)?.as_bytes(),
        "expected exactly one regular go-http executable",
    )?;

    let mut hash = Sha256::new();
    hash.update(raw);
    let mut buffer = [0; 64 * 1024];
    let mut left = size;
    while left > 0 {
        let chunk = &mut buffer[..left.min(64 * 1024) as usize];
        source.read_exact(chunk)?;
        hash.update(&*chunk);
        output.write_all(chunk)?;
        left -= chunk.len() as u64;
    }
    let tail = &mut buffer[..(layer.size() - 512 - size) as usize];
    source.read_exact(tail)?;
    require(
        tail.iter().all(|b| *b == 0) && source.read(&mut [0])? == 0,
        "unexpected trailing layer data",
    )?;
    hash.update(&*tail);
    require(
        hex::encode(hash.finalize()) == layer.digest().digest(),
        "layer digest mismatch",
    )
}

pub fn prepare(layout: &Path, dest: &Path, manifest_digest: &str) -> io::Result<()> {
    let parent = directory(dest)?;
    let stat = parent.metadata()?;
    require(
        stat.uid() == rustix::process::geteuid().as_raw() && stat.mode() & 0o777 == 0o700,
        "expected private 0700 working directory",
    )?;
    let layout = directory(layout)?;
    let layer = verified_layer(&layout, manifest_digest)?;
    let source = blob(&layout, &layer, MediaType::ImageLayer, LAYER_LIMIT)?;

    let stage = tempfile::tempdir_in(format!("/proc/self/fd/{}", parent.as_raw_fd()))?;
    let root = File::open(stage.path())?;
    fs::fchmod(&root, Mode::RWXU)?;
    for name in ["dev", "proc", "run", "run/bench"] {
        fs::mkdirat(&root, name, Mode::RWXU)?;
    }
    let mut program = File::from(fs::openat(
        &root,
        PROGRAM,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    extract(source, &layer, &mut program)?;
    fs::fchmod(&program, Mode::RUSR | Mode::XUSR)?;
    drop(program);
    fs::renameat_with(
        &parent,
        stage.path().file_name().unwrap(),
        &parent,
        "rootfs",
        RenameFlags::NOREPLACE,
    )?;
    let _ = stage.keep();
    Ok(())
}

#[cfg(test)]
mod tests;
