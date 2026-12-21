use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
#[cfg(test)]
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::path::Path;

use sha2::Digest;

use crate::store::{Layer, Store};
use crate::{BuildError, Result};

const BLOCK: usize = 512;

fn mapped_ids(path: &str) -> u64 {
    let Ok(text) = fs::read_to_string(path) else {
        return 1;
    };
    let mut count = 0u64;
    for row in text.lines() {
        let cols: Vec<&str> = row.split_whitespace().collect();
        if cols.len() != 3 {
            break;
        }
        let Ok(start) = cols[0].parse::<u64>() else {
            break;
        };
        let Ok(len) = cols[2].parse::<u64>() else {
            break;
        };
        if start != count {
            break;
        }
        count = count.saturating_add(len);
        if count >= 65536 {
            return 65536;
        }
    }
    if count == 0 { 1 } else { count }
}

pub fn unpack_blob(
    store: &Store,
    layer: &Layer,
    root: &Path,
    ids: IdMap2,
    verify_diff_id: bool,
) -> Result<()> {
    let mut file = store.open_blob(&layer.digest)?;
    let mut prefix = [0u8; 4];
    let read = file.read(&mut prefix)?;
    file.seek(SeekFrom::Start(0))?;
    let expected = if verify_diff_id {
        Some(layer.diff_id.as_str())
    } else {
        None
    };
    let reader = BufReader::new(file);
    if read >= 4 && prefix[0] == 0x28 && prefix[1] == 0xb5 && prefix[2] == 0x2f && prefix[3] == 0xfd
    {
        let mut decoder = zstd::stream::read::Decoder::with_buffer(reader)
            .map_err(|e| BuildError::new(format!("decompress layer {}: {e}", layer.digest)))?;
        decoder
            .window_log_max(27)
            .map_err(|e| BuildError::new(format!("layer zstd window: {e}")))?;
        extract_tar(&mut decoder, root, ids.into(), expected)
    } else if read >= 2 && prefix[0] == 0x1f && prefix[1] == 0x8b {
        let decoder = flate2::bufread::MultiGzDecoder::new(reader);
        extract_tar(decoder, root, ids.into(), expected)
    } else {
        extract_tar(reader, root, ids.into(), expected)
    }
}

pub fn is_tar_archive(path: &Path) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    let mut prefix = [0u8; 4];
    let read = file.read(&mut prefix)?;
    file.seek(SeekFrom::Start(0))?;
    if read >= 4 && prefix == [0x28, 0xb5, 0x2f, 0xfd] {
        let mut decoder = zstd::stream::read::Decoder::with_buffer(BufReader::new(file))
            .map_err(|e| BuildError::new(format!("read archive {}: {e}", path.display())))?;
        decoder
            .window_log_max(27)
            .map_err(|e| BuildError::new(format!("archive zstd window: {e}")))?;
        valid_tar_header(&mut decoder)
    } else if read >= 2 && prefix[0] == 0x1f && prefix[1] == 0x8b {
        valid_tar_header(&mut flate2::bufread::MultiGzDecoder::new(BufReader::new(
            file,
        )))
    } else {
        valid_tar_header(&mut BufReader::new(file))
    }
}

