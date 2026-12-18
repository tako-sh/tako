use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use reqwest::{Client, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio_util::io::ReaderStream;

use crate::builder::BuiltImage;
use crate::output::oci_layer_media_type;
use crate::platform::Platform;
use crate::reference::ImageRef;
use crate::store::{
    Layer, MEDIA_DOCKER_TAR, MEDIA_DOCKER_TAR_GZIP, MEDIA_TAR, MEDIA_TAR_GZIP, MEDIA_TAR_ZSTD,
    Store, sha256_hex, validate_digest,
};
use crate::{BuildError, Result};

const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json";
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BLOB_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_CONCURRENT_DOWNLOADS: usize = 6;

#[derive(Clone, Debug)]
pub struct BaseImage {
    pub reference: ImageRef,
    pub config: Value,
    pub layers: Vec<Layer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RefCache {
    manifest_digest: String,
    media_type: String,
}

#[derive(Clone, Debug)]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
}

#[derive(Clone, Debug)]
struct Credentials {
    auths: HashMap<String, (String, String)>,
    cred_helpers: HashMap<String, String>,
    creds_store: Option<String>,
}

impl Credentials {
    fn load() -> Self {
        let mut auths = HashMap::new();
        let mut cred_helpers = HashMap::new();
        let mut creds_store = None;
        let path = std::env::var_os("DOCKER_CONFIG")
            .filter(|v| !v.is_empty())
            .map(|dir| std::path::PathBuf::from(dir).join("config.json"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| std::path::PathBuf::from(home).join(".docker/config.json"))
            });
        let Some(path) = path else {
            return Self {
                auths,
                cred_helpers,
                creds_store,
            };
        };
        let Ok(bytes) = fs::read(&path) else {
            return Self {
                auths,
                cred_helpers,
                creds_store,
            };
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return Self {
                auths,
                cred_helpers,
                creds_store,
            };
        };
        if let Some(entries) = value.get("auths").and_then(Value::as_object) {
            for (key, entry) in entries {
                let Some(auth) = entry.get("auth").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(auth) else {
                    continue;
                };
                let Ok(text) = String::from_utf8(decoded) else {
                    continue;
                };
                let Some((user, pass)) = text.split_once(':') else {
                    continue;
                };
                auths.insert(
                    normalize_auth_key(key),
                    (user.to_string(), pass.to_string()),
                );
            }
        }
        if let Some(helpers) = value.get("credHelpers").and_then(Value::as_object) {
            for (key, helper) in helpers {
                if let Some(helper) = helper.as_str() {
                    cred_helpers.insert(normalize_auth_key(key), helper.to_string());
                }
            }
        }
        creds_store = value
            .get("credsStore")
            .and_then(Value::as_str)
            .map(str::to_string);
        Self {
            auths,
            cred_helpers,
            creds_store,
        }
    }

    fn lookup(&self, registry: &str, endpoint: &str) -> Option<(String, String)> {
        let candidates = [
            registry.to_string(),
            endpoint.to_string(),
            format!("https://{registry}"),
            format!("https://{endpoint}"),
            if registry == "docker.io" || endpoint == "registry-1.docker.io" {
                "https://index.docker.io/v1/".to_string()
            } else {
                String::new()
            },
            if registry == "docker.io" {
                "index.docker.io".to_string()
            } else {
                String::new()
            },
        ];
        for raw in candidates.iter().filter(|c| !c.is_empty()) {
            let key = normalize_auth_key(raw);
            if let Some(creds) = self.auths.get(&key) {
                return Some(creds.clone());
            }
        }
        let helper = candidates
            .iter()
            .filter(|c| !c.is_empty())
            .find_map(|raw| self.cred_helpers.get(&normalize_auth_key(raw)))
            .cloned()
            .or_else(|| self.creds_store.clone())?;
        let server = if registry == "docker.io" {
            "https://index.docker.io/v1/"
        } else {
            registry
        };
        credential_helper(&helper, server)
    }
}

fn normalize_auth_key(key: &str) -> String {
    let trimmed = key.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    if without_scheme.ends_with("/v1") {
        without_scheme.trim_end_matches("/v1").to_string()
    } else {
        without_scheme.to_string()
    }
}

fn credential_helper(helper: &str, server: &str) -> Option<(String, String)> {
    let program = format!("docker-credential-{helper}");
    let mut child = Command::new(program)
        .arg("get")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(server.as_bytes());
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&output.stdout).ok()?;
    let username = value.get("Username")?.as_str()?.to_string();
    let secret = value.get("Secret")?.as_str()?.to_string();
    Some((username, secret))
}

pub struct RegistryClient {
    client: Client,
    store: Store,
    credentials: Credentials,
    tokens: Mutex<HashMap<String, String>>,
}

