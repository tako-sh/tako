//! Authenticate the complete compressed object before opening any archive entry.
use super::{FILES, Mode, Result, Version, digest, numbers, trust};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Write, path::Path, time::Duration};

const BASE: &str = "https://github.com/tako-sh/tako/releases/download/latest";
const MAX_BYTES: u64 = 512 * 1024 * 1024;

async fn fetch(
    client: &reqwest::Client,
    name: &str,
    limit: u64,
    mut writer: impl Write,
) -> Result<()> {
    let mut response = client
        .get(format!("{BASE}/{name}"))
        .send()
        .await?
        .error_for_status()?;
    let mut remaining = limit;
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or("oversized download")?;
        writer.write_all(&chunk)?;
    }
    Ok(())
}

pub(super) struct Download {
    pub bundle: tempfile::TempDir,
    pub id: String,
    pub manifest: [u8; 32],
}

fn channel(base: &Version, mode: Mode) -> Result<String> {
    if mode == Mode::Automatic {
        let [major, minor, _] = numbers(&base.version)?;
        Ok(format!("patch-{major}.{minor}-"))
    } else {
        Ok(String::new())
    }
}

pub(super) async fn verified(
    root: &Path,
    installed: &str,
    base: &Version,
    mode: Mode,
) -> Result<Option<Download>> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(180))
        .connect_timeout(Duration::from_secs(10))
        .user_agent("tako-updater")
        .build()?;
    let name = format!("tako-server-linux-{}-glibc.tar.zst", std::env::consts::ARCH);
    // These are download aliases only. The signed manifest names the original
    // archives. Development builds never overwrite a line's last safe patch.
    let prefix = channel(base, mode)?;
    let checksums = format!("{prefix}tako-server-sha256s.txt");
    let (mut manifest, mut rsa, mut pq) = (Vec::new(), Vec::new(), Vec::new());
    if let Err(error) = fetch(&client, &checksums, 65536, &mut manifest).await {
        // No approved patch has been published for this line yet.
        if mode == Mode::Automatic
            && error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(reqwest::StatusCode::NOT_FOUND)
        {
            return Ok(None);
        }
        return Err(error);
    }
    fetch(&client, &format!("{checksums}.sig"), 384, &mut rsa).await?;
    fetch(
        &client,
        &format!("{checksums}.ml-dsa-65.sig"),
        3309,
        &mut pq,
    )
    .await?;
    trust::verify(&manifest, &rsa, &pq)?;
    let id = trust::checksum(&manifest, &name)?;
    // The release directory is named by the signed archive digest. A
    // routine poll needs just the manifest and both signatures.
    if id == installed {
        return Ok(None);
    }
    let mut payload = tempfile::NamedTempFile::new_in(root)?;
    fetch(&client, &format!("{prefix}{name}"), MAX_BYTES, &mut payload).await?;
    if hex::encode(digest(payload.path())?) != id {
        return Err("release archive checksum mismatch".into());
    }
    let bundle = tempfile::tempdir_in(root)?;
    let decoder = zstd::Decoder::new(File::open(payload.path())?)?;
    unpack(decoder, bundle.path())?;
    Ok(Some(Download {
        bundle,
        id,
        manifest: Sha256::digest(&manifest).into(),
    }))
}

fn unpack(input: impl std::io::Read, dir: &Path) -> Result<()> {
    let mut remaining = MAX_BYTES * 2;
    let mut archive = tar::Archive::new(input);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if !FILES.iter().any(|file| path.as_os_str() == *file) {
            continue;
        }
        if !entry.header().entry_type().is_file() || entry.size() == 0 {
            return Err("invalid release entry".into());
        }
        remaining = remaining
            .checked_sub(entry.size())
            .ok_or("release exceeds size limit")?;
        let mut file = File::create_new(dir.join(path))?;
        let size = std::io::copy(&mut entry, &mut file)?;
        if size != entry.size() {
            return Err("truncated release entry".into());
        }
    }
    Ok(())
}

#[test]
fn only_automatic_checks_use_the_installed_release_line() {
    let base = Version {
        version: "1.20.3".into(),
        safe_patch: false,
        breaking: false,
    };
    assert_eq!(channel(&base, Mode::Automatic).unwrap(), "patch-1.20-");
    assert_eq!(channel(&base, Mode::Manual).unwrap(), "");
    assert_eq!(channel(&base, Mode::Approved).unwrap(), "");
}

#[test]
fn ignores_host_tools_and_rejects_duplicates_and_links() {
    for kind in [tar::EntryType::Regular, tar::EntryType::Symlink] {
        let mut archive = tar::Builder::new(Vec::new());
        for name in ["tako-network", "tako-agent", "tako-agent"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_entry_type(kind);
            header.set_cksum();
            archive.append_data(&mut header, name, &b"x"[..]).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(unpack(&archive.into_inner().unwrap()[..], dir.path()).is_err());
        assert!(!dir.path().join("tako-network").exists());
    }
}
