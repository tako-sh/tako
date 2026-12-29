#[path = "../../release/trust.rs"]
mod trust;
use std::time::Duration;
pub(crate) use trust::{checksum, verify};

pub(crate) async fn fetch(url: &str, limit: usize) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let mut response =
        crate::github::apply_auth_for_url(client.get(url).header("User-Agent", "tako-cli"), url)
            .send()
            .await
            .map_err(|_| "release download failed")?
            .error_for_status()
            .map_err(|_| "release download failed")?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "release download failed")?
    {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err("release verification input too large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) async fn verified_checksum(
    manifest_url: &str,
    filename: &str,
) -> Result<String, String> {
    let manifest = fetch(manifest_url, 65536).await?;
    let rsa = fetch(&format!("{manifest_url}.sig"), 384).await?;
    let pq = fetch(&format!("{manifest_url}.ml-dsa-65.sig"), 3309).await?;
    verify(&manifest, &rsa, &pq)?;
    checksum(&manifest, filename)
}