impl RegistryClient {
    pub fn new(store: Store) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(1800))
            .user_agent(concat!("tako-builder/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| BuildError::new(format!("initialize HTTP client: {e}")))?;
        Ok(Self {
            client,
            store,
            credentials: Credentials::load(),
            tokens: Mutex::new(HashMap::new()),
        })
    }

    /// Resolve a base image reference for a platform, downloading missing
    /// config and layer blobs into the local content-addressed store.
    pub async fn pull(
        &self,
        reference: &ImageRef,
        platform: Platform,
        pull: bool,
    ) -> Result<BaseImage> {
        let canonical = reference.canonical_name();
        let cache_key = Store::json_cache_key(&serde_json::json!({
            "kind": "manifest-v0",
            "reference": canonical,
            "platform": platform.to_string(),
        }));
        let mut manifest_bytes: Option<Vec<u8>> = None;
        let mut media_type: Option<String> = None;
        if !pull {
            if let Some(cache) = self.store.read_ref::<RefCache>(&cache_key) {
                if let Ok(bytes) = self
                    .store
                    .read_blob_limited(&cache.manifest_digest, MAX_MANIFEST_BYTES)
                {
                    manifest_bytes = Some(bytes);
                    media_type = Some(cache.media_type);
                }
            }
        }
        let (manifest_bytes, _manifest_digest, _media_type) = match (manifest_bytes, media_type) {
            (Some(bytes), Some(media_type)) => {
                let digest = format!("sha256:{}", sha256_hex(&bytes));
                (bytes, digest, media_type)
            }
            _ => {
                let (bytes, digest, media_type) = self.fetch_manifest(reference, &platform).await?;
                self.store.write_ref(
                    &cache_key,
                    &RefCache {
                        manifest_digest: digest.clone(),
                        media_type: media_type.clone(),
                    },
                )?;
                (bytes, digest, media_type)
            }
        };
        let manifest: Value = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| BuildError::new(format!("invalid image manifest for {canonical}: {e}")))?;
        let config_desc = parse_descriptor(
            manifest.get("config").ok_or_else(|| {
                BuildError::new(format!("manifest for {canonical} has no config"))
            })?,
            &format!("config of {canonical}"),
        )?;
        let layer_values = manifest
            .get("layers")
            .and_then(Value::as_array)
            .ok_or_else(|| BuildError::new(format!("manifest for {canonical} has no layers")))?;
        let mut layer_descs = Vec::with_capacity(layer_values.len());
        for value in layer_values {
            let desc = parse_descriptor(value, &format!("layer of {canonical}"))?;
            if desc.media_type.contains("nondistributable") || desc.media_type.contains("foreign") {
                return Err(BuildError::new(format!(
                    "unsupported non-distributable base layer in {}",
                    reference.canonical_name()
                )));
            }
            layer_descs.push(desc);
        }
        // Config and layers are fetched concurrently after the manifest.
        let mut work = vec![config_desc.clone()];
        work.extend(layer_descs.iter().cloned());
        self.ensure_blobs(reference, &work).await?;

        let config_bytes = self
            .store
            .read_blob_limited(&config_desc.digest, MAX_CONFIG_BYTES)?;
        if format!("sha256:{}", sha256_hex(&config_bytes)) != config_desc.digest {
            return Err(BuildError::new(format!(
                "config blob digest mismatch for {canonical}"
            )));
        }
        let config: Value = serde_json::from_slice(&config_bytes)
            .map_err(|e| BuildError::new(format!("invalid image config for {canonical}: {e}")))?;
        let os = config.get("os").and_then(Value::as_str).unwrap_or_default();
        let arch = config
            .get("architecture")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let variant = config.get("variant").and_then(Value::as_str);
        if !platform.matches_manifest(os, arch, variant) {
            return Err(BuildError::new(format!(
                "base image {canonical} is {os}/{arch}, expected {platform}"
            )));
        }
        let diff_ids = config
            .get("rootfs")
            .and_then(|r| r.get("diff_ids"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                BuildError::new(format!(
                    "image config for {canonical} has no rootfs.diff_ids"
                ))
            })?;
        if diff_ids.len() != layer_descs.len() {
            return Err(BuildError::new(format!(
                "base image {canonical} has {} layers but {} diff IDs",
                layer_descs.len(),
                diff_ids.len()
            )));
        }
        let mut layers = Vec::with_capacity(layer_descs.len());
        for (index, (desc, diff_id)) in layer_descs.iter().zip(diff_ids).enumerate() {
            let diff_id = diff_id.as_str().ok_or_else(|| {
                BuildError::new(format!("invalid diff ID {index} for {canonical}"))
            })?;
            validate_digest(diff_id)?;
            let media_type = normalize_layer_media_type(&desc.media_type)
                .ok_or_else(|| {
                    BuildError::new(format!(
                        "unsupported layer media type '{}' in {canonical}",
                        desc.media_type
                    ))
                })?
                .to_string();
            layers.push(Layer {
                diff_id: diff_id.to_string(),
                digest: desc.digest.clone(),
                size: desc.size,
                media_type,
            });
        }
        Ok(BaseImage {
            reference: reference.clone(),
            config,
            layers,
        })
    }

    async fn fetch_manifest(
        &self,
        reference: &ImageRef,
        platform: &Platform,
    ) -> Result<(Vec<u8>, String, String)> {
        let scope = format!("repository:{}:pull", reference.repository);
        let url = format!(
            "{}/v2/{}/manifests/{}",
            registry_origin(reference.api_endpoint()),
            reference.repository,
            reference.reference()
        );
        let (bytes, content_type) = self
            .fetch_manifest_bytes(reference, &url, ACCEPT_MANIFESTS, &scope)
            .await?;
        let digest = format!("sha256:{}", sha256_hex(&bytes));
        if let Some(expected) = &reference.digest
            && expected != &digest
        {
            return Err(BuildError::new(format!(
                "manifest digest mismatch for {}: expected {expected}, got {digest}",
                reference.canonical_name()
            )));
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            BuildError::new(format!(
                "invalid manifest from {}: {e}",
                reference.canonical_name()
            ))
        })?;
        if value.get("manifests").is_some() {
            let entries = value
                .get("manifests")
                .and_then(Value::as_array)
                .ok_or_else(|| BuildError::new("invalid image index"))?;
            let mut selected: Option<Descriptor> = None;
            for entry in entries {
                let Some(platform_obj) = entry.get("platform") else {
                    continue;
                };
                let os = platform_obj
                    .get("os")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arch = platform_obj
                    .get("architecture")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let variant = platform_obj.get("variant").and_then(Value::as_str);
                if platform.matches_manifest(os, arch, variant) {
                    selected = Some(parse_descriptor(entry, "platform manifest")?);
                    break;
                }
            }
            let selected = selected.ok_or_else(|| {
                BuildError::new(format!(
                    "{} has no manifest for platform {platform}",
                    reference.canonical_name()
                ))
            })?;
            if !selected.media_type.contains("manifest") {
                return Err(BuildError::new(format!(
                    "selected platform descriptor for {} is not a manifest",
                    reference.canonical_name()
                )));
            }
            let child_url = format!(
                "{}/v2/{}/manifests/{}",
                registry_origin(reference.api_endpoint()),
                reference.repository,
                selected.digest
            );
            let accept = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
            let (child_bytes, child_type) = self
                .fetch_manifest_bytes(reference, &child_url, accept, &scope)
                .await?;
            let actual = format!("sha256:{}", sha256_hex(&child_bytes));
            if actual != selected.digest || child_bytes.len() as u64 != selected.size {
                return Err(BuildError::new(format!(
                    "selected manifest digest or size mismatch for {}",
                    reference.canonical_name()
                )));
            }
            let child: Value = serde_json::from_slice(&child_bytes).map_err(|e| {
                BuildError::new(format!(
                    "invalid platform manifest for {}: {e}",
                    reference.canonical_name()
                ))
            })?;
            validate_manifest(&child, reference)?;
            let media_type = manifest_media_type(&child, &child_type, &selected.media_type);
            self.store.put_blob_bytes(&child_bytes)?;
            Ok((child_bytes, actual, media_type))
        } else {
            validate_manifest(&value, reference)?;
            let media_type = manifest_media_type(
                &value,
                &content_type,
                "application/vnd.oci.image.manifest.v1+json",
            );
            self.store.put_blob_bytes(&bytes)?;
            Ok((bytes, digest, media_type))
        }
    }

    async fn fetch_manifest_bytes(
        &self,
        reference: &ImageRef,
        url: &str,
        accept: &str,
        scope: &str,
    ) -> Result<(Vec<u8>, String)> {
        let response = self.get_auth(reference, url, Some(accept), scope).await?;
        let status = response.status();
        let content_type = header_string(&response, CONTENT_TYPE).unwrap_or_default();
        if status != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry manifest request for {} failed with HTTP {status}",
                reference.canonical_name()
            )));
        }
        let bytes = bounded_body(response, MAX_MANIFEST_BYTES).await?;
        Ok((bytes, content_type))
    }

    async fn ensure_blobs(&self, reference: &ImageRef, descriptors: &[Descriptor]) -> Result<()> {
        let mut missing = Vec::new();
        for descriptor in descriptors {
            if descriptor.size > MAX_BLOB_BYTES {
                return Err(BuildError::new(format!(
                    "blob {} exceeds the maximum supported size",
                    descriptor.digest
                )));
            }
            validate_digest(&descriptor.digest)?;
            let path = self.store.blob_path(&descriptor.digest);
            let present = fs::metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.len() == descriptor.size);
            if !present {
                missing.push(descriptor.clone());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        // Largest blobs first, matching bpack's cold-pull strategy. The
        // stream driver bounds concurrency without spawning detached tasks.
        missing.sort_by(|a, b| b.size.cmp(&a.size));
        stream::iter(
            missing
                .into_iter()
                .map(|desc| async move { self.fetch_blob(reference, &desc).await }),
        )
        .buffer_unordered(MAX_CONCURRENT_DOWNLOADS)
        .try_collect::<Vec<_>>()
        .await?;
        Ok(())
    }

    async fn fetch_blob(&self, reference: &ImageRef, descriptor: &Descriptor) -> Result<()> {
        let scope = format!("repository:{}:pull", reference.repository);
        let url = format!(
            "{}/v2/{}/blobs/{}",
            registry_origin(reference.api_endpoint()),
            reference.repository,
            descriptor.digest
        );
        let response = self.get_auth(reference, &url, None, &scope).await?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry blob request for {} failed with HTTP {status}",
                descriptor.digest
            )));
        }
        if let Some(len) = response.content_length()
            && len != descriptor.size
        {
            return Err(BuildError::new(format!(
                "blob {} reported length {len}, expected {}",
                descriptor.digest, descriptor.size
            )));
        }
        let temp = NamedTempFile::new_in(self.store.blobs_dir())?;
        let path = temp.path().to_path_buf();
        let mut file = fs::File::create(&path)?;
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        use std::io::Write as _;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                BuildError::new(format!("download blob {}: {e}", descriptor.digest))
            })?;
            written = written.saturating_add(chunk.len() as u64);
            if written > descriptor.size {
                return Err(BuildError::new(format!(
                    "blob {} exceeded its declared size",
                    descriptor.digest
                )));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)?;
        }
        file.flush()?;
        file.sync_data()?;
        drop(file);
        if written != descriptor.size {
            return Err(BuildError::new(format!(
                "blob {} ended at {written} bytes, expected {}",
                descriptor.digest, descriptor.size
            )));
        }
        let actual = format!("sha256:{}", hex::encode(hasher.finalize()));
        if actual != descriptor.digest {
            return Err(BuildError::new(format!(
                "blob {} failed checksum verification",
                descriptor.digest
            )));
        }
        self.store
            .install_blob_file(temp, &descriptor.digest, descriptor.size)?;
        Ok(())
    }

    async fn get_auth(
        &self,
        reference: &ImageRef,
        url: &str,
        accept: Option<&str>,
        scope: &str,
    ) -> Result<Response> {
        let token_key = format!("{}|{}", reference.api_endpoint(), scope);
        let cached = self.tokens.lock().unwrap().get(&token_key).cloned();
        if let Some(token) = cached {
            let mut request = self
                .client
                .get(url)
                .header(AUTHORIZATION, format!("Bearer {token}"));
            if let Some(accept) = accept {
                request = request.header(ACCEPT, accept);
            }
            let response = request
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry request failed: {e}")))?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
        }
        let mut request = self.client.get(url);
        if let Some(accept) = accept {
            request = request.header(ACCEPT, accept);
        }
        let response = request
            .send()
            .await
            .map_err(|e| BuildError::new(format!("registry request failed: {e}")))?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let challenge = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let lower = challenge.to_ascii_lowercase();
        if lower.starts_with("bearer ") {
            let params = parse_challenge(&challenge);
            let realm = params
                .get("realm")
                .ok_or_else(|| BuildError::new("registry did not provide a bearer realm"))?;
            let service = params.get("service").cloned().unwrap_or_default();
            let challenge_scope = params
                .get("scope")
                .cloned()
                .unwrap_or_else(|| scope.to_string());
            let token = self
                .fetch_token(reference, realm, &service, &challenge_scope)
                .await?;
            self.tokens.lock().unwrap().insert(token_key, token.clone());
            let mut retry = self
                .client
                .get(url)
                .header(AUTHORIZATION, format!("Bearer {token}"));
            if let Some(accept) = accept {
                retry = retry.header(ACCEPT, accept);
            }
            return retry
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry request failed: {e}")));
        }
        if lower.starts_with("basic")
            && let Some((user, pass)) = self
                .credentials
                .lookup(&reference.registry, reference.api_endpoint())
        {
            let mut retry = self.client.get(url).basic_auth(user, Some(pass));
            if let Some(accept) = accept {
                retry = retry.header(ACCEPT, accept);
            }
            return retry
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry request failed: {e}")));
        }
        Err(BuildError::new(format!(
            "registry authentication required for {}",
            reference.canonical_name()
        )))
    }

    async fn fetch_token(
        &self,
        reference: &ImageRef,
        realm: &str,
        service: &str,
        scope: &str,
    ) -> Result<String> {
        if !realm.starts_with("https://") {
            return Err(BuildError::new("registry token endpoint must use HTTPS"));
        }
        let mut url = reqwest::Url::parse(realm)
            .map_err(|_| BuildError::new("invalid registry token realm"))?;
        url.query_pairs_mut()
            .append_pair("service", service)
            .append_pair("scope", scope);
        let mut request = self.client.get(url);
        if let Some((user, pass)) = self
            .credentials
            .lookup(&reference.registry, reference.api_endpoint())
        {
            request = request.basic_auth(user, Some(pass));
        }
        let response = request
            .send()
            .await
            .map_err(|e| BuildError::new(format!("registry token request failed: {e}")))?;
        if response.status() != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry authorization failed with HTTP {}",
                response.status()
            )));
        }
        let bytes = bounded_body(response, 1024 * 1024).await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| BuildError::new(format!("invalid registry token response: {e}")))?;
        if let Some(token) = value.get("token").and_then(Value::as_str) {
            return Ok(token.to_string());
        }
        if let Some(token) = value.get("access_token").and_then(Value::as_str) {
            return Ok(token.to_string());
        }
        Err(BuildError::new("registry token response has no token"))
    }
}

