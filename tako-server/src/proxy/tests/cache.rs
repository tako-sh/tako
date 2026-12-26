use super::super::response_cache::CacheKey;
use super::*;
use pingora_core::apps::ServerApp;
use pingora_core::protocols::l4::stream::Stream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn request(method: &str, host: &str, path: &str) -> RequestHeader {
    let mut req = RequestHeader::build(method, path.as_bytes(), None).unwrap();
    req.insert_header("host", host).unwrap();
    req
}

fn key(req: &RequestHeader) -> Option<CacheKey> {
    CacheKey::for_request(req, &"app".into(), "v1", None, true)
}

fn response(control: &str, size: usize) -> ResponseHeader {
    let mut resp = ResponseHeader::build(200, None).unwrap();
    resp.insert_header("cache-control", control).unwrap();
    resp.insert_header("content-length", size).unwrap();
    resp
}

#[test]
fn requests_with_private_data_conditions_or_cache_instructions_bypass() {
    let mut req = request("GET", "example.com", "/");
    assert!(key(&req).is_some());
    for name in [
        "authorization",
        "cookie",
        "range",
        "upgrade",
        "if-none-match",
        "if-modified-since",
        "cache-control",
        "pragma",
        "x-tako-internal-token",
    ] {
        req.insert_header(name, "test").unwrap();
        assert!(key(&req).is_none(), "{name}");
        req.remove_header(name);
    }
    assert!(key(&request("POST", "example.com", "/")).is_none());
}

#[test]
fn keys_separate_hosts_queries_schemes_apps_services_releases_and_encodings() {
    let mut req = request("GET", "a.test", "/x?q=1");
    let base = key(&req).unwrap();
    assert_eq!(base, key(&request("HEAD", "A.TEST", "/x?q=1")).unwrap());
    assert_ne!(base, key(&request("GET", "b.test", "/x?q=1")).unwrap());
    assert_ne!(base, key(&request("GET", "a.test", "/x?q=2")).unwrap());
    for (app, release, service, https) in [
        ("other", "v1", None, true),
        ("app", "v2", None, true),
        ("app", "v1", Some("api"), true),
        ("app", "v1", None, false),
    ] {
        assert_ne!(
            base,
            CacheKey::for_request(&req, &app.into(), release, service, https).unwrap()
        );
    }
    req.insert_header("accept-encoding", "gzip").unwrap();
    assert_ne!(base, key(&req).unwrap());
}

#[test]
fn admission_requires_an_explicit_shared_lifetime_and_bounded_body() {
    let cache = ResponseCache::for_server(None, None).unwrap();
    let k = key(&request("GET", "example.com", "/")).unwrap();
    let eligible = |resp: &ResponseHeader| cache.start(k.clone(), resp).is_some();
    assert!(eligible(&response("public, max-age=60", 256 * 1024)));
    assert!(eligible(&response("max-age=0, s-maxage=60", 1)));
    for cc in [
        "",
        "max-age=100",
        "public",
        "public, max-age=0",
        "public, max-age=60, s-maxage=0",
        "no-store, s-maxage=60",
        "private, s-maxage=60",
        "no-cache, public, max-age=60",
        "private=\"x-name\", public, max-age=60",
    ] {
        assert!(!eligible(&response(cc, 1)), "{cc}");
    }
    for (name, value) in [
        ("age", "60"),
        ("date", "Thu, 01 Jan 1970 00:00:00 GMT"),
        ("set-cookie", "id=1"),
        ("content-range", "bytes 0-0/2"),
        ("vary", "cookie"),
        ("vary", "*"),
        ("transfer-encoding", "chunked"),
        ("connection", "x-private"),
        ("content-length", "262145"),
    ] {
        let mut resp = response("s-maxage=60", 1);
        resp.insert_header(name, value).unwrap();
        assert!(!eligible(&resp), "{name}");
    }
    let mut resp = response("s-maxage=60", 1);
    resp.insert_header("vary", "Accept-Encoding").unwrap();
    assert!(eligible(&resp));
    resp.remove_header("content-length");
    assert!(!eligible(&resp));
}

