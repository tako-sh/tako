mod layers;
mod review;

use super::*;
use crate::tls::{CertManager, CertManagerConfig};
use std::collections::HashMap;
use tako_network::{DeviceKind, LocalDeviceKeys, NetworkId};
use tempfile::TempDir;

async fn handle_using<B, F, Fut>(
    request: Request<B>,
    state: Arc<ServerState>,
    authorize: F,
) -> HttpResponse
where
    B: Body<Data = Bytes> + Unpin + Send + 'static,
    B::Error: std::fmt::Display + Send + Sync + 'static,
    F: FnOnce(Vec<u8>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<RpcResponse, StatusCode>> + Send + 'static,
{
    let receipt = Arc::new(parking_lot::Mutex::new(None));
    let saved = receipt.clone();
    handle_with_authority(
        request,
        state,
        move |bytes| async move {
            let result = authorize(bytes).await;
            *saved.lock() = result.as_ref().ok().cloned();
            result
        },
        move |_| async move { receipt.lock().clone().ok_or(StatusCode::UNAUTHORIZED) },
        None,
    )
    .await
}

fn state() -> (TempDir, Arc<ServerState>) {
    std::thread::spawn(|| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("test-bucket")).unwrap();
        let certs = Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: dir.path().join("certs"),
            ..Default::default()
        }));
        let state = Arc::new(
            ServerState::new_with_runtime(
                dir.path().to_path_buf(),
                certs,
                None,
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
                crate::ServerRuntimeConfig::for_defaults(dir.path().to_path_buf()),
            )
            .unwrap(),
        );
        (dir, state)
    })
    .join()
    .expect("state fixture thread")
}

fn signed(action: ManagementAction) -> SignedRequest {
    let keys = LocalDeviceKeys::generate().unwrap();
    let network = NetworkId::random().unwrap();
    let server = keys.device_id(&network, DeviceKind::Server).unwrap();
    SignedRequest::sign(
        &keys,
        network,
        server,
        DeviceKind::Laptop,
        10,
        RpcRequest::Authorize { action },
    )
    .unwrap()
}
fn rpc(body: &[u8], scope: Option<&str>) -> SignedRequest {
    signed(ManagementAction::Rpc {
        scope: scope.map(|s| s.parse().unwrap()),
        sha256: hex::encode(Sha256::digest(body)),
    })
}
fn request(path: &str, signed: &SignedRequest, body: Vec<u8>) -> Request<Full<Bytes>> {
    Request::post(path)
        .header(
            AUTH_HEADER,
            STANDARD.encode(serde_json::to_vec(signed).unwrap()),
        )
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}
fn authorized(signed: &SignedRequest, permissions: Permissions) -> RpcResponse {
    let RpcRequest::Authorize { action } = &signed.request else {
        unreachable!()
    };
    RpcResponse::Authorized {
        signer: signed.signer.clone(),
        permissions,
        action: action.clone(),
    }
}
fn scoped() -> Permissions {
    Permissions::Deploy(["demo/production".parse().unwrap()].into_iter().collect())
}