fn parse_descriptor(value: &Value, label: &str) -> Result<Descriptor> {
    let media_type = value
        .get("mediaType")
        .and_then(Value::as_str)
        .ok_or_else(|| BuildError::new(format!("{label} has no mediaType")))?
        .to_string();
    let digest = value
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| BuildError::new(format!("{label} has no digest")))?
        .to_string();
    validate_digest(&digest)?;
    let size = value
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| BuildError::new(format!("{label} has no size")))?;
    Ok(Descriptor {
        media_type,
        digest,
        size,
    })
}

fn validate_manifest(value: &Value, reference: &ImageRef) -> Result<()> {
    if value.get("schemaVersion").and_then(Value::as_u64) != Some(2) {
        return Err(BuildError::new(format!(
            "unsupported manifest schema for {}",
            reference.canonical_name()
        )));
    }
    if let Some(media_type) = value.get("mediaType").and_then(Value::as_str)
        && media_type != "application/vnd.oci.image.manifest.v1+json"
        && media_type != "application/vnd.docker.distribution.manifest.v2+json"
    {
        return Err(BuildError::new(format!(
            "unsupported manifest media type '{media_type}' for {}",
            reference.canonical_name()
        )));
    }
    Ok(())
}

fn manifest_media_type(manifest: &Value, response_type: &str, fallback: &str) -> String {
    manifest
        .get("mediaType")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            let response_type = response_type.split(';').next().unwrap_or_default().trim();
            if response_type.starts_with("application/vnd.") {
                response_type.to_string()
            } else {
                fallback.to_string()
            }
        })
}