fn valid_tar_header<R: Read>(reader: &mut R) -> Result<bool> {
    let mut header = [0u8; BLOCK];
    let mut total = 0usize;
    while total < BLOCK {
        let n = reader.read(&mut header[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    if total < BLOCK || header.iter().all(|b| *b == 0) {
        return Ok(false);
    }
    let Ok(stored) = parse_number(&header[148..156]) else {
        return Ok(false);
    };
    let mut sum = 0u64;
    for (index, byte) in header.iter().enumerate() {
        let value = if (148..156).contains(&index) {
            b' '
        } else {
            *byte
        };
        sum = sum.wrapping_add(u64::from(value));
    }
    Ok(sum == stored)
}

pub fn extract_archive(source: &Path, root: &Path, ids: IdMap2) -> Result<()> {
    let mut file = File::open(source)?;
    let mut prefix = [0u8; 4];
    let read = file.read(&mut prefix)?;
    file.seek(SeekFrom::Start(0))?;
    let reader = BufReader::new(file);
    if read >= 4 && prefix == [0x28, 0xb5, 0x2f, 0xfd] {
        let mut decoder = zstd::stream::read::Decoder::with_buffer(reader).map_err(|e| {
            BuildError::new(format!("decompress archive {}: {e}", source.display()))
        })?;
        decoder
            .window_log_max(27)
            .map_err(|e| BuildError::new(format!("archive zstd window: {e}")))?;
        extract_tar(&mut decoder, root, ids, None)
    } else if read >= 2 && prefix[0] == 0x1f && prefix[1] == 0x8b {
        extract_tar(
            flate2::bufread::MultiGzDecoder::new(reader),
            root,
            ids,
            None,
        )
    } else {
        extract_tar(reader, root, ids, None)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IdMap2 {
    pub uids: u64,
    pub gids: u64,
}

impl IdMap2 {
    pub fn detect() -> Self {
        Self::for_parent(unsafe { libc::getuid() }, unsafe { libc::getgid() })
    }

    pub(crate) fn for_parent(uid: u32, gid: u32) -> Self {
        // A direct, unprivileged build can map only its own IDs. The host's
        // /proc maps describe visible IDs, not the ranges delegated to it.
        // The rootless helper runs as 0:0 inside its allocated ranges.
        if uid != 0 {
            return Self { uids: 1, gids: 1 };
        }
        Self {
            uids: mapped_ids("/proc/self/uid_map"),
            gids: if gid == 0 {
                mapped_ids("/proc/self/gid_map")
            } else {
                1
            },
        }
    }
}

pub fn unpack_raw_tar(path: &Path, root: &Path, ids: IdMap2) -> Result<()> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    extract_tar(reader, root, ids, None)
}

#[derive(Default, Clone)]
struct PaxOverrides {
    path: Option<String>,
    linkpath: Option<String>,
    size: Option<u64>,
    uid: Option<u64>,
    gid: Option<u64>,
    mtime: Option<i64>,
    xattrs: Vec<(String, Vec<u8>)>,
}

impl PaxOverrides {
    fn merge(&mut self, other: PaxOverrides) {
        if other.path.is_some() {
            self.path = other.path;
        }
        if other.linkpath.is_some() {
            self.linkpath = other.linkpath;
        }
        if other.size.is_some() {
            self.size = other.size;
        }
        if other.uid.is_some() {
            self.uid = other.uid;
        }
        if other.gid.is_some() {
            self.gid = other.gid;
        }
        if other.mtime.is_some() {
            self.mtime = other.mtime;
        }
        for attr in other.xattrs {
            if let Some(existing) = self.xattrs.iter_mut().find(|(k, _)| *k == attr.0) {
                existing.1 = attr.1;
            } else {
                self.xattrs.push(attr);
            }
        }
    }
}

struct DirMeta {
    relative: String,
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: i64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    xattrs: Vec<(String, Vec<u8>)>,
}

fn extract_tar<R: Read>(
    mut source: R,
    root: &Path,
    ids: IdMap2,
    expected_diff: Option<&str>,
) -> Result<()> {
    fs::create_dir_all(root)?;
    let mut hash = expected_diff.map(|_| sha2::Sha256::new());
    let mut processed = 0u64;
    let mut zero_blocks = 0usize;
    let mut pending = PaxOverrides::default();
    let mut global = PaxOverrides::default();
    let mut dirs: Vec<DirMeta> = Vec::new();
    let mut created: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_parent: Option<String> = None;
    let mut buffer = [0u8; BLOCK];
    loop {
        match read_block(&mut source, &mut buffer, &mut hash, &mut processed)? {
            BlockRead::Eof => break,
            BlockRead::Full => {}
        }
        if buffer.iter().all(|b| *b == 0) {
            zero_blocks += 1;
            continue;
        }
        if zero_blocks > 0 {
            return Err(BuildError::new(
                "tar archive has data after end-of-archive blocks",
            ));
        }
        verify_checksum(&buffer)?;
        let typeflag = buffer[156];
        let mut header_size = parse_number(&buffer[124..136])?;
        if typeflag == b'x' || typeflag == b'g' || typeflag == b'L' || typeflag == b'K' {
            let mut data = Vec::new();
            read_data(
                &mut source,
                header_size,
                &mut hash,
                &mut processed,
                &mut data,
            )?;
            skip_padding(&mut source, header_size, &mut hash, &mut processed)?;
            match typeflag {
                b'x' => pending.merge(parse_pax(&data)?),
                b'g' => global.merge(parse_pax(&data)?),
                b'L' => {
                    let path = String::from_utf8(data)
                        .map_err(|_| BuildError::new("GNU longname is not UTF-8"))?;
                    pending.path = Some(path.trim_end_matches('\0').to_string());
                }
                b'K' => {
                    let path = String::from_utf8(data)
                        .map_err(|_| BuildError::new("GNU longlink is not UTF-8"))?;
                    pending.linkpath = Some(path.trim_end_matches('\0').to_string());
                }
                _ => unreachable!(),
            }
            continue;
        }
        let mut meta = PaxOverrides::default();
        meta.merge(global.clone());
        meta.merge(pending.clone());
        pending = PaxOverrides::default();
        if let Some(size) = meta.size {
            header_size = size;
        }
        let name = meta
            .path
            .clone()
            .unwrap_or_else(|| tar_header_path(&buffer));
        let normalized = normalize_member(&name)?;
        if normalized.is_empty() {
            // Metadata for the root directory itself.
            if header_size != 0 && !matches!(typeflag, b'5' | b'0' | 0) {
                skip_data(&mut source, header_size, &mut hash, &mut processed)?;
            } else if header_size != 0 {
                skip_data(&mut source, header_size, &mut hash, &mut processed)?;
            }
            continue;
        }
        let link = meta
            .linkpath
            .clone()
            .unwrap_or_else(|| tar_header_link(&buffer));
        let mode = parse_number(&buffer[100..108])? as u32;
        let uid = meta.uid.unwrap_or(parse_number(&buffer[108..116])?);
        let gid = meta.gid.unwrap_or(parse_number(&buffer[116..124])?);
        let mtime = meta
            .mtime
            .unwrap_or(parse_number(&buffer[136..148])? as i64);
        let (parent, leaf) = split_member(&normalized)?;

        if leaf.starts_with(".wh.") {
            if header_size != 0 {
                skip_data(&mut source, header_size, &mut hash, &mut processed)?;
            }
            if validate_existing_parents(root, &parent)? {
                apply_whiteout(root, &parent, &leaf, &created)?;
            }
            continue;
        }
        created.insert(normalized.clone());
        if last_parent.as_deref() != Some(parent.as_str()) {
            ensure_parent_dirs(root, &parent)?;
            last_parent = Some(parent.clone());
        }
        let destination = root.join(&normalized);
        match typeflag {
            b'5' => {
                let existing_is_dir = fs::symlink_metadata(&destination)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false);
                if !existing_is_dir {
                    if fs::symlink_metadata(&destination).is_ok() {
                        remove_path(&destination)?;
                    }
                    fs::create_dir(&destination).map_err(|e| {
                        BuildError::new(format!("create directory /{normalized}: {e}"))
                    })?;
                    let _ =
                        fs::set_permissions(&destination, fs::Permissions::from_mode(mode | 0o700));
                }
                dirs.push(DirMeta {
                    relative: normalized.clone(),
                    mode,
                    uid,
                    gid,
                    mtime,
                    xattrs: meta.xattrs.clone(),
                });
            }
            b'0' | 0 | b'7' => {
                let mut file = match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&destination)
                {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        remove_for_file(&destination)?;
                        OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&destination)
                            .map_err(|e| {
                                BuildError::new(format!("create file /{normalized}: {e}"))
                            })?
                    }
                    Err(e) => {
                        return Err(BuildError::new(format!("create file /{normalized}: {e}")));
                    }
                };
                copy_file_data(
                    &mut source,
                    header_size,
                    &mut file,
                    &mut hash,
                    &mut processed,
                )?;
                drop(file);
                skip_padding(&mut source, header_size, &mut hash, &mut processed)?;
                apply_metadata(
                    &normalized,
                    &destination,
                    mode,
                    uid,
                    gid,
                    mtime,
                    false,
                    &meta.xattrs,
                    ids,
                )?;
            }
            b'2' => {
                let link = if link.is_empty() {
                    return Err(BuildError::new(format!(
                        "symlink /{normalized} has no target"
                    )));
                } else {
                    link
                };
                match std::os::unix::fs::symlink(&link, &destination) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        remove_for_file(&destination)?;
                        std::os::unix::fs::symlink(&link, &destination).map_err(|e| {
                            BuildError::new(format!("create symlink /{normalized}: {e}"))
                        })?;
                    }
                    Err(e) => {
                        return Err(BuildError::new(format!(
                            "create symlink /{normalized}: {e}"
                        )));
                    }
                }
                apply_metadata(
                    &normalized,
                    &destination,
                    mode,
                    uid,
                    gid,
                    mtime,
                    true,
                    &meta.xattrs,
                    ids,
                )?;
                if header_size != 0 {
                    skip_data(&mut source, header_size, &mut hash, &mut processed)?;
                }
            }
            b'1' => {
                let target_name = normalize_member(&link)?;
                if target_name.is_empty() {
                    return Err(BuildError::new(format!(
                        "hardlink /{normalized} has invalid target"
                    )));
                }
                let (target_parent, target_leaf) = split_member(&target_name)?;
                if !validate_existing_parents(root, &target_parent)? {
                    return Err(BuildError::new(format!(
                        "hardlink /{normalized} target /{target_name} does not exist"
                    )));
                }
                if target_leaf.starts_with(".wh.") || target_leaf.is_empty() {
                    return Err(BuildError::new(format!(
                        "hardlink /{normalized} has an invalid target"
                    )));
                }
                let target = root.join(&target_name);
                let target_meta = fs::symlink_metadata(&target).map_err(|e| {
                    BuildError::new(format!("hardlink /{normalized} target /{target_name}: {e}"))
                })?;
                if !target_meta.is_file() || target_meta.file_type().is_symlink() {
                    return Err(BuildError::new(format!(
                        "hardlink /{normalized} target /{target_name} is not a regular file"
                    )));
                }
                match fs::hard_link(&target, &destination) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        remove_for_file(&destination)?;
                        fs::hard_link(&target, &destination).map_err(|e| {
                            BuildError::new(format!("create hardlink /{normalized}: {e}"))
                        })?;
                    }
                    Err(e) => {
                        return Err(BuildError::new(format!(
                            "create hardlink /{normalized}: {e}"
                        )));
                    }
                }
                if header_size != 0 {
                    skip_data(&mut source, header_size, &mut hash, &mut processed)?;
                }
            }
            b'3' | b'4' | b'6' => {
                // Device nodes and FIFOs are not materialized in the build
                // tree. Rejecting them would break some base images, and
                // creating them is unnecessary for RUN steps.
                if header_size != 0 {
                    skip_data(&mut source, header_size, &mut hash, &mut processed)?;
                }
            }
            other => {
                return Err(BuildError::new(format!(
                    "unsupported tar entry type '{}' at /{normalized}",
                    other as char
                )));
            }
        }
    }
    for dir in dirs.into_iter().rev() {
        if let Some(file) = open_dir_beneath(root, &dir.relative)? {
            apply_dir_metadata_fd(&file, &dir, ids);
        }
    }
    if let Some(expected) = expected_diff {
        let actual = format!("sha256:{}", hex::encode(hash.unwrap().finalize()));
        if actual != expected {
            return Err(BuildError::new(format!(
                "layer uncompressed digest mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    Ok(())
}

enum BlockRead {
    Full,
    Eof,
}

fn read_block<R: Read>(
    source: &mut R,
    buffer: &mut [u8; BLOCK],
    hash: &mut Option<sha2::Sha256>,
    processed: &mut u64,
) -> Result<BlockRead> {
    let mut filled = 0usize;
    while filled < BLOCK {
        match source.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 => return Ok(BlockRead::Eof),
            Ok(0) => {
                return Err(BuildError::new("truncated tar header"));
            }
            Ok(n) => {
                if let Some(hash) = hash {
                    use sha2::Digest;
                    hash.update(&buffer[filled..filled + n]);
                }
                *processed += n as u64;
                filled += n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(BuildError::new(format!("read tar header: {e}"))),
        }
    }
    Ok(BlockRead::Full)
}

fn read_data<R: Read>(
    source: &mut R,
    size: u64,
    hash: &mut Option<sha2::Sha256>,
    processed: &mut u64,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut remaining = size;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        source
            .read_exact(&mut buf[..want])
            .map_err(|e| BuildError::new(format!("truncated tar entry data: {e}")))?;
        if let Some(hash) = hash {
            use sha2::Digest;
            hash.update(&buf[..want]);
        }
        *processed += want as u64;
        out.extend_from_slice(&buf[..want]);
        remaining -= want as u64;
    }
    Ok(())
}

fn skip_data<R: Read>(
    source: &mut R,
    size: u64,
    hash: &mut Option<sha2::Sha256>,
    processed: &mut u64,
) -> Result<()> {
    let mut remaining = size;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        source
            .read_exact(&mut buf[..want])
            .map_err(|e| BuildError::new(format!("truncated tar entry data: {e}")))?;
        if let Some(hash) = hash {
            use sha2::Digest;
            hash.update(&buf[..want]);
        }
        *processed += want as u64;
        remaining -= want as u64;
    }
    Ok(())
}

fn skip_padding<R: Read>(
    source: &mut R,
    size: u64,
    hash: &mut Option<sha2::Sha256>,
    processed: &mut u64,
) -> Result<()> {
    let padding = (BLOCK - (size % BLOCK as u64) as usize) % BLOCK;
    if padding > 0 {
        let mut buf = [0u8; BLOCK];
        source
            .read_exact(&mut buf[..padding])
            .map_err(|e| BuildError::new(format!("truncated tar padding: {e}")))?;
        if let Some(hash) = hash {
            use sha2::Digest;
            hash.update(&buf[..padding]);
        }
        *processed += padding as u64;
    }
    Ok(())
}

fn copy_file_data<R: Read>(
    source: &mut R,
    size: u64,
    destination: &mut File,
    hash: &mut Option<sha2::Sha256>,
    processed: &mut u64,
) -> Result<()> {
    let mut remaining = size;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        source
            .read_exact(&mut buf[..want])
            .map_err(|e| BuildError::new(format!("truncated tar entry data: {e}")))?;
        if let Some(hash) = hash {
            use sha2::Digest;
            hash.update(&buf[..want]);
        }
        *processed += want as u64;
        destination.write_all(&buf[..want])?;
        remaining -= want as u64;
    }
    Ok(())
}

fn parse_number(field: &[u8]) -> Result<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        let mut value = 0u64;
        for (i, b) in field.iter().enumerate() {
            if i == 0 {
                value = u64::from(b & 0x7f);
            } else {
                value = value
                    .checked_shl(8)
                    .and_then(|v| v.checked_add(u64::from(*b)))
                    .ok_or_else(|| BuildError::new("tar number overflow"))?;
            }
        }
        return Ok(value);
    }
    let end = field
        .iter()
        .position(|b| *b == 0 || *b == b' ')
        .unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end]).unwrap_or("");
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text.trim(), 8)
        .map_err(|_| BuildError::new(format!("invalid tar octal field '{text}'")))
}

