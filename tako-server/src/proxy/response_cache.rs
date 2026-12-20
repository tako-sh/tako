//! Small, explicitly shared app responses. Cache before downstream compression,
//! without changing the method or stripping conditions on an upstream miss.
use super::request::request_host;
use bytes::Bytes;
use http::Method;
use lru::LruCache;
use parking_lot::Mutex;
use pingora_cache::cache_control::CacheControl;
use pingora_http::{RequestHeader, ResponseHeader};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MIB: usize = 1024 * 1024;
const MAX_BODY: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CacheKey {
    app: Arc<str>,
    digest: [u8; 16],
    encoding: Option<[u8; 16]>,
    generation: u64,
}

impl CacheKey {
    pub(super) fn for_request(
        req: &RequestHeader,
        app: &Arc<str>,
        release: &str,
        service: Option<&str>,
        https: bool,
    ) -> Option<Self> {
        if !matches!(req.method, Method::GET | Method::HEAD)
            || [
                "authorization",
                "cookie",
                "proxy-authorization",
                "upgrade",
                "range",
                "if-range",
                "if-match",
                "if-none-match",
                "if-modified-since",
                "if-unmodified-since",
                "cache-control",
                "pragma",
                "x-tako-internal-token",
            ]
            .iter()
            .any(|name| req.headers.contains_key(*name))
        {
            return None;
        }
        let mut key = Self::resource(req, app, release, service, https);
        if req.headers.contains_key("accept-encoding") {
            let mut bytes = Vec::new();
            for value in req.headers.get_all("accept-encoding") {
                bytes.extend_from_slice(&value.len().to_be_bytes());
                bytes.extend_from_slice(value.as_bytes());
            }
            key.encoding = Some(pingora_cache::CacheKey::new(bytes, "").to_compact().primary);
        }
        Some(key)
    }

    pub(super) fn resource(
        req: &RequestHeader,
        app: &Arc<str>,
        release: &str,
        service: Option<&str>,
        https: bool,
    ) -> Self {
        // App is the outer map key. Frame every variable-length part and keep
        // only a fixed-size digest per URL.
        let host = request_host(req).trim().to_ascii_lowercase();
        let mut bytes = vec![u8::from(https)];
        for part in [
            app.as_bytes(),
            release.as_bytes(),
            service.unwrap_or_default().as_bytes(),
            host.as_bytes(),
            req.raw_path(),
        ] {
            bytes.extend_from_slice(&part.len().to_be_bytes());
            bytes.extend_from_slice(part);
        }
        Self {
            app: app.clone(),
            digest: pingora_cache::CacheKey::new(bytes, "").to_compact().primary,
            encoding: None,
            generation: 0,
        }
    }
}

fn freshness(resp: &ResponseHeader) -> Option<(Duration, Duration)> {
    if resp.status != 200
        || !resp.headers.contains_key("cache-control")
        || [
            "set-cookie",
            "content-range",
            "transfer-encoding",
            "trailer",
            "upgrade",
            "pragma",
        ]
        .iter()
        .any(|name| resp.headers.contains_key(*name))
        || resp
            .headers
            .get_all("vary")
            .iter()
            .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"accept-encoding"))
        || resp.headers.get_all("connection").iter().any(|v| {
            !v.as_bytes().eq_ignore_ascii_case(b"keep-alive")
                && !v.as_bytes().eq_ignore_ascii_case(b"close")
        })
    {
        return None;
    }
    let cc = CacheControl::from_resp_headers(resp)?;
    if cc.has_key("private") || cc.has_key("no-cache") || cc.has_key("no-store") {
        return None;
    }
    let seconds = match cc.s_maxage().ok()? {
        Some(shared) => shared,
        None if cc.public() => cc.max_age().ok()??,
        None => return None,
    };
    let age = match resp.headers.get("age") {
        Some(v) => Duration::from_secs(v.to_str().ok()?.parse().ok()?),
        None => Duration::ZERO,
    };
    let age = match resp.headers.get("date") {
        Some(v) => {
            let date = httpdate::parse_http_date(v.to_str().ok()?).ok()?;
            age.max(SystemTime::now().duration_since(date).unwrap_or_default())
        }
        None => age,
    };
    let ttl = Duration::from_secs(seconds.into()).checked_sub(age)?;
    (!ttl.is_zero()).then_some((age, ttl))
}