fn normalize_layer_media_type(media_type: &str) -> Option<&'static str> {
    match media_type {
        MEDIA_TAR => Some(MEDIA_TAR),
        MEDIA_TAR_GZIP | MEDIA_DOCKER_TAR_GZIP => Some(MEDIA_DOCKER_TAR_GZIP),
        MEDIA_TAR_ZSTD => Some(MEDIA_TAR_ZSTD),
        MEDIA_DOCKER_TAR => Some(MEDIA_DOCKER_TAR),
        _ if media_type == "application/vnd.docker.image.rootfs.diff.tar.gzip" => {
            Some(MEDIA_DOCKER_TAR_GZIP)
        }
        _ => None,
    }
}

fn header_string(response: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn bounded_body(response: Response, limit: u64) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| BuildError::new(format!("read registry response: {e}")))?;
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err(BuildError::new("registry response exceeded size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_challenge(header: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let rest = header
        .split_once(' ')
        .map(|(_, rest)| rest)
        .unwrap_or(header);
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' && bytes[i] != b' ' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = rest[key_start..i].trim().to_ascii_lowercase();
        i += 1;
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let value_start = i;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            let value = rest[value_start..i.min(rest.len())].replace("\\\"", "\"");
            map.insert(key, value);
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let value_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            map.insert(key, rest[value_start..i].trim().to_string());
        }
    }
    map
}