fn verify_checksum(header: &[u8; BLOCK]) -> Result<()> {
    let stored = parse_number(&header[148..156])?;
    let mut sum = 0u64;
    for (i, b) in header.iter().enumerate() {
        if (148..156).contains(&i) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(*b);
        }
    }
    if stored != sum {
        return Err(BuildError::new("invalid tar header checksum"));
    }
    Ok(())
}

fn c_string(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn tar_header_path(header: &[u8; BLOCK]) -> String {
    let name = c_string(&header[0..100]);
    let magic = &header[257..263];
    if magic == b"ustar\0" {
        let prefix = c_string(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

fn tar_header_link(header: &[u8; BLOCK]) -> String {
    c_string(&header[157..257])
}

fn parse_pax(data: &[u8]) -> Result<PaxOverrides> {
    let mut overrides = PaxOverrides::default();
    let mut at = 0usize;
    while at < data.len() {
        let space = data[at..]
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| BuildError::new("invalid PAX record"))?;
        let len_text = std::str::from_utf8(&data[at..at + space])
            .map_err(|_| BuildError::new("invalid PAX length"))?;
        let len: usize = len_text
            .parse()
            .map_err(|_| BuildError::new("invalid PAX length"))?;
        if len < space + 2 || at + len > data.len() {
            return Err(BuildError::new("invalid PAX record length"));
        }
        let record = &data[at + space + 1..at + len];
        if record.last() != Some(&b'\n') {
            return Err(BuildError::new("PAX record missing newline"));
        }
        let body = &record[..record.len() - 1];
        let eq = body
            .iter()
            .position(|b| *b == b'=')
            .ok_or_else(|| BuildError::new("invalid PAX key/value"))?;
        let key =
            std::str::from_utf8(&body[..eq]).map_err(|_| BuildError::new("invalid PAX key"))?;
        let value = &body[eq + 1..];
        match key {
            "path" => overrides.path = Some(String::from_utf8_lossy(value).into_owned()),
            "linkpath" => overrides.linkpath = Some(String::from_utf8_lossy(value).into_owned()),
            "size" => {
                overrides.size = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| BuildError::new("invalid PAX size"))?,
                );
            }
            "uid" => {
                overrides.uid = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| BuildError::new("invalid PAX uid"))?,
                );
            }
            "gid" => {
                overrides.gid = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .ok_or_else(|| BuildError::new("invalid PAX gid"))?,
                );
            }
            "mtime" => {
                if let Ok(text) = std::str::from_utf8(value) {
                    if let Ok(v) = text.parse::<f64>() {
                        overrides.mtime = Some(v.floor() as i64);
                    }
                }
            }
            _ => {
                if let Some(attr) = key.strip_prefix("SCHILY.xattr.") {
                    overrides.xattrs.push((attr.to_string(), value.to_vec()));
                }
            }
        }
        at += len;
    }
    Ok(overrides)
}