#[derive(Debug)]
struct Entry {
    // One representation per resource makes invalidation independent of the
    // writer's Accept-Encoding. Plain responses can be compressed on each hit.
    encoding: Option<[u8; 16]>,
    header: ResponseHeader,
    body: Bytes,
    initial_age: Duration,
    received: Instant,
    ttl: Duration,
    weight: usize,
}

#[derive(Debug)]
struct AppCache {
    entries: LruCache<[u8; 16], (Instant, Arc<Entry>)>,
    bytes: usize,
}

#[derive(Debug)]
struct Pool {
    // A fixed table avoids tracking every URL ever written. Collisions can
    // only skip an unrelated fill, never invalidate another cached entry.
    generations: [u64; 256],
    apps: HashMap<Arc<str>, AppCache>,
    bytes: usize,
}

impl Pool {
    fn new() -> Self {
        Self {
            generations: [0; 256],
            apps: HashMap::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Arc<Entry>> {
        let app = self.apps.get_mut(&key.app)?;
        let (_, entry) = app.entries.peek(&key.digest)?;
        if entry.received.elapsed() >= entry.ttl {
            self.remove(key);
            return None;
        }
        if (entry.header.headers.contains_key("vary")
            || entry.header.headers.contains_key("content-encoding"))
            && entry.encoding != key.encoding
        {
            return None;
        }
        let (used, entry) = app.entries.get_mut(&key.digest)?;
        *used = Instant::now();
        Some(entry.clone())
    }

    fn remove(&mut self, key: &CacheKey) {
        let Some(app) = self.apps.get_mut(&key.app) else {
            return;
        };
        let Some((_, entry)) = app.entries.pop(&key.digest) else {
            return;
        };
        self.bytes -= entry.weight;
        app.bytes -= entry.weight;
        if app.entries.is_empty() {
            self.apps.remove(&key.app);
        }
    }

    fn insert(&mut self, key: CacheKey, entry: Entry, budget: usize) {
        if key.generation != self.generations[key.digest[0] as usize] {
            return;
        }
        let app = self.apps.entry(key.app).or_insert_with(|| AppCache {
            entries: LruCache::unbounded(),
            bytes: 0,
        });
        self.bytes += entry.weight;
        app.bytes += entry.weight;
        if let Some((_, old)) = app
            .entries
            .put(key.digest, (Instant::now(), Arc::new(entry)))
        {
            self.bytes -= old.weight;
            app.bytes -= old.weight;
        }

        // Apps can borrow the whole pool while it is idle. Under pressure,
        // evict from the largest byte user, breaking ties by oldest access.
        while self.bytes > budget {
            let (name, app) = self
                .apps
                .iter_mut()
                .max_by_key(|(_, app)| (app.bytes, Reverse(app.entries.peek_lru().unwrap().1.0)))
                .unwrap();
            let (_, (_, entry)) = app.entries.pop_lru().unwrap();
            self.bytes -= entry.weight;
            app.bytes -= entry.weight;
            if app.entries.is_empty() {
                let name = name.clone();
                self.apps.remove(&name);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct ResponseCache {
    pool: Mutex<Pool>,
    budget: usize,
    fills: Arc<Semaphore>,
}

impl ResponseCache {
    pub(crate) fn for_server(mib: Option<u16>, ram: Option<u64>) -> Option<Arc<Self>> {
        let mib = mib
            .map(usize::from)
            .unwrap_or_else(|| (ram.unwrap_or_default() / 64 / MIB as u64).clamp(32, 64) as usize);
        if mib == 0 {
            return None;
        }
        let total = mib * MIB;
        // Reserve space for incomplete responses inside the same budget.
        // A busy or slow origin must never block the proxy on cache space.
        let pending = total / 8;
        Some(Arc::new(Self {
            pool: Mutex::new(Pool::new()),
            budget: total - pending,
            fills: Arc::new(Semaphore::new(pending)),
        }))
    }

    pub(super) fn invalidate(&self, key: &CacheKey) {
        let mut pool = self.pool.lock();
        let generation = &mut pool.generations[key.digest[0] as usize];
        *generation = generation.wrapping_add(1);
        pool.remove(key);
    }

    pub(super) fn lookup(&self, key: &mut CacheKey) -> Option<(ResponseHeader, Bytes)> {
        // Snapshot before contacting the origin. A write can race both the
        // upstream response headers and its body.
        let entry = {
            let mut pool = self.pool.lock();
            key.generation = pool.generations[key.digest[0] as usize];
            pool.get(key)?
        };
        let mut header = entry.header.clone();
        let age = entry.initial_age + entry.received.elapsed();
        header.insert_header("Age", age.as_secs()).ok()?;
        Some((header, entry.body.clone()))
    }

    pub(super) fn start(
        self: &Arc<Self>,
        key: CacheKey,
        resp: &ResponseHeader,
    ) -> Option<Box<PendingResponse>> {
        let expected = resp
            .headers
            .get("content-length")?
            .to_str()
            .ok()?
            .parse::<usize>()
            .ok()?;
        if expected == 0 || expected > MAX_BODY {
            return None;
        }
        let (initial_age, ttl) = freshness(resp)?;
        // Charge for the entry, key, LRU node, header map and individual
        // fields as well as payload. Even tiny bodies have a nonzero cost.
        let weight = 1024
            + expected
            + resp
                .headers
                .iter()
                .map(|(k, v)| 192 + k.as_str().len() + v.len())
                .sum::<usize>();
        let permit = self
            .fills
            .clone()
            .try_acquire_many_owned(weight.try_into().ok()?)
            .ok()?;
        // Detach values from the upstream read buffer. Hop-by-hop fields and
        // request IDs must never be copied to another connection.
        let mut header = ResponseHeader::build_no_case(200, Some(resp.headers.len())).ok()?;
        for (name, value) in &resp.headers {
            if !matches!(
                name.as_str(),
                "connection"
                    | "keep-alive"
                    | "proxy-connection"
                    | "te"
                    | "proxy-authenticate"
                    | "x-request-id"
                    | "age"
            ) {
                header.append_header(name.clone(), value.as_bytes()).ok()?;
            }
        }
        let encoding = key.encoding;
        Some(Box::new(PendingResponse {
            cache: self.clone(),
            key,
            _permit: permit,
            expected,
            body: Vec::with_capacity(expected),
            entry: Entry {
                encoding,
                header,
                body: Bytes::new(),
                initial_age,
                received: Instant::now(),
                ttl,
                weight,
            },
        }))
    }
}

pub(super) struct PendingResponse {
    cache: Arc<ResponseCache>,
    key: CacheKey,
    _permit: OwnedSemaphorePermit,
    expected: usize,
    body: Vec<u8>,
    entry: Entry,
}

impl PendingResponse {
    pub(super) fn append(&mut self, data: &[u8]) -> bool {
        if data.len() > self.expected - self.body.len() {
            return false;
        }
        self.body.extend_from_slice(data);
        true
    }

    pub(super) fn finish(mut self: Box<Self>) {
        if self.body.len() == self.expected && self.entry.received.elapsed() < self.entry.ttl {
            self.entry.body = Bytes::from(self.body);
            self.cache
                .pool
                .lock()
                .insert(self.key, self.entry, self.cache.budget);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_budget_includes_pending_writes_defaults_and_overrides() {
        for (limit, ram, expected) in [
            (None, None, 32),
            (None, Some(1024), 32),
            (None, Some(3072), 48),
            (None, Some(8192), 64),
            (Some(12), Some(8192), 12),
        ] {
            let cache = ResponseCache::for_server(limit, ram.map(|mib| mib * MIB as u64)).unwrap();
            assert_eq!(
                cache.budget + cache.fills.available_permits(),
                expected * MIB
            );
        }
        assert!(ResponseCache::for_server(Some(0), None).is_none());
    }

    #[test]
    fn replacement_and_expiry_release_all_accounted_bytes() {
        let mut pool = Pool::new();
        let key = CacheKey {
            app: "a".into(),
            digest: [1; 16],
            encoding: None,
            generation: 0,
        };
        for weight in [32, 16] {
            pool.insert(
                key.clone(),
                Entry {
                    encoding: None,
                    header: ResponseHeader::build(200, None).unwrap(),
                    body: Bytes::new(),
                    received: Instant::now() - Duration::from_secs(2),
                    initial_age: Duration::ZERO,
                    ttl: Duration::from_secs(1),
                    weight,
                },
                64,
            );
            assert_eq!(pool.bytes, weight);
            assert_eq!(pool.apps["a"].bytes, weight);
        }
        assert!(pool.get(&key).is_none());
        assert_eq!(pool.bytes, 0);
        assert!(pool.apps.is_empty());
    }
}