#[test]
fn encoded_responses_never_cross_variants_and_writes_clear_the_resource() {
    let cache = ResponseCache::for_server(None, None).unwrap();
    let mut req = request("GET", "example.com", "/");
    let mut plain = key(&req).unwrap();
    req.insert_header("accept-encoding", "gzip").unwrap();
    let mut gzip = key(&req).unwrap();
    let mut resp = response("s-maxage=60", 4);
    resp.insert_header("vary", "Accept-Encoding").unwrap();
    let mut pending = cache.start(gzip.clone(), &resp).unwrap();
    assert!(pending.append(b"da"));
    assert!(cache.lookup(&mut gzip).is_none());
    assert!(pending.append(b"ta"));
    pending.finish();
    assert_eq!(cache.lookup(&mut gzip).unwrap().1, "data");
    assert!(cache.lookup(&mut plain).is_none());
    cache.invalidate(&plain);
    assert!(cache.lookup(&mut gzip).is_none());
}

#[test]
fn a_write_during_an_origin_request_prevents_stale_refill() {
    let cache = ResponseCache::for_server(None, None).unwrap();
    let mut k = key(&request("GET", "example.com", "/")).unwrap();
    let resp = response("s-maxage=60", 1);
    for before_headers in [true, false] {
        assert!(cache.lookup(&mut k).is_none());
        if before_headers {
            cache.invalidate(&k);
        }
        let mut stale = cache.start(k.clone(), &resp).unwrap();
        if !before_headers {
            cache.invalidate(&k);
        }
        assert!(stale.append(b"1"));
        stale.finish();
        assert!(cache.lookup(&mut k).is_none());
    }
    let mut fresh = cache.start(k.clone(), &resp).unwrap();
    assert!(fresh.append(b"2"));
    fresh.finish();
    assert_eq!(cache.lookup(&mut k).unwrap().1, "2");
}

#[test]
fn unfinished_oversized_and_concurrent_fills_do_not_escape_the_budget() {
    let cache = ResponseCache::for_server(Some(1), None).unwrap();
    let mut k = key(&request("GET", "example.com", "/")).unwrap();
    let resp = response("s-maxage=60", 80 * 1024);
    let mut partial = cache.start(k.clone(), &resp).unwrap();
    assert!(partial.append(b"short"));
    assert!(cache.start(k.clone(), &resp).is_none());
    partial.finish();
    assert!(cache.lookup(&mut k).is_none());
    let mut overflow = cache.start(k.clone(), &resp).unwrap();
    assert!(!overflow.append(&vec![0; 80 * 1024 + 1]));
    drop(overflow);
    assert!(cache.lookup(&mut k).is_none());
    assert!(cache.start(k, &resp).is_some());
}

#[test]
fn pressure_evicts_the_largest_apps_least_recently_used_response() {
    let cache = ResponseCache::for_server(Some(1), None).unwrap();
    let k = |app: &str, path: &str| {
        CacheKey::for_request(
            &request("GET", "example.com", path),
            &app.into(),
            "v1",
            None,
            true,
        )
        .unwrap()
    };
    let fill = |app: &str, path: &str, size| {
        let mut pending = cache
            .start(k(app, path), &response("s-maxage=60", size))
            .unwrap();
        assert!(pending.append(&vec![42; size]));
        pending.finish();
    };
    // The quiet app owns more entries but far fewer bytes. It should survive.
    for id in 0..20 {
        fill("quiet", &format!("/{id}"), 10);
    }
    for id in 0..8 {
        fill("busy", &format!("/{id}"), 100 * 1024);
    }
    assert!(cache.lookup(&mut k("busy", "/0")).is_some());
    fill("busy", "/8", 100 * 1024);
    assert!(cache.lookup(&mut k("busy", "/1")).is_none());
    assert!(cache.lookup(&mut k("busy", "/0")).is_some());
    assert!(cache.lookup(&mut k("quiet", "/0")).is_some());
}

