//! Turn Tako's already verified, single-image Docker-save transport into a
//! local OCI graph. No archive name is ever used as a destination path.
use super::{
    admission::{METADATA, write_json},
    check, parse_id, sha,
};
use oci_spec::image::{Descriptor, Digest, MediaType};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::{
    fs::{self, File},
    io::{Error, Read, Result, Write},
    path::Path,
};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Bundle {
    config: String,
    repo_tags: Vec<String>,
    layers: Vec<String>,
}

fn json_member(entry: &mut tar::Entry<'_, File>, name: &str) -> Result<Vec<u8>> {
    check(
        entry.header().entry_type().is_file()
            && entry.path()? == Path::new(name)
            && entry.size() <= METADATA,
        "invalid Docker-save metadata member",
    )?;
    let mut data = Vec::new();
    entry.read_to_end(&mut data)?;
    check(
        data.len() as u64 == entry.size(),
        "truncated Docker-save metadata",
    )?;
    Ok(data)
}

fn put(objects: &Path, data: &[u8], media: MediaType) -> Result<Descriptor> {
    let hex = sha(data);
    fs::write(objects.join(&hex), data)?;
    Ok(Descriptor::new(
        media,
        data.len() as u64,
        format!("sha256:{hex}")
            .parse::<Digest>()
            .map_err(Error::other)?,
    ))
}

pub(super) fn convert(file: File, layout: &Path, expected: &str) -> Result<String> {
    let expected = parse_id(expected)?;
    let meta = file.metadata()?;
    check(
        meta.is_file() && meta.len() <= 512 * 1024 * 1024,
        "invalid Docker-save file",
    )?;
    let objects = layout.join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    let mut archive = tar::Archive::new(file);
    let mut entries = archive.entries()?.raw(true);
    let mut next = || {
        entries
            .next()
            .ok_or_else(|| Error::other("incomplete Docker-save archive"))?
    };
    let [bundle]: [Bundle; 1] =
        serde_json::from_slice(&json_member(&mut next()?, "manifest.json")?)?;
    check(
        bundle.config == "config.json"
            && bundle.repo_tags.is_empty()
            && bundle.layers.len() <= 1024,
        "invalid Docker-save manifest",
    )?;
    let config = json_member(&mut next()?, "config.json")?;
    check(
        sha(&config) == expected,
        "Docker-save config digest mismatch",
    )?;
    let config = put(&objects, &config, MediaType::ImageConfig)?;
    let mut layers = Vec::new();
    for (index, name) in bundle.layers.iter().enumerate() {
        let mut entry = next()?;
        check(
            name == &format!("layers/{index}.tar")
                && entry.header().entry_type().is_file()
                && entry.path()? == Path::new(name)
                && (4..=meta.len()).contains(&entry.size()),
            "invalid Docker-save layer member",
        )?;
        let mut output = tempfile::NamedTempFile::new_in(layout)?;
        let mut prefix = [0; 4];
        entry.read_exact(&mut prefix)?;
        let media = match prefix {
            [0x28, 0xb5, 0x2f, 0xfd] => MediaType::ImageLayerZstd,
            [0x1f, 0x8b, _, _] => MediaType::ImageLayerGzip,
            _ => MediaType::ImageLayer,
        };
        let mut hash = Sha256::new();
        hash.update(prefix);
        output.write_all(&prefix)?;
        let mut buf = [0; 65536];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            output.write_all(&buf[..n])?;
        }
        check(
            output.as_file().metadata()?.len() == entry.size(),
            "truncated Docker-save layer",
        )?;
        let hex = hex::encode(hash.finalize());
        output.persist(objects.join(&hex)).map_err(|e| e.error)?;
        layers.push(Descriptor::new(
            media,
            entry.size(),
            format!("sha256:{hex}")
                .parse::<Digest>()
                .map_err(Error::other)?,
        ));
    }
    check(entries.next().is_none(), "unexpected Docker-save member")?;
    let mut tail = archive.into_inner();
    let mut buf = [0; 8192];
    loop {
        let n = tail.read(&mut buf)?;
        if n == 0 {
            break;
        }
        check(
            buf[..n].iter().all(|&b| b == 0),
            "trailing Docker-save data",
        )?;
    }
    let descriptor = write_json(
        &objects,
        &json!({
            "schemaVersion":2,"mediaType":MediaType::ImageManifest,"config":config,"layers":layers
        }),
        MediaType::ImageManifest,
    )?;
    Ok(descriptor.digest().to_string())
}