fn registry_origin(endpoint: &str) -> String {
    let host = if let Some(rest) = endpoint.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        endpoint.split(':').next().unwrap_or(endpoint)
    };
    if matches!(host, "localhost" | "127.0.0.1" | "::1") {
        format!("http://{endpoint}")
    } else {
        format!("https://{endpoint}")
    }
}

enum PushBody {
    Empty,
    Bytes(Vec<u8>),
    File(PathBuf, u64),
}

impl PushBody {
    async fn apply(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        Ok(match self {
            Self::Empty => request,
            Self::Bytes(bytes) => request
                .header(reqwest::header::CONTENT_LENGTH, bytes.len())
                .body(bytes.clone()),
            Self::File(path, size) => {
                let file = tokio::fs::File::open(path).await.map_err(|e| {
                    BuildError::new(format!("open registry upload {}: {e}", path.display()))
                })?;
                let stream = ReaderStream::new(file);
                request
                    .header(reqwest::header::CONTENT_LENGTH, *size)
                    .body(reqwest::Body::wrap_stream(stream))
            }
        })
    }
}

pub async fn push_images(images: &[BuiltImage], reference: &ImageRef) -> Result<String> {
    if images.is_empty() {
        return Err(BuildError::new("no image to push"));
    }
    for image in images {
        if image.store.root() != images[0].store.root() {
            return Err(BuildError::new(
                "pushed images must share one builder store",
            ));
        }
    }
    let client = RegistryClient::new(images[0].store.clone())?;
    client.push_images(reference, images).await
}

