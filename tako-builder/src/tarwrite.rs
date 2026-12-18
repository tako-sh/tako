//! Minimal streaming POSIX tar writer with PAX extended headers.
use std::io::{self, Write};

use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Regular,
    Directory,
    Symlink,
    Hardlink,
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub path: String,
    pub kind: EntryKind,
    pub link: String,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub mtime: i64,
    pub size: u64,
    pub xattrs: Vec<(String, Vec<u8>)>,
}

impl Default for EntryKind {
    fn default() -> Self {
        Self::Regular
    }
}

pub struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    pub fn finish(self) -> (W, [u8; 32], u64) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        (self.inner, digest, self.written)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub struct TarWriter<W: Write> {
    out: W,
    finished: bool,
}

impl<W: Write> TarWriter<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            finished: false,
        }
    }

    pub fn header(&mut self, entry: &Entry) -> io::Result<()> {
        let trimmed = entry.path.trim_start_matches('/');
        let path = if entry.kind == EntryKind::Directory {
            trimmed.trim_end_matches('/')
        } else {
            trimmed
        };
        if path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty tar entry path",
            ));
        }
        if path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid tar path '{path}'"),
            ));
        }
        let link = entry.link.as_str();
        let size = if entry.kind == EntryKind::Regular {
            entry.size
        } else {
            0
        };
        let mut pax: Vec<u8> = Vec::new();
        let path_bytes = path.as_bytes();
        let long_path = path_bytes.len() > 100;
        let long_link = link.len() > 100;
        if long_path {
            pax_record(&mut pax, "path", path_bytes);
        }
        if long_link {
            pax_record(&mut pax, "linkpath", link.as_bytes());
        }
        if entry.uid > 2_097_151 {
            pax_record(&mut pax, "uid", entry.uid.to_string().as_bytes());
        }
        if entry.gid > 2_097_151 {
            pax_record(&mut pax, "gid", entry.gid.to_string().as_bytes());
        }
        if size > 8_589_934_591 {
            pax_record(&mut pax, "size", size.to_string().as_bytes());
        }
        if entry.mtime < 0 || entry.mtime > 8_589_934_591 {
            pax_record(&mut pax, "mtime", entry.mtime.to_string().as_bytes());
        }
        for (name, value) in &entry.xattrs {
            let key = format!("SCHILY.xattr.{name}");
            let mut record = key.into_bytes();
            record.push(b'=');
            record.extend_from_slice(value);
            pax_record_raw(&mut pax, &record);
        }
        if !pax.is_empty() {
            let pax_entry = Entry {
                path: "PaxHeaders/entry".into(),
                kind: EntryKind::Regular,
                size: pax.len() as u64,
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 0,
                ..Default::default()
            };
            self.block_header(&pax_entry, b'x', "PaxHeaders/entry", "")?;
            self.out.write_all(&pax)?;
            self.pad(pax.len() as u64)?;
        }
        let header_name = if long_path { "PaxEntry" } else { path };
        let header_link = if long_link { "" } else { link };
        let typeflag = match entry.kind {
            EntryKind::Regular => b'0',
            EntryKind::Hardlink => b'1',
            EntryKind::Symlink => b'2',
            EntryKind::Directory => b'5',
        };
        self.block_header(entry, typeflag, header_name, header_link)?;
        Ok(())
    }

    fn block_header(
        &mut self,
        entry: &Entry,
        typeflag: u8,
        name: &str,
        link: &str,
    ) -> io::Result<()> {
        let mut block = [0u8; 512];
        let name_bytes = name.as_bytes();
        if name_bytes.len() > 100 || link.len() > 100 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tar header path too long without PAX",
            ));
        }
        block[..name_bytes.len()].copy_from_slice(name_bytes);
        octal(&mut block, 100, 7, u64::from(entry.mode & 0o7777));
        octal(
            &mut block,
            108,
            7,
            if entry.uid > 2_097_151 { 0 } else { entry.uid },
        );
        octal(
            &mut block,
            116,
            7,
            if entry.gid > 2_097_151 { 0 } else { entry.gid },
        );
        let size = if entry.kind == EntryKind::Regular {
            entry.size
        } else {
            0
        };
        octal(
            &mut block,
            124,
            11,
            if size > 8_589_934_591 { 0 } else { size },
        );
        octal(
            &mut block,
            136,
            11,
            if entry.mtime < 0 || entry.mtime > 8_589_934_591 {
                0
            } else {
                entry.mtime as u64
            },
        );
        block[148..156].fill(b' ');
        block[156] = typeflag;
        block[157..157 + link.len()].copy_from_slice(link.as_bytes());
        block[257..262].copy_from_slice(b"ustar");
        block[262] = 0;
        block[263] = b'0';
        block[264] = b'0';
        let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
        octal(&mut block, 148, 6, u64::from(sum));
        block[154] = 0;
        block[155] = b' ';
        self.out.write_all(&block)
    }

    pub fn write_file(&mut self, entry: &Entry, mut source: impl io::Read) -> io::Result<()> {
        self.header(entry)?;
        if entry.kind == EntryKind::Regular {
            let copied = io::copy(&mut source, &mut self.out)?;
            if copied != entry.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "tar file '{}' changed while reading: expected {} bytes, got {copied}",
                        entry.path, entry.size
                    ),
                ));
            }
            self.pad(entry.size)?;
        }
        Ok(())
    }

    pub fn add_empty(&mut self, entry: &Entry) -> io::Result<()> {
        self.write_file(entry, io::empty())
    }

    pub fn pad(&mut self, size: u64) -> io::Result<()> {
        let remainder = (size % 512) as usize;
        if remainder != 0 {
            let zeros = [0u8; 512];
            self.out.write_all(&zeros[..512 - remainder])?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        if !self.finished {
            self.out.write_all(&[0u8; 1024])?;
            self.out.flush()?;
            self.finished = true;
        }
        Ok(self.out)
    }
}

