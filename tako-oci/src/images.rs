//! Private prepared image store for the mapped runtime daemon.
//!
//! The release CAS owns the authenticated transport bytes. This cache is
//! keyed by the original configuration digest. Only the mapped daemon writes
//! it. Readers hold a lease on a complete image, never its staging tree.
mod admission;
mod archive;
mod assets;
mod collect;
pub(crate) use collect::allocated;
mod registry;
mod unpack;

pub use assets::{directory_in_root, open_in_root};

use rustix::{
    fs::{self as sys, Mode, OFlags, RenameFlags},
    process::{getegid, geteuid},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Error, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
};

type Api<T> = Result<T, String>;

#[derive(Clone)]
pub struct Image {
    /// Canonical sha256: prefix plus config digest.
    pub id: String,
    pub rootfs: PathBuf,
    /// Runtime defaults, retaining Docker extensions such as Healthcheck.
    pub config: Value,
    /// The original OCI image configuration, including rootfs.diff_ids.
    pub manifest: Value,
    source_digest: String,
    allocated_bytes: u64,
    _lease: Arc<File>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u8,
    source_digest: String,
    allocated_bytes: u64,
    mapping: Mapping,
}

#[derive(Serialize, Deserialize)]
struct Alias {
    version: u8,
    name: String,
    id: String,
}

fn check(ok: bool, message: &'static str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::new(ErrorKind::InvalidData, message))
    }
}

fn parse_id(id: &str) -> io::Result<&str> {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    check(
        hex.len() == 64
            && hex
                .bytes()
                .all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase()),
        "invalid image config ID",
    )?;
    Ok(hex)
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> io::Result<T> + Send + 'static) -> Api<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn directory(path: &Path) -> io::Result<File> {
    Ok(sys::open(
        path,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )?
    .into())
}

fn private(path: &Path) -> io::Result<File> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let dir = directory(path)?;
    let meta = dir.metadata()?;
    check(
        meta.uid() == geteuid().as_raw() && meta.mode() & 0o077 == 0,
        "image store must be private",
    )?;
    Ok(dir)
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = File::from(sys::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    check(file.metadata()?.is_file(), "invalid image metadata file")?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    check(bytes.len() as u64 <= limit, "oversized image metadata")?;
    Ok(bytes)
}

fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = File::create_new(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Mapping {
    uid: String,
    gid: String,
}

fn ranges(map: &str) -> io::Result<Vec<std::ops::Range<u64>>> {
    map.lines()
        .map(|line| {
            let values = line
                .split_ascii_whitespace()
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .map_err(Error::other)?;
            let [inner, outer, size] = values[..] else {
                return Err(Error::other("invalid user namespace mapping"));
            };
            check(
                outer > 0 && size > 0 && size <= u32::MAX as u64 && inner <= u32::MAX as u64 - size,
                "unprivileged UID/GID mappings required",
            )?;
            Ok(inner..inner + size)
        })
        .collect()
}

impl Mapping {
    fn current() -> io::Result<Self> {
        let uid = fs::read_to_string("/proc/self/uid_map")?;
        let gid = fs::read_to_string("/proc/self/gid_map")?;
        check(
            geteuid().is_root()
                && getegid().is_root()
                && [&uid, &gid]
                    .into_iter()
                    .all(|map| ranges(map).is_ok_and(|r| r.iter().any(|v| v.contains(&0)))),
            "image store requires mapped root in an unprivileged user namespace",
        )?;
        Ok(Self { uid, gid })
    }
}

struct Store {
    aliases: PathBuf,
    objects: PathBuf,
    staging: PathBuf,
    lock: File,
    map: Mapping,
}

impl Store {
    fn open() -> io::Result<Self> {
        Self::at(crate::data_dir().join("images"), Mapping::current()?)
    }

    fn at(base: PathBuf, map: Mapping) -> io::Result<Self> {
        let lock = private(&base)?;
        let aliases = base.join("aliases");
        let objects = base.join("objects");
        let staging = base.join("staging");
        for path in [&aliases, &objects, &staging] {
            private(path)?;
        }
        Ok(Self {
            aliases,
            objects,
            staging,
            lock,
            map,
        })
    }

    fn alias_path(&self, name: &str) -> PathBuf {
        self.aliases.join(sha(name.as_bytes()))
    }

    fn id(&self, reference: &str) -> io::Result<String> {
        if let Ok(hex) = parse_id(reference) {
            return Ok(hex.to_owned());
        }
        let alias: Alias = serde_json::from_slice(&read(&self.alias_path(reference), 8192)?)?;
        check(
            alias.version == 0 && alias.name == reference,
            "invalid image alias",
        )?;
        Ok(parse_id(&alias.id)?.to_owned())
    }

    fn load(&self, reference: &str) -> io::Result<Image> {
        let hex = self.id(reference)?;
        let path = self.objects.join(&hex);
        let lease = directory(&path)?;
        lease.lock_shared()?;
        let record: Record = serde_json::from_slice(&read(&path.join("record.json"), 1 << 20)?)?;
        check(
            record.version == 0 && record.mapping == self.map,
            "image UID/GID mapping changed, reimport required",
        )?;
        let bytes = read(&path.join("config.json"), admission::METADATA)?;
        check(sha(&bytes) == hex, "stored image config digest mismatch")?;
        let manifest: Value = serde_json::from_slice(&bytes)?;
        let config = if manifest["config"].is_null() {
            json!({})
        } else {
            manifest["config"].clone()
        };
        check(config.is_object(), "invalid OCI image defaults")?;
        let rootfs = path.join("rootfs");
        directory(&rootfs)?;
        Ok(Image {
            id: format!("sha256:{hex}"),
            rootfs,
            config,
            manifest,
            source_digest: record.source_digest,
            allocated_bytes: record.allocated_bytes,
            _lease: Arc::new(lease),
        })
    }

    fn acquire(&self, reference: &str) -> io::Result<Image> {
        self.lock.lock_shared()?;
        let image = self.load(reference);
        self.lock.unlock()?;
        image
    }

    fn alias(&self, source: &str, name: &str) -> io::Result<()> {
        check(
            !name.is_empty()
                && name.len() <= 1024
                && !name.chars().any(char::is_control)
                && parse_id(name).is_err(),
            "invalid private image alias",
        )?;
        self.lock.lock()?;
        let image = self.load(source)?;
        let target = self.alias_path(name);
        if target.try_exists()? {
            let previous = self.load(name)?;
            // Equivalent rebuilds can share a Compose fingerprint despite
            // different creation dates and therefore different config IDs.
            check(
                previous.id == image.id || previous.runtime_identity() == image.runtime_identity(),
                "image alias already names another image",
            )?;
            return Ok(());
        }
        let mut temp = tempfile::NamedTempFile::new_in(&self.aliases)?;
        serde_json::to_writer(
            &mut temp,
            &Alias {
                version: 0,
                name: name.into(),
                id: image.id,
            },
        )?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(target).map_err(|e| e.error)?;
        directory(&self.aliases)?.sync_all()
    }

    fn publish(
        &self,
        stage: &Path,
        layout: &Path,
        pin: &str,
        expected: Option<&str>,
    ) -> io::Result<String> {
        let synthetic = stage.join("local");
        let bytes = admission::stage(layout, &synthetic, pin, &self.map)?;
        let hex = sha(&bytes);
        if let Some(id) = expected {
            check(parse_id(id)? == hex, "imported config ID mismatch")?;
        }
        if let Ok(existing) = self.acquire(&hex) {
            return Ok(existing.id);
        }
        let output = stage.join("output");
        private(&output)?;
        unpack::unpack(&synthetic, &output)?;
        directory(&output.join("rootfs"))?;
        // Publish control metadata only after the unpacker's writable bind
        // mount has gone away. An archive entry never supplies a store key.
        write(&output.join("config.json"), &bytes)?;
        write(
            &output.join("record.json"),
            &serde_json::to_vec(&Record {
                version: 0,
                source_digest: pin.into(),
                allocated_bytes: collect::allocated(&output.join("rootfs"))?,
                mapping: Mapping {
                    uid: self.map.uid.clone(),
                    gid: self.map.gid.clone(),
                },
            })?,
        )?;
        directory(&output)?.sync_all()?;
        self.lock.lock()?;
        let target = self.objects.join(&hex);
        if !target.try_exists()? {
            sys::renameat_with(sys::CWD, &output, sys::CWD, &target, RenameFlags::NOREPLACE)?;
            directory(&self.objects)?.sync_all()?;
        }
        self.load(&hex).map(|image| image.id)
    }
}

impl Image {
    fn runtime_identity(&self) -> Value {
        let m = &self.manifest;
        json!({"Config":self.config,"Os":m["os"],"Architecture":m["architecture"],
            "Variant":m["variant"],"OsVersion":m["os.version"],"OsFeatures":m["os.features"],
            "RootFS":{"Type":"layers","Layers":m["rootfs"]["diff_ids"]}})
    }

    fn inspect(&self) -> Value {
        let mut value = self.runtime_identity();
        value["Id"] = json!(&self.id[7..]);
        value["Digest"] = json!(self.source_digest);
        value["Size"] = json!(self.allocated_bytes);
        value
    }
}

pub fn resolve(reference: &str) -> Api<Image> {
    Store::open()
        .and_then(|store| store.acquire(reference))
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                "image not found".into()
            } else {
                e.to_string()
            }
        })
}

pub async fn exists(reference: &str) -> bool {
    resolve(reference).is_ok()
}

pub async fn inspect(reference: &str) -> Api<Value> {
    Ok(resolve(reference)?.inspect())
}

pub async fn tag(source: &str, alias: &str) -> Api<()> {
    let source = source.to_owned();
    let alias = alias.to_owned();
    blocking(move || Store::open()?.alias(&source, &alias)).await
}

pub async fn import_archive(path: &Path, id: &str) -> Api<String> {
    // Open immediately. The daemon may outlive the client's temporary name.
    let source = File::from(
        sys::open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?,
    );
    let id = id.to_owned();
    blocking(move || {
        let store = Store::open()?;
        let stage = store.stage()?;
        let layout = stage.path().join("input");
        let pin = archive::convert(source, &layout, &id)?;
        store.publish(stage.path(), &layout, &pin, Some(&id))
    })
    .await
}

pub async fn pull(reference: &str, platform: Option<&str>) -> Api<String> {
    let store = Store::open().map_err(|e| e.to_string())?;
    let stage = store.stage().map_err(|e| e.to_string())?;
    let layout = stage.path().join("registry");
    let pin = registry::copy(reference, platform, &layout).await?;
    blocking(move || store.publish(stage.path(), &layout, &pin, None)).await
}

pub async fn copy_assets(reference: &str, source: &str) -> Api<File> {
    let image = resolve(reference)?;
    let source = source.to_owned();
    blocking(move || assets::tar(&image.rootfs, &source)).await
}

pub async fn gc(pins: &[String]) -> Api<()> {
    let pins = pins.to_vec();
    blocking(move || Store::open()?.collect(&pins, None)).await
}

pub async fn remove(reference: &str, pins: &[String]) -> Api<()> {
    let reference = reference.to_owned();
    let pins = pins.to_vec();
    blocking(move || Store::open()?.collect(&pins, Some(&reference))).await
}

#[cfg(test)]
mod tests;