impl RegistryClient {
    pub async fn push_images(&self, reference: &ImageRef, images: &[BuiltImage]) -> Result<String> {
        if reference.digest.is_some() || reference.tag.is_none() {
            return Err(BuildError::new(
                "registry push requires a tagged repository",
            ));
        }
        let scope = format!("repository:{}:pull,push", reference.repository);
        struct PendingManifest {
            descriptor: Value,
            bytes: Vec<u8>,
        }
        let mut pending = Vec::new();
        for image in images {
            for layer in &image.layers {
                self.push_blob_file(
                    reference,
                    &layer.digest,
                    &image.store.blob_path(&layer.digest),
                    layer.size,
                    &scope,
                )
                .await?;
            }
            self.push_blob_bytes(reference, &image.config_id, &image.config_bytes, &scope)
                .await?;
            let layers: Vec<Value> = image
                .layers
                .iter()
                .map(|layer| {
                    json!({
                        "mediaType": oci_layer_media_type(layer),
                        "digest": layer.digest,
                        "size": layer.size,
                    })
                })
                .collect();
            let manifest = json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {
                    "mediaType": "application/vnd.oci.image.config.v1+json",
                    "digest": image.config_id,
                    "size": image.config_bytes.len(),
                },
                "layers": layers,
            });
            let bytes =
                serde_json::to_vec(&manifest).map_err(|e| BuildError::new(e.to_string()))?;
            let digest = format!("sha256:{}", sha256_hex(&bytes));
            let mut platform = json!({
                "architecture": image.platform.arch,
                "os": "linux",
            });
            if let Some(variant) = &image.platform.variant {
                platform["variant"] = json!(variant);
            }
            pending.push(PendingManifest {
                descriptor: json!({
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": digest,
                    "size": bytes.len(),
                    "platform": platform,
                }),
                bytes,
            });
        }
        let tag = reference.tag.as_deref().unwrap_or("latest");
        if pending.len() == 1 {
            let item = pending.pop().expect("one image");
            let digest = item.descriptor["digest"]
                .as_str()
                .expect("digest")
                .to_string();
            self.push_manifest(
                reference,
                tag,
                &item.bytes,
                "application/vnd.oci.image.manifest.v1+json",
                &scope,
            )
            .await?;
            return Ok(digest);
        }
        let mut manifests = Vec::with_capacity(pending.len());
        for item in pending {
            let digest = item.descriptor["digest"]
                .as_str()
                .ok_or_else(|| BuildError::new("internal manifest digest error"))?
                .to_string();
            self.push_manifest(
                reference,
                &digest,
                &item.bytes,
                "application/vnd.oci.image.manifest.v1+json",
                &scope,
            )
            .await?;
            manifests.push(item.descriptor);
        }
        let index = json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": manifests,
        });
        let index_bytes = serde_json::to_vec(&index).map_err(|e| BuildError::new(e.to_string()))?;
        let digest = format!("sha256:{}", sha256_hex(&index_bytes));
        self.push_manifest(
            reference,
            tag,
            &index_bytes,
            "application/vnd.oci.image.index.v1+json",
            &scope,
        )
        .await?;
        Ok(digest)
    }
    async fn push_blob_file(
        &self,
        reference: &ImageRef,
        digest: &str,
        path: &Path,
        size: u64,
        scope: &str,
    ) -> Result<()> {
        let meta = fs::metadata(path)
            .map_err(|e| BuildError::new(format!("open upload blob {}: {e}", path.display())))?;
        if !meta.is_file() || meta.len() != size {
            return Err(BuildError::new(format!(
                "upload blob {} is missing or has the wrong size",
                path.display()
            )));
        }
        self.upload_blob(
            reference,
            digest,
            PushBody::File(path.to_path_buf(), size),
            scope,
        )
        .await
    }

    async fn push_blob_bytes(
        &self,
        reference: &ImageRef,
        digest: &str,
        bytes: &[u8],
        scope: &str,
    ) -> Result<()> {
        self.upload_blob(reference, digest, PushBody::Bytes(bytes.to_vec()), scope)
            .await
    }

    async fn upload_blob(
        &self,
        reference: &ImageRef,
        digest: &str,
        body: PushBody,
        scope: &str,
    ) -> Result<()> {
        let origin = registry_origin(reference.api_endpoint());
        let check_url = format!("{origin}/v2/{}/blobs/{digest}", reference.repository);
        let response = self
            .push_request(
                reference,
                Method::HEAD,
                &check_url,
                &[],
                &PushBody::Empty,
                scope,
            )
            .await?;
        if response.status().is_success() {
            return Ok(());
        }
        if response.status() != StatusCode::NOT_FOUND {
            return Err(BuildError::new(format!(
                "registry blob check for {digest} failed with HTTP {}",
                response.status()
            )));
        }
        let upload_url = format!("{origin}/v2/{}/blobs/uploads/", reference.repository);
        let response = self
            .push_request(
                reference,
                Method::POST,
                &upload_url,
                &[],
                &PushBody::Empty,
                scope,
            )
            .await?;
        let status = response.status();
        if status != StatusCode::ACCEPTED && status != StatusCode::CREATED {
            return Err(BuildError::new(format!(
                "start registry upload for {digest} failed with HTTP {status}"
            )));
        }
        if status == StatusCode::CREATED {
            return Ok(());
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| BuildError::new("registry upload did not return a location"))?;
        let mut target = if location.starts_with("http://") || location.starts_with("https://") {
            reqwest::Url::parse(location)
                .map_err(|_| BuildError::new("invalid registry upload location"))?
        } else if location.starts_with('/') {
            reqwest::Url::parse(&format!("{origin}{location}"))
                .map_err(|_| BuildError::new("invalid registry upload location"))?
        } else {
            reqwest::Url::parse(&format!(
                "{origin}/v2/{}/blobs/uploads/{location}",
                reference.repository
            ))
            .map_err(|_| BuildError::new("invalid registry upload location"))?
        };
        target.query_pairs_mut().append_pair("digest", digest);
        let response = self
            .push_request(
                reference,
                Method::PUT,
                target.as_str(),
                &[("Content-Type", "application/octet-stream")],
                &body,
                scope,
            )
            .await?;
        if !response.status().is_success() {
            return Err(BuildError::new(format!(
                "upload registry blob {digest} failed with HTTP {}",
                response.status()
            )));
        }
        Ok(())
    }

    async fn push_manifest(
        &self,
        reference: &ImageRef,
        reference_or_digest: &str,
        bytes: &[u8],
        media_type: &str,
        scope: &str,
    ) -> Result<()> {
        let origin = registry_origin(reference.api_endpoint());
        let url = format!(
            "{origin}/v2/{}/manifests/{reference_or_digest}",
            reference.repository
        );
        let body = PushBody::Bytes(bytes.to_vec());
        let response = self
            .push_request(
                reference,
                Method::PUT,
                &url,
                &[("Content-Type", media_type)],
                &body,
                scope,
            )
            .await?;
        if !response.status().is_success() {
            return Err(BuildError::new(format!(
                "push registry manifest {reference_or_digest} failed with HTTP {}",
                response.status()
            )));
        }
        Ok(())
    }

    async fn push_request(
        &self,
        reference: &ImageRef,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: &PushBody,
        scope: &str,
    ) -> Result<Response> {
        let token_key = format!("{}|{}", reference.api_endpoint(), scope);
        let mut basic: Option<(String, String)> = None;
        for attempt in 0..2 {
            let mut request = self.client.request(method.clone(), url);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if let Some(token) = self.tokens.lock().unwrap().get(&token_key).cloned() {
                request = request.header(AUTHORIZATION, format!("Bearer {token}"));
            } else if let Some((user, pass)) = &basic {
                request = request.basic_auth(user, Some(pass));
            }
            let response = body
                .apply(request)
                .await?
                .send()
                .await
                .map_err(|e| BuildError::new(format!("registry push request failed: {e}")))?;
            if response.status() != StatusCode::UNAUTHORIZED || attempt == 1 {
                if response.status() == StatusCode::UNAUTHORIZED {
                    return Err(BuildError::new(format!(
                        "registry authentication required for {}",
                        reference.canonical_name()
                    )));
                }
                return Ok(response);
            }
            let challenge = response
                .headers()
                .get(WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let lower = challenge.to_ascii_lowercase();
            if lower.starts_with("bearer ") {
                let params = parse_challenge(&challenge);
                let realm = params
                    .get("realm")
                    .ok_or_else(|| BuildError::new("registry did not provide a bearer realm"))?;
                let service = params.get("service").cloned().unwrap_or_default();
                let challenge_scope = params
                    .get("scope")
                    .cloned()
                    .unwrap_or_else(|| scope.to_string());
                let token = self
                    .fetch_token(reference, realm, &service, &challenge_scope)
                    .await?;
                self.tokens.lock().unwrap().insert(token_key.clone(), token);
            } else if lower.starts_with("basic") {
                basic = Some(
                    self.credentials
                        .lookup(&reference.registry, reference.api_endpoint())
                        .ok_or_else(|| {
                            BuildError::new(format!(
                                "registry authentication required for {}",
                                reference.canonical_name()
                            ))
                        })?,
                );
            } else {
                return Err(BuildError::new(format!(
                    "registry authentication required for {}",
                    reference.canonical_name()
                )));
            }
        }
        Err(BuildError::new("registry push authentication retry failed"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bearer_challenges_with_quoted_values() {
        let params = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
        );
        assert_eq!(params["realm"], "https://auth.docker.io/token");
        assert_eq!(params["service"], "registry.docker.io");
        assert_eq!(params["scope"], "repository:library/alpine:pull");
    }

    #[test]
    fn normalizes_auth_keys_and_rejects_bad_digests() {
        assert_eq!(
            normalize_auth_key("https://index.docker.io/v1/"),
            "index.docker.io"
        );
        assert_eq!(normalize_auth_key("ghcr.io/"), "ghcr.io");
        assert!(validate_digest("sha256:abc").is_err());
        assert!(validate_digest(&format!("sha256:{}", "a".repeat(64))).is_ok());
    }
    fn spawn_mock_registry() -> (
        u16,
        std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stored: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let state = stored.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let state = state.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let n = match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                            for line in headers.lines() {
                                if let Some(value) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_length
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else { return };
                    let headers = String::from_utf8_lossy(&buf[..end - 4]).to_string();
                    let body = buf[end..end + content_length].to_vec();
                    let mut lines = headers.lines();
                    let request_line = lines.next().unwrap_or_default();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default();
                    let target = parts.next().unwrap_or_default();
                    let path = target.split('?').next().unwrap_or(target);
                    let lower_headers = headers.to_ascii_lowercase();
                    let (status, extra_headers) = if method == "HEAD" && path.contains("/blobs/") {
                        let digest = path.rsplit('/').next().unwrap_or_default();
                        if state
                            .lock()
                            .unwrap()
                            .contains_key(&format!("blob:{digest}"))
                        {
                            ("200 OK", String::new())
                        } else {
                            ("404 Not Found", String::new())
                        }
                    } else if method == "POST" && path.ends_with("/blobs/uploads/") {
                        ("202 Accepted", format!("Location: {path}upload-1\r\n"))
                    } else if method == "PUT" && path.contains("/blobs/uploads/") {
                        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                        let digest = query
                            .split('&')
                            .find_map(|p| p.strip_prefix("digest="))
                            .unwrap_or("unknown")
                            .replace("%3A", ":")
                            .replace("%3a", ":");
                        state.lock().unwrap().insert(format!("blob:{digest}"), body);
                        ("201 Created", String::new())
                    } else if method == "PUT" && path.contains("/manifests/") {
                        let name = path.rsplit('/').next().unwrap_or_default();
                        state
                            .lock()
                            .unwrap()
                            .insert(format!("manifest:{name}"), body);
                        ("201 Created", String::new())
                    } else {
                        ("404 Not Found", String::new())
                    };
                    let _ = lower_headers;
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n{extra_headers}\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (port, stored)
    }

    #[tokio::test]
    async fn pushes_single_and_multi_platform_images_with_bounded_oci_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let raw = dir.path().join("layer.tar");
        let bytes = b"layer payload".repeat(100);
        fs::write(&raw, &bytes).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&bytes));
        let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
        let make_image = |arch: &str| {
            let config = json!({
                "architecture": arch,
                "os": "linux",
                "config": {"Cmd": ["/bin/true"]},
                "rootfs": {"type": "layers", "diff_ids": [diff_id]},
            });
            let config_bytes = serde_json::to_vec(&config).unwrap();
            BuiltImage {
                store: store.clone(),
                config_id: format!("sha256:{}", sha256_hex(&config_bytes)),
                config,
                config_bytes,
                layers: vec![layer.clone()],
                platform: Platform::parse(&format!("linux/{arch}")).unwrap(),
            }
        };
        let (port, stored) = spawn_mock_registry();
        let reference = ImageRef::parse(&format!("localhost:{port}/team/app:ci")).unwrap();

        let image = make_image("arm64");
        let digest = push_images(std::slice::from_ref(&image), &reference)
            .await
            .unwrap();
        let manifest_bytes = stored.lock().unwrap().get("manifest:ci").cloned().unwrap();
        assert_eq!(digest, format!("sha256:{}", sha256_hex(&manifest_bytes)));
        let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest["config"]["digest"], image.config_id);
        assert_eq!(manifest["layers"][0]["digest"], layer.digest);
        assert_eq!(
            manifest["layers"][0]["mediaType"],
            "application/vnd.oci.image.layer.v1.tar+zstd"
        );
        let locked = stored.lock().unwrap();
        let compressed = fs::read(store.blob_path(&layer.digest)).unwrap();
        assert_eq!(
            locked.get(&format!("blob:{}", layer.digest)).unwrap(),
            &compressed
        );
        assert_eq!(
            locked.get(&format!("blob:{}", image.config_id)).unwrap(),
            &image.config_bytes
        );
        drop(locked);

        let second = make_image("amd64");
        let index_digest = push_images(&[image, second], &reference).await.unwrap();
        let stored = stored.lock().unwrap();
        let index_bytes = stored.get("manifest:ci").unwrap().clone();
        assert_eq!(index_digest, format!("sha256:{}", sha256_hex(&index_bytes)));
        let index: Value = serde_json::from_slice(&index_bytes).unwrap();
        assert_eq!(
            index["mediaType"],
            "application/vnd.oci.image.index.v1+json"
        );
        let manifests = index["manifests"].as_array().unwrap();
        assert_eq!(manifests.len(), 2);
        assert_eq!(manifests[0]["platform"]["architecture"], "arm64");
        assert_eq!(manifests[1]["platform"]["architecture"], "amd64");
        for manifest in manifests {
            let digest = manifest["digest"].as_str().unwrap();
            assert!(stored.contains_key(&format!("manifest:{digest}")));
        }
    }
}