async fn through_proxy(
    proxy: &Arc<pingora_proxy::HttpProxy<TakoProxy>>,
    method: &str,
    headers: &str,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    let proxy = proxy.clone();
    let (_tx, shutdown) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        proxy
            .process_new(Box::new(Stream::from(stream)), &shutdown)
            .await
    });
    let req = format!(
        "{method} /hello HTTP/1.1\r\nHost: app.example\r\nConnection: close\r\n{headers}\r\n"
    );
    client.write_all(req.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    task.await.unwrap();
    assert!(response.contains("HTTP/1.1 200"), "{response}");
    response.to_ascii_lowercase()
}

#[tokio::test]
async fn public_proxy_reuses_get_for_head_and_get_but_bypasses_cookies() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let temp = TempDir::new().unwrap();
    let manager = Arc::new(ProjectManager::new(temp.path().into()));
    let app = manager.register_project(ProjectConfig {
        name: "app".into(),
        version: "v1".into(),
        path: temp.path().into(),
        ..Default::default()
    });
    let instance = app.allocate_instance();
    instance.set_port(origin.local_addr().unwrap().port());
    app.set_instance_state(&instance, InstanceState::Healthy);
    app.set_state(crate::socket::ProjectState::Running);
    let lb = Arc::new(LoadBalancer::new(manager));
    lb.register_project(app);
    let mut routes = RouteTable::default();
    routes.set_app_routes("app".into(), vec!["app.example".into()]);
    let proxy = TakoProxy::new(
        lb,
        Arc::new(RwLock::new(routes)),
        ProxyConfig {
            redirect_http_to_https: false,
            response_cache: ResponseCache::for_server(None, None),
            ..Default::default()
        },
        Arc::new(ColdStartManager::new(ColdStartConfig::default())),
        CloudflareIpRanges::default(),
    );
    let proxy = Arc::new(pingora_proxy::http_proxy(&Arc::default(), proxy));
    let server = tokio::spawn(async move {
        for id in 1..=4 {
            let (socket, _) = origin.accept().await.unwrap();
            let mut session = pingora_proxy::Session::new_h1(Box::new(Stream::from(socket)));
            session.read_request().await.unwrap();
            if id == 1 {
                session
                    .write_response_header(
                        Box::new(ResponseHeader::build(103, None).unwrap()),
                        false,
                    )
                    .await
                    .unwrap();
            }
            let mut header = response("public, max-age=60", 1);
            header.insert_header("connection", "close").unwrap();
            header.insert_header("age", "12").unwrap();
            session
                .write_response_header(Box::new(header), false)
                .await
                .unwrap();
            session
                .write_response_body(Some(id.to_string().into()), true)
                .await
                .unwrap();
        }
    });
    let first = through_proxy(&proxy, "GET", "X-Request-ID: first\r\n").await;
    assert!(first.ends_with("\r\n\r\n1"), "{first}");
    let hit = through_proxy(&proxy, "GET", "X-Request-ID: second\r\n").await;
    assert!(hit.ends_with("\r\n\r\n1"), "{hit}");
    assert!(hit.contains("x-request-id: second"), "{hit}");
    let age: u64 = hit
        .lines()
        .find_map(|line| line.strip_prefix("age: "))
        .unwrap()
        .parse()
        .unwrap();
    assert!((12..60).contains(&age));
    let head = through_proxy(&proxy, "HEAD", "").await;
    assert!(
        head.ends_with("\r\n\r\n") && head.contains("content-length: 1"),
        "{head}"
    );
    let private = through_proxy(&proxy, "GET", "Cookie: user=me\r\n").await;
    assert!(private.ends_with("\r\n\r\n2"), "{private}");
    let write = through_proxy(
        &proxy,
        "POST",
        "Content-Length: 0\r\nAccept-Encoding: gzip\r\n",
    )
    .await;
    assert!(write.ends_with("\r\n\r\n3"), "{write}");
    let after = through_proxy(&proxy, "GET", "").await;
    assert!(after.ends_with("\r\n\r\n4"), "{after}");
    server.await.unwrap();
}