fn octal(block: &mut [u8; 512], start: usize, digits: usize, mut number: u64) {
    for i in (0..digits).rev() {
        block[start + i] = b'0' + (number % 8) as u8;
        number /= 8;
    }
}

fn pax_record(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    let mut body = Vec::with_capacity(key.len() + value.len() + 1);
    body.extend_from_slice(key.as_bytes());
    body.push(b'=');
    body.extend_from_slice(value);
    pax_record_raw(out, &body);
}

fn pax_record_raw(out: &mut Vec<u8>, body_without_length: &[u8]) {
    // The length covers its own digits, the space, the body and the newline.
    let fixed = body_without_length.len() + 2;
    let mut digits = 1;
    loop {
        let len = fixed + digits;
        let actual = len.to_string().len();
        if actual == digits {
            out.extend_from_slice(len.to_string().as_bytes());
            out.push(b' ');
            out.extend_from_slice(body_without_length);
            out.push(b'\n');
            return;
        }
        digits = actual;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_pax_records_with_self_lengths() {
        let mut pax = Vec::new();
        pax_record(&mut pax, "path", b"long");
        assert_eq!(pax, b"13 path=long\n");
    }

    #[test]
    fn tar_entries_roundtrip_through_tar_crate() {
        let mut buf = Vec::new();
        let mut writer = TarWriter::new(&mut buf);
        writer
            .add_empty(&Entry {
                path: "dir/".into(),
                kind: EntryKind::Directory,
                mode: 0o755,
                ..Default::default()
            })
            .unwrap();
        let long = "a/".repeat(70) + "file";
        writer
            .write_file(
                &Entry {
                    path: long.clone(),
                    kind: EntryKind::Regular,
                    mode: 0o644,
                    size: 5,
                    uid: 3_000_000,
                    gid: 4_000_000,
                    ..Default::default()
                },
                &b"hello"[..],
            )
            .unwrap();
        writer.finish().unwrap();
        let mut archive = tar::Archive::new(&buf[..]);
        let entries: Vec<_> = archive.entries().unwrap().map(|e| e.unwrap()).collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].path().unwrap().to_string_lossy(), long);
        assert_eq!(entries[1].header().uid().unwrap(), 3_000_000);
        assert_eq!(entries[1].size(), 5);
    }
}
