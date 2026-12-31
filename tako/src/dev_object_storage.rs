//! One loopback object storage endpoint per active project environment. Only objects
//! persist between sessions. Applications use exactly the deployed S3 API.
use hyper::{
    Method, Request, Response,
    body::Incoming,
    service::{Service, service_fn},
};
use hyper_util::rt::TokioIo;
use s3s::{Body, auth::SimpleAuth, service::S3ServiceBuilder};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path};
use tako_core::{StorageBinding, StorageProvider};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};

pub struct LocalObjectStorage(JoinHandle<()>);
impl Drop for LocalObjectStorage {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const BUCKET: &str = "tako-local";

pub async fn start(
    bindings: &mut HashMap<String, StorageBinding>,
    project: &Path,
    file: &Path,
    env: &str,
    variant: Option<&str>,
) -> Result<Option<LocalObjectStorage>, String> {
    if !bindings
        .values()
        .any(|b| b.provider == StorageProvider::Local)
    {
        return Ok(None);
    }
    let file = file.strip_prefix(project).unwrap_or(file);
    let identity = format!(
        "{}\n{}\n{}",
        file.display(),
        env,
        variant.unwrap_or_default()
    );
    let root = project
        .join(".tako/data/tako/storages")
        .join(hex::encode(Sha256::digest(identity)))
        .join("objects");
    tokio::fs::create_dir_all(root.join(BUCKET))
        .await
        .map_err(|e| e.to_string())?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| e.to_string())?;
    let endpoint = format!(
        "http://{}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    let mut bytes = [0u8; 48];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    let key = hex::encode(&bytes[..16]);
    let secret = hex::encode(&bytes[16..]);
    let fs =
        s3s_fs::FileSystem::new(root).map_err(|e| format!("start local object storage: {e:?}"))?;
    let mut builder = S3ServiceBuilder::new(fs);
    builder.set_auth(SimpleAuth::from_single(key.clone(), secret.clone()));
    let service = builder.build();
    for binding in bindings
        .values_mut()
        .filter(|b| b.provider == StorageProvider::Local)
    {
        binding.provider = StorageProvider::ObjectStorage;
        binding.endpoint = Some(endpoint.clone());
        binding.force_path_style = true;
        binding.bucket = Some(BUCKET.into());
        binding.region = Some("us-east-1".into());
        binding.access_key_id = Some(key.clone());
        binding.secret_access_key = Some(secret.clone());
    }
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = connections.join_next() => {},
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else { break };
                    let service = service.clone();
                    connections.spawn(async move {
                        let handler = service_fn(move |req| serve(service.clone(), req));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(socket), handler)
                            .await;
                    });
                }
            }
        }
    });
    Ok(Some(LocalObjectStorage(task)))
}

async fn serve(
    service: s3s::service::S3Service,
    req: Request<Incoming>,
) -> Result<Response<Body>, s3s::HttpError> {
    // A browser preflights presigned uploads without signing the OPTIONS request.
    let mut response = if req.method() == Method::OPTIONS {
        Response::new(Body::empty())
    } else {
        Service::call(&service, req).await?
    };
    let headers = response.headers_mut();
    headers.insert("access-control-allow-origin", "*".parse().unwrap());
    headers.insert(
        "access-control-allow-methods",
        "GET, PUT, HEAD".parse().unwrap(),
    );
    headers.insert("access-control-allow-headers", "*".parse().unwrap());
    headers.insert("access-control-expose-headers", "ETag".parse().unwrap());
    Ok(response)
}

#[cfg(test)]
mod tests;