#[tokio::test]
async fn exact_body_action_and_audience_are_required_before_dispatch() {
    let (_dir, state) = state();
    let body = serde_json::to_vec(&Command::Status {
        app: "demo/production".into(),
    })
    .unwrap();
    let signed = rpc(&body, Some("demo/production"));
    let altered = serde_json::to_vec(&Command::Status {
        app: "other/production".into(),
    })
    .unwrap();
    let response = handle_using(
        request("/v0/management/rpc", &signed, altered),
        state.clone(),
        |_| async { panic!("mismatched body reached agent") },
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = handle_using(
        request("/v0/management/logs", &signed, body.clone()),
        state.clone(),
        |_| async { panic!("wrong action reached agent") },
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let mut wrong = authorized(&signed, scoped());
    if let RpcResponse::Authorized { signer, .. } = &mut wrong {
        *signer = signed.server_id.clone();
    }
    let response = handle_using(
        request("/v0/management/rpc", &signed, body),
        state,
        |_| async { Ok(wrong) },
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn server_admin_still_requires_exact_application_scope() {
    let (_dir, state) = state();
    let body = serde_json::to_vec(&Command::Status {
        app: "demo/production".into(),
    })
    .unwrap();
    for scope in [None, Some("other/production")] {
        let signed = rpc(&body, scope);
        let response = authorized(&signed, Permissions::Full);
        let response = handle_using(
            request("/v0/management/rpc", &signed, body.clone()),
            state.clone(),
            |_| async { Ok(response) },
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn unready_agent_denies_even_probes_and_queries_are_not_authentication() {
    let (_dir, state) = state();
    let body = serde_json::to_vec(&Command::ServerInfo).unwrap();
    let signed = rpc(&body, None);
    let response = handle_using(
        request("/v0/management/rpc", &signed, body.clone()),
        state.clone(),
        |_| async { Err(StatusCode::SERVICE_UNAVAILABLE) },
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = handle_using(
        request("/v0/management/rpc?token=secret", &signed, body),
        state,
        |_| async { panic!("query reached agent") },
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_authorization_and_body_quota_are_rejected() {
    let (_dir, state) = state();
    let body = serde_json::to_vec(&Command::ServerInfo).unwrap();
    let signed = rpc(&body, None);
    let mut req = request("/v0/management/rpc", &signed, body);
    let value = req.headers()[AUTH_HEADER].clone();
    req.headers_mut().append(AUTH_HEADER, value);
    assert_eq!(
        handle_using(req, state, |_| async { panic!("duplicate reached agent") })
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        read_body(
            Full::new(Bytes::from(vec![0; MAX_RPC_BODY + 1])),
            MAX_RPC_BODY
        )
        .await
        .unwrap_err(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn duplex_http_transport_dispatches_authenticated_probe() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (_dir, state) = state();
    let body = serde_json::to_vec(&Command::Hello {
        protocol_version: tako_core::PROTOCOL_VERSION,
    })
    .unwrap();
    let signed = rpc(&body, None);
    let response = authorized(&signed, Permissions::Deploy(Default::default()));
    let expected = signed.clone();
    let (mut client, server) = tokio::io::duplex(16 * 1024);
    let serve = tokio::spawn(async move {
        hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .serve_connection(
                hyper_util::rt::TokioIo::new(server),
                hyper::service::service_fn(move |req| {
                    let state = state.clone();
                    let response = response.clone();
                    let expected = expected.clone();
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            handle_using(req, state, |bytes| async move {
                                assert_eq!(SignedRequest::from_slice(&bytes).unwrap(), expected);
                                Ok(response)
                            })
                            .await,
                        )
                    }
                }),
            )
            .await
            .unwrap();
    });
    let headers = format!(
        "POST /v0/management/rpc HTTP/1.1\r\nHost: reserved-native.invalid\r\n{AUTH_HEADER}: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        STANDARD.encode(serde_json::to_vec(&signed).unwrap()),
        body.len()
    );
    client.write_all(headers.as_bytes()).await.unwrap();
    for chunk in body.chunks(3) {
        client.write_all(chunk).await.unwrap();
    }
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).await.unwrap();
    serve.await.unwrap();
    let wire = String::from_utf8(bytes).unwrap();
    assert!(wire.starts_with("HTTP/1.1 200"), "{wire}");
    assert!(wire.contains("protocol_version"));
    assert!(!wire.contains(&signed.signature));
}

#[tokio::test]
async fn log_descriptor_matches_scope_and_reads_existing_format() {
    let (dir, state) = state();
    let log_dir = dir.path().join("apps/demo/production/logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::write(log_dir.join("current.log"), b"test log\n").unwrap();
    let descriptor = tako_core::logs_request_auth_body("demo/production", 0, 0, None, 100);
    let signed = signed(ManagementAction::Logs {
        scope: Some("demo/production".parse().unwrap()),
        sha256: hex::encode(Sha256::digest(&descriptor)),
    });
    // Logs can contain secrets, so they need full access.
    let response = authorized(&signed, Permissions::Full);
    let req = Request::post("/v0/management/logs")
        .header(
            AUTH_HEADER,
            STANDARD.encode(serde_json::to_vec(&signed).unwrap()),
        )
        .header("x-tako-app", "demo/production")
        .header("x-tako-log-previous-offset", "0")
        .header("x-tako-log-current-offset", "0")
        .header("x-tako-log-max-bytes", "100")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = handle_using(req, state, |_| async { Ok(response) }).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-tako-log-current-offset"], "9");
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "test log\n"
    );
}

fn release_upload() -> Vec<u8> {
    let staging = tempfile::tempdir().unwrap();
    std::fs::write(
        staging.path().join("app.json"),
        serde_json::json!({
            "protocol_version": 0,
            "release_kind": "container",
            "app_name": "demo",
            "environment": "production",
            "version": "v1",
            "idle_timeout": 300,
            "container_image": "docker.io/library/redis:7",
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(staging.path().join("hello.txt"), b"must not be sent").unwrap();
    let upload =
        tako_compose::image_bundle::transfer::prepare(staging.path(), "demo/production", "v1")
            .unwrap();
    assert!(upload.images.is_empty());
    upload.header
}

fn assert_uploaded(dir: &TempDir) {
    let root = dir.path().join("apps/demo/production");
    for path in ["releases/v1", "archives/v1"] {
        let release = root.join(path);
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(release.join("app.json")).unwrap()).unwrap();
        assert_eq!(manifest["container_image"], "docker.io/library/redis:7");
        assert!(!release.join("hello.txt").exists());
    }
}

#[tokio::test]
async fn upload_verifies_digest_and_accepts_only_image_control_data() {
    let (dir, state) = state();
    let payload = release_upload();
    for bad_digest in [true, false] {
        let digest = if bad_digest {
            "00".repeat(32)
        } else {
            hex::encode(Sha256::digest(&payload))
        };
        let descriptor = tako_core::release_images_upload_auth_body(
            "demo/production",
            "v1",
            payload.len() as u64,
            payload.len() as u64,
            &digest,
        );
        let signed = signed(ManagementAction::ReleaseImages {
            scope: Some("demo/production".parse().unwrap()),
            sha256: hex::encode(Sha256::digest(&descriptor)),
        });
        let response = authorized(&signed, scoped());
        let req = Request::post("/v0/management/release-images")
            .header("content-type", tako_core::RELEASE_IMAGES_MEDIA_TYPE)
            .header(
                AUTH_HEADER,
                STANDARD.encode(serde_json::to_vec(&signed).unwrap()),
            )
            .header("x-tako-app", "demo/production")
            .header("x-tako-version", "v1")
            .header("x-tako-images-size", payload.len())
            .header("x-tako-images-expanded-size", payload.len())
            .header("x-tako-images-sha256", digest)
            .body(Full::new(Bytes::from(payload.clone())))
            .unwrap();
        let response = handle_using(req, state.clone(), |_| async { Ok(response) }).await;
        if bad_digest {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let result: tako_core::Response = serde_json::from_slice(&bytes).unwrap();
            assert!(result.error_message().unwrap().contains("SHA-256 mismatch"));
        } else {
            assert_eq!(response.status(), StatusCode::OK);
        }
    }
    assert_uploaded(&dir);
    assert_eq!(
        std::fs::read_dir(dir.path().join("tmp/uploads"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn deploy_clients_make_first_deploys_and_failed_state_reads_deny() {
    let (dir, state) = state();
    let scope: ProjectEnv = "demo/production".parse().unwrap();
    let release = dir.path().join("apps/demo/production/releases/v1");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::write(
        release.join("app.json"),
        r#"{"protocol_version":0,"release_kind":"container","container_image":"redis:7","idle_timeout":300,"environment":"production"}"#,
    )
    .unwrap();
    let routes = vec!["demo.example".into()];
    let command = Command::Deploy {
        app: scope.as_str().to_owned(),
        version: "v1".into(),
        path: release.to_str().unwrap().into(),
        routes: routes.clone(),
        ssl: Default::default(),
        source_ip: Default::default(),
        secrets_digest: None,
        storages: None,
        databases: None,
    };
    let check = || authorize_command(&state, &scoped(), Some(&scope), &command);
    // CI alone can run an app: a deploy client may make the first deploy.
    assert_eq!(check(), Ok(()));
    // A failed state read never authorizes.
    state.state_store.remove_bindings_table();
    assert_eq!(
        check().unwrap_err(),
        "Cannot read provisioned management state"
    );
}

#[test]
fn since_log_reader_skips_large_old_lines_without_unbounded_allocation() {
    let (dir, state) = state();
    let logs = dir.path().join("apps/demo/production/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let mut previous = b"2020-01-01T00:00:00 ".to_vec();
    previous.extend(vec![b'x'; 128 * 1024]);
    previous.extend(b"\n2026-01-01T00:00:00 recent\n");
    std::fs::write(logs.join("previous.log"), previous).unwrap();
    std::fs::write(logs.join("current.log"), b"unstructured\n").unwrap();
    let metadata = Logs {
        app: "demo/production".into(),
        previous: 0,
        current: 0,
        since: Some(1_735_689_600),
        max_bytes: 100,
    };
    let result = super::logs::read(&state, &metadata).unwrap();
    assert_eq!(result.bytes, b"2026-01-01T00:00:00 recent\nunstructured\n");
    assert!(!result.truncated);
    std::fs::write(logs.join("current.log"), vec![b'x'; 128 * 1024]).unwrap();
    let result = super::logs::read(&state, &metadata).unwrap();
    assert!(result.truncated);
    assert!(result.bytes.len() <= metadata.max_bytes);
}

#[test]
fn log_symlink_and_redirected_upload_roots_are_denied() {
    let (dir, _state) = state();
    let logs = dir.path().join("apps/demo/production/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", logs.join("current.log")).unwrap();
    assert!(upload::confined_logs(dir.path(), "demo/production").is_err());
    std::os::unix::fs::symlink("/tmp", dir.path().join("tmp")).unwrap();
    assert!(upload::confined_directory(&dir.path().join("tmp/uploads")).is_err());
}

struct QueueBody(tokio::sync::mpsc::Receiver<Bytes>);
impl Body for QueueBody {
    type Data = Bytes;
    type Error = std::io::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|frame| frame.map(|bytes| Ok(hyper::body::Frame::data(bytes))))
    }
}

#[tokio::test]
async fn disconnected_stream_removes_partial_upload_without_publication() {
    let (dir, state) = state();
    let digest = hex::encode(Sha256::digest(b"complete"));
    let descriptor =
        tako_core::release_images_upload_auth_body("demo/production", "v1", 8, 8, &digest);
    let signed = signed(ManagementAction::ReleaseImages {
        scope: Some("demo/production".parse().unwrap()),
        sha256: hex::encode(Sha256::digest(&descriptor)),
    });
    let response = authorized(&signed, scoped());
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let req = Request::post("/v0/management/release-images")
        .header("content-type", tako_core::RELEASE_IMAGES_MEDIA_TYPE)
        .header(
            AUTH_HEADER,
            STANDARD.encode(serde_json::to_vec(&signed).unwrap()),
        )
        .header("x-tako-app", "demo/production")
        .header("x-tako-version", "v1")
        .header("x-tako-images-size", "8")
        .header("x-tako-images-expanded-size", "8")
        .header("x-tako-images-sha256", digest)
        .body(QueueBody(rx))
        .unwrap();
    let task = tokio::spawn(handle_using(req, state, |_| async { Ok(response) }));
    tx.send(Bytes::from_static(b"com")).await.unwrap();
    let uploads = dir.path().join("tmp/uploads");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if uploads.is_dir() && std::fs::read_dir(&uploads).unwrap().count() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 0);
    assert!(!dir.path().join("apps/demo/production/releases/v1").exists());
}

#[tokio::test]
async fn prepare_upload_rpc_cannot_follow_an_existing_shared_log_redirect() {
    let (dir, state) = state();
    let shared = dir.path().join("apps/demo/production/shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::os::unix::fs::symlink("/tmp", shared.join("logs")).unwrap();
    let command = Command::PrepareReleaseUpload {
        app: "demo/production".into(),
        version: "v1".into(),
    };
    let body = serde_json::to_vec(&command).unwrap();
    let signed = rpc(&body, Some("demo/production"));
    let response = authorized(&signed, scoped());
    let response = handle_using(
        request("/v0/management/rpc", &signed, body),
        state,
        |_| async { Ok(response) },
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn read_only_request_is_authorized_and_answered_while_dispatch_lock_is_held() {
    let (_dir, state) = state();
    let body = serde_json::to_vec(&Command::Status {
        app: "demo/production".into(),
    })
    .unwrap();
    let signed = rpc(&body, Some("demo/production"));
    let response = authorized(&signed, scoped());
    let _lock = state.management_lock.lock().await;
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        handle_using(
            request("/v0/management/rpc", &signed, body),
            state.clone(),
            move |_| async move { Ok(response) },
        ),
    )
    .await
    .expect("inspection must not queue behind lifecycle work");
    assert!(!matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
}

#[tokio::test]
async fn queued_request_checks_authority_only_after_dispatch_lock() {
    let (_dir, state) = state();
    // Mutations queue behind the lock; inspection is dispatched immediately.
    let body = serde_json::to_vec(&Command::Stop {
        app: "demo/production".into(),
        service: None,
    })
    .unwrap();
    let signed = rpc(&body, None);
    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let checked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback_revoked = revoked.clone();
    let callback_checked = checked.clone();
    let lock = state.management_lock.lock().await;
    let pending = tokio::spawn(handle_using(
        request("/v0/management/rpc", &signed, body),
        state.clone(),
        move |_| async move {
            callback_checked.store(true, std::sync::atomic::Ordering::Release);
            assert!(callback_revoked.load(std::sync::atomic::Ordering::Acquire));
            Err(StatusCode::UNAUTHORIZED)
        },
    ));
    tokio::task::yield_now().await;
    assert!(!checked.load(std::sync::atomic::Ordering::Acquire));
    revoked.store(true, std::sync::atomic::Ordering::Release);
    drop(lock);
    assert_eq!(pending.await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert!(checked.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn received_upload_cannot_publish_after_authority_is_withdrawn() {
    let (dir, state) = state();
    let payload = release_upload();
    let digest = hex::encode(Sha256::digest(&payload));
    let descriptor = tako_core::release_images_upload_auth_body(
        "demo/production",
        "v1",
        payload.len() as u64,
        payload.len() as u64,
        &digest,
    );
    let signed = signed(ManagementAction::ReleaseImages {
        scope: Some("demo/production".parse().unwrap()),
        sha256: hex::encode(Sha256::digest(&descriptor)),
    });
    let response = authorized(&signed, scoped());
    let expected = signed.clone();
    let req = Request::post("/v0/management/release-images")
        .header("content-type", tako_core::RELEASE_IMAGES_MEDIA_TYPE)
        .header(
            AUTH_HEADER,
            STANDARD.encode(serde_json::to_vec(&signed).unwrap()),
        )
        .header("x-tako-app", "demo/production")
        .header("x-tako-version", "v1")
        .header("x-tako-images-size", payload.len())
        .header("x-tako-images-expanded-size", payload.len())
        .header("x-tako-images-sha256", digest)
        .body(Full::new(Bytes::from(payload)))
        .unwrap();
    let response = handle_with_authority(
        req,
        state,
        |_| async { Ok(response) },
        move |signed| async move {
            assert_eq!(signed, expected);
            Err(StatusCode::UNAUTHORIZED)
        },
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(!dir.path().join("apps/demo/production/releases/v1").exists());
    assert_eq!(
        std::fs::read_dir(dir.path().join("tmp/uploads"))
            .unwrap()
            .count(),
        0
    );
}