fn normalize_member(name: &str) -> Result<String> {
    if name.contains('\0') {
        return Err(BuildError::new("tar entry path contains NUL"));
    }
    if name.starts_with('/') {
        return Err(BuildError::new(format!("absolute tar entry path '{name}'")));
    }
    let mut parts = Vec::new();
    for part in name.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                return Err(BuildError::new(format!(
                    "tar entry path escapes root '{name}'"
                )));
            }
            other => {
                if other.contains('\0') {
                    return Err(BuildError::new("tar entry path contains NUL"));
                }
                parts.push(other);
            }
        }
    }
    Ok(parts.join("/"))
}

fn split_member(normalized: &str) -> Result<(String, String)> {
    match normalized.rsplit_once('/') {
        Some((parent, leaf)) => Ok((parent.to_string(), leaf.to_string())),
        None => Ok((String::new(), normalized.to_string())),
    }
}

/// Validate existing parent directories without creating anything. Returns
/// false when a parent does not exist, so whiteouts of absent paths no-op.
fn validate_existing_parents(root: &Path, parent: &str) -> Result<bool> {
    if parent.is_empty() {
        return Ok(true);
    }
    let mut current = root.to_path_buf();
    for part in parent.split('/') {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(BuildError::new(format!(
                        "layer path traverses non-directory '/{}'",
                        current.strip_prefix(root).unwrap_or(&current).display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

fn ensure_parent_dirs(root: &Path, parent: &str) -> Result<()> {
    if parent.is_empty() {
        return Ok(());
    }
    let mut current = root.to_path_buf();
    for part in parent.split('/') {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(BuildError::new(format!(
                        "layer path traverses non-directory '/{}'",
                        current.strip_prefix(root).unwrap_or(&current).display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                let _ = fs::set_permissions(&current, fs::Permissions::from_mode(0o755));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_for_file(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn apply_whiteout(
    root: &Path,
    parent: &str,
    leaf: &str,
    created: &std::collections::HashSet<String>,
) -> Result<()> {
    let dir = if parent.is_empty() {
        root.to_path_buf()
    } else {
        root.join(parent)
    };
    if leaf == ".wh..wh..opq" {
        let meta = match fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(BuildError::new("opaque whiteout marker is not a directory"));
        }
        remove_opaque_children(&dir, parent, created)?;
        return Ok(());
    }
    let target = leaf
        .strip_prefix(".wh.")
        .ok_or_else(|| BuildError::new("invalid whiteout name"))?;
    if target.is_empty() || target.contains('/') || target == "." || target == ".." {
        return Err(BuildError::new("invalid whiteout target"));
    }
    let relative = if parent.is_empty() {
        target.to_string()
    } else {
        format!("{parent}/{target}")
    };
    let path = dir.join(target);
    if !created_under(created, &relative) {
        remove_path(&path)?;
    } else if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.is_dir()
        && !meta.file_type().is_symlink()
    {
        remove_opaque_children(&path, &relative, created)?;
    }
    Ok(())
}

fn created_under(created: &std::collections::HashSet<String>, relative: &str) -> bool {
    created.contains(relative)
        || created.iter().any(|path| {
            path.len() > relative.len()
                && path.starts_with(relative)
                && path.as_bytes()[relative.len()] == b'/'
        })
}

fn remove_opaque_children(
    dir: &Path,
    relative: &str,
    created: &std::collections::HashSet<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| BuildError::new("opaque whiteout entry is not UTF-8"))?;
        let child_relative = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            remove_opaque_children(&path, &child_relative, created)?;
            if !created_under(created, &child_relative) {
                let _ = fs::remove_dir(&path);
            }
        } else if !created_under(created, &child_relative) {
            remove_path(&path)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_metadata(
    _normalized: &str,
    path: &Path,
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: i64,
    symlink: bool,
    xattrs: &[(String, Vec<u8>)],
    ids: IdMap2,
) -> Result<()> {
    if !symlink {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777));
    }
    apply_chown_xattrs(path, uid, gid, xattrs, ids);
    apply_mtime(path, mtime, symlink);
    Ok(())
}

fn open_dir_beneath(root: &Path, relative: &str) -> Result<Option<File>> {
    let root_c = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| BuildError::new("extraction root contains NUL"))?;
    let mut fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(BuildError::new(format!(
            "open extraction root {}: {}",
            root.display(),
            io::Error::last_os_error()
        )));
    }
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        let part_c = CString::new(part.as_bytes())
            .map_err(|_| BuildError::new("directory metadata path contains NUL"))?;
        let next = unsafe {
            libc::openat(
                fd,
                part_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(fd);
        }
        if next < 0 {
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(BuildError::new(format!(
                "refuse directory metadata for /{relative}: path traverses a symlink or non-directory ({err})"
            )));
        }
        fd = next;
    }
    Ok(Some(unsafe { File::from_raw_fd(fd) }))
}

fn apply_dir_metadata_fd(file: &File, dir: &DirMeta, ids: IdMap2) {
    let fd = file.as_raw_fd();
    unsafe {
        libc::fchmod(fd, (dir.mode & 0o7777) as libc::mode_t);
    }
    if dir.uid < ids.uids && dir.gid < ids.gids {
        unsafe {
            libc::fchown(fd, dir.uid as libc::uid_t, dir.gid as libc::gid_t);
        }
    }
    #[cfg(target_os = "linux")]
    for (name, value) in &dir.xattrs {
        if !name.starts_with("user.") {
            continue;
        }
        if let Ok(cname) = CString::new(name.as_bytes()) {
            unsafe {
                libc::fsetxattr(fd, cname.as_ptr(), value.as_ptr().cast(), value.len(), 0);
            }
        }
    }
    let times = [
        libc::timespec {
            tv_sec: dir.mtime,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: dir.mtime,
            tv_nsec: 0,
        },
    ];
    unsafe {
        libc::futimens(fd, times.as_ptr());
    }
}

fn apply_chown_xattrs(path: &Path, uid: u64, gid: u64, xattrs: &[(String, Vec<u8>)], ids: IdMap2) {
    if uid < ids.uids
        && gid < ids.gids
        && let Ok(cpath) = CString::new(path.as_os_str().as_bytes())
    {
        unsafe {
            libc::lchown(cpath.as_ptr(), uid as libc::uid_t, gid as libc::gid_t);
        }
    }
    #[cfg(target_os = "linux")]
    for (name, value) in xattrs {
        if !name.starts_with("user.") {
            // Keep only unprivileged user xattrs; capabilities and security
            // labels are not needed in the build tree.
            continue;
        }
        if let (Ok(cpath), Ok(cname)) = (
            CString::new(path.as_os_str().as_bytes()),
            CString::new(name.as_bytes()),
        ) {
            unsafe {
                libc::lsetxattr(
                    cpath.as_ptr(),
                    cname.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                );
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (xattrs, ids);
}

fn apply_mtime(path: &Path, mtime: i64, symlink: bool) {
    if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
        let times = [
            libc::timespec {
                tv_sec: mtime,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: mtime,
                tv_nsec: 0,
            },
        ];
        let flags = if symlink {
            libc::AT_SYMLINK_NOFOLLOW
        } else {
            0
        };
        unsafe {
            libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), flags);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Store, sha256_hex};
    use crate::tarwrite::{Entry, EntryKind, TarWriter};

    fn make_layer(store: &Store, build: impl FnOnce(&mut TarWriter<File>)) -> Layer {
        let (path, file) = store.scratch_file("test-layer").unwrap();
        let mut writer = TarWriter::new(file);
        build(&mut writer);
        writer.finish().unwrap();
        let bytes = fs::read(&path).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&bytes));
        let layer = store.store_layer_from_tar(&path, &diff_id).unwrap();
        fs::remove_file(path).unwrap();
        layer
    }

    #[test]
    fn unprivileged_builds_only_map_the_callers_ids() {
        let ids = IdMap2::for_parent(1001, 1001);
        assert_eq!((ids.uids, ids.gids), (1, 1));
        assert_eq!(IdMap2::for_parent(0, 1001).gids, 1);
        let root = IdMap2::for_parent(0, 0);
        assert_eq!(root.uids, mapped_ids("/proc/self/uid_map"));
        assert_eq!(root.gids, mapped_ids("/proc/self/gid_map"));
    }

    #[test]
    fn extracts_files_symlinks_hardlinks_and_whiteouts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let layer1 = make_layer(&store, |writer| {
            writer
                .add_empty(&Entry {
                    path: "etc/".into(),
                    kind: EntryKind::Directory,
                    mode: 0o755,
                    ..Default::default()
                })
                .unwrap();
            writer
                .write_file(
                    &Entry {
                        path: "etc/a".into(),
                        mode: 0o640,
                        size: 5,
                        mtime: 123,
                        ..Default::default()
                    },
                    &b"hello"[..],
                )
                .unwrap();
            writer
                .write_file(
                    &Entry {
                        path: "etc/b".into(),
                        mode: 0o600,
                        size: 3,
                        ..Default::default()
                    },
                    &b"old"[..],
                )
                .unwrap();
            writer
                .add_empty(&Entry {
                    path: "etc/link".into(),
                    kind: EntryKind::Symlink,
                    link: "a".into(),
                    mode: 0o777,
                    ..Default::default()
                })
                .unwrap();
            writer
                .add_empty(&Entry {
                    path: "etc/hard".into(),
                    kind: EntryKind::Hardlink,
                    link: "etc/a".into(),
                    mode: 0o640,
                    ..Default::default()
                })
                .unwrap();
        });
        let root = dir.path().join("root");
        unpack_blob(&store, &layer1, &root, IdMap2::detect(), true).unwrap();
        assert_eq!(fs::read(root.join("etc/a")).unwrap(), b"hello");
        assert_eq!(
            fs::read_link(root.join("etc/link"))
                .unwrap()
                .to_str()
                .unwrap(),
            "a"
        );
        assert_eq!(
            fs::metadata(root.join("etc/hard")).unwrap().ino(),
            fs::metadata(root.join("etc/a")).unwrap().ino()
        );
        assert_eq!(
            fs::metadata(root.join("etc/a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );

        let layer2 = make_layer(&store, |writer| {
            writer
                .write_file(
                    &Entry {
                        path: "etc/.wh.b".into(),
                        mode: 0o644,
                        size: 0,
                        ..Default::default()
                    },
                    &[][..],
                )
                .unwrap();
            writer
                .write_file(
                    &Entry {
                        path: "etc/c".into(),
                        mode: 0o644,
                        size: 2,
                        ..Default::default()
                    },
                    &b"ok"[..],
                )
                .unwrap();
        });
        unpack_blob(&store, &layer2, &root, IdMap2::detect(), true).unwrap();
        assert!(!root.join("etc/b").exists());
        assert_eq!(fs::read(root.join("etc/c")).unwrap(), b"ok");

        let layer3 = make_layer(&store, |writer| {
            writer
                .write_file(
                    &Entry {
                        path: "etc/.wh..wh..opq".into(),
                        mode: 0o644,
                        size: 0,
                        ..Default::default()
                    },
                    &[][..],
                )
                .unwrap();
            writer
                .write_file(
                    &Entry {
                        path: "etc/new".into(),
                        mode: 0o644,
                        size: 1,
                        ..Default::default()
                    },
                    &b"n"[..],
                )
                .unwrap();
        });
        unpack_blob(&store, &layer3, &root, IdMap2::detect(), true).unwrap();
        let names: Vec<_> = fs::read_dir(root.join("etc"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["new"]);
    }

    #[test]
    fn preserves_same_layer_additions_before_opaque_whiteout() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let root = dir.path().join("root");
        let layer1 = make_layer(&store, |writer| {
            writer
                .write_file(
                    &Entry {
                        path: "app/old".into(),
                        mode: 0o644,
                        size: 3,
                        ..Default::default()
                    },
                    &b"old"[..],
                )
                .unwrap();
        });
        unpack_blob(&store, &layer1, &root, IdMap2::detect(), true).unwrap();
        let layer2 = make_layer(&store, |writer| {
            writer
                .write_file(
                    &Entry {
                        path: "app/new".into(),
                        mode: 0o644,
                        size: 3,
                        ..Default::default()
                    },
                    &b"new"[..],
                )
                .unwrap();
            writer
                .write_file(
                    &Entry {
                        path: "app/.wh..wh..opq".into(),
                        mode: 0o644,
                        size: 0,
                        ..Default::default()
                    },
                    &[][..],
                )
                .unwrap();
        });
        unpack_blob(&store, &layer2, &root, IdMap2::detect(), true).unwrap();
        assert_eq!(fs::read(root.join("app/new")).unwrap(), b"new");
        assert!(!root.join("app/old").exists());
    }

    #[test]
    fn refuses_directory_metadata_through_same_layer_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        fs::write(&outside, b"keep").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        let (path, file) = store.scratch_file("pivot").unwrap();
        let mut writer = TarWriter::new(file);
        writer
            .add_empty(&Entry {
                path: "pivot".into(),
                kind: EntryKind::Directory,
                mode: 0o4777,
                ..Default::default()
            })
            .unwrap();
        writer
            .add_empty(&Entry {
                path: "pivot".into(),
                kind: EntryKind::Symlink,
                link: outside.to_string_lossy().into_owned(),
                mode: 0o777,
                ..Default::default()
            })
            .unwrap();
        writer.finish().unwrap();
        let result = unpack_raw_tar(&path, &root, IdMap2::detect());
        assert!(
            result.is_err(),
            "symlinked directory metadata must be rejected"
        );
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    #[test]
    fn rejects_traversal_and_bad_diff_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let layer = make_layer(&store, |writer| {
            writer
                .write_file(
                    &Entry {
                        path: "good".into(),
                        mode: 0o644,
                        size: 1,
                        ..Default::default()
                    },
                    &b"x"[..],
                )
                .unwrap();
        });
        let root = dir.path().join("root");
        let mut bad = layer.clone();
        bad.diff_id = format!("sha256:{}", "0".repeat(64));
        assert!(
            unpack_blob(&store, &bad, &root, IdMap2::detect(), true)
                .unwrap_err()
                .to_string()
                .contains("digest mismatch")
        );

        let (path, file) = store.scratch_file("evil").unwrap();
        let writer = TarWriter::new(file);
        // Write a raw header with ../escape.
        let mut header = [0u8; 512];
        header[..10].copy_from_slice(b"../escape\0");
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        header[124..136].copy_from_slice(b"00000000001\0");
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..262].copy_from_slice(b"ustar");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        let text = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(text.as_bytes());
        // Use writer's inner stream directly through a raw file, since TarWriter
        // validates paths.
        drop(writer);
        let mut raw = File::create(&path).unwrap();
        raw.write_all(&header).unwrap();
        raw.write_all(b"x").unwrap();
        raw.write_all(&[0u8; 511]).unwrap();
        raw.write_all(&[0u8; 1024]).unwrap();
        drop(raw);
        let result = unpack_raw_tar(&path, &root, IdMap2::detect());
        assert!(result.is_err());
    }
}
