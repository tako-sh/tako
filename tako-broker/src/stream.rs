//! Synchronous facade for use on KV, workflow and channel blocking executors.
//! All applications on this server share a pool per account, including after a
//! broker generation change. Only the server ever gets a credential.
use crate::Result;
use async_nats::{Client, HeaderMap};
use base64::{Engine, engine::general_purpose::STANDARD};
use parking_lot::RwLock;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

#[derive(Clone, Default)]
pub struct Bus {
    #[cfg(feature = "server")]
    pub(crate) projects: Arc<OnceLock<crate::projects::Projects>>,
    links: Arc<RwLock<Links>>,
    #[cfg(feature = "local")]
    local: Option<Arc<crate::local::Local>>,
}
#[derive(Default)]
struct Links {
    epoch: u64,
    clients: Option<[Connection; 3]>,
}

impl Links {
    fn install(&mut self, epoch: u64, clients: Option<[Connection; 3]>) -> Result<()> {
        if self.epoch != epoch {
            return Err("broker placement changed during connection".into());
        }
        self.clients = clients;
        Ok(())
    }
}

#[test]
fn a_fence_rejects_a_connection_completed_by_an_older_worker() {
    let bus = Bus::default();
    let old = bus.epoch();
    let current = bus.fence();
    assert!(bus.links.write().install(old, None).is_err());
    assert!(bus.links.write().install(current, None).is_ok());
    bus.pause();
    assert!(bus.links.write().install(current, None).is_err());
}

#[derive(Clone)]
struct Connection {
    client: Client,
    replicas: usize,
}
impl PartialEq for Bus {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.links, &other.links)
    }
}
impl Eq for Bus {}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Kv,
    Workflow,
    Replay,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Kv, Self::Workflow, Self::Replay];
    pub(crate) fn of(name: &str) -> Result<Self> {
        match name.split_once('_') {
            Some(("KV", _)) => Ok(Self::Kv),
            Some(("WF", _)) => Ok(Self::Workflow),
            Some(("CH", _)) => Ok(Self::Replay),
            _ => Err("unknown broker stream".into()),
        }
    }
    pub(crate) fn user(self) -> &'static str {
        match self {
            Self::Kv => "kv",
            Self::Workflow => "workflow",
            Self::Replay => "replay",
        }
    }
}

/// A replay stream has a hard budget separate from KV and workflow reservations.
pub const REPLAY_LIMIT: i64 = 32 << 20;

#[derive(Clone)]
pub struct Stream {
    bus: Bus,
    name: String,
    subject: String,
    kind: Kind,
}
#[derive(Debug)]
pub struct Record {
    pub seq: u64,
    pub subject: String,
    pub bytes: Vec<u8>,
}

pub struct Usage {
    pub bytes: u64,
    reserved: u64,
}

// Allow for the subject, headers and file-store framing of each message.
fn batch_bytes(frames: &[Vec<u8>]) -> u64 {
    frames.iter().map(|b| b.len() as u64 + 512).sum()
}

impl Usage {
    /// Keep room for the next compacted image even if the account cannot grow.
    pub fn fits_delta(&self, frames: &[Vec<u8>]) -> bool {
        frames.len() <= 1000 && self.bytes + batch_bytes(frames) <= self.reserved / 2
    }
}
#[derive(Debug, thiserror::Error)]
#[error("JetStream rejected operation ({0})")]
pub struct Rejected(pub u64);
pub fn conflict(err: &crate::Error) -> bool {
    matches!(
        err.downcast_ref::<Rejected>(),
        Some(Rejected(10071 | 10070))
    )
}

fn wait<T: Send + 'static>(f: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("tako-jetstream")
            .enable_all()
            .build()
            .expect("broker client runtime")
    });
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    rt.spawn(async move {
        let _ = tx.send(tokio::time::timeout(Duration::from_secs(6), f).await);
    });
    rx.recv()??
}

impl Bus {
    /// Constructing a client does no IO. Stateless apps and live delivery
    /// never need the container runtime.
    #[cfg(feature = "local")]
    pub fn local(root: std::path::PathBuf) -> Self {
        Self {
            local: Some(Arc::new(crate::local::Local::new(root))),
            ..Self::default()
        }
    }

    pub fn connect(&self, servers: Vec<String>, token: String, replicas: usize) -> Result<()> {
        self.connect_for(self.epoch(), servers, token, replicas)
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.links.read().epoch
    }

    pub(crate) fn connect_for(
        &self,
        epoch: u64,
        servers: Vec<String>,
        token: String,
        replicas: usize,
    ) -> Result<()> {
        if self.epoch() != epoch {
            return Err("broker placement changed before connection".into());
        }
        if ![1, 3].contains(&replicas) || servers.is_empty() {
            return Err("invalid JetStream placement".into());
        }
        // Build the new generation off to the side. Never expose a mix of
        // connections from different broker placements.
        let links = wait(async move {
            let connect = |kind: Kind| {
                let opts = async_nats::ConnectOptions::with_user_and_password(
                    kind.user().into(),
                    token.clone(),
                )
                .request_timeout(Some(Duration::from_secs(4)))
                .ignore_discovered_servers()
                .connection_timeout(Duration::from_secs(2));
                let servers = servers.clone();
                async move {
                    opts.connect(servers)
                        .await
                        .map(|client| Connection { client, replicas })
                }
            };
            let (kv, workflow, replay) = tokio::try_join!(
                connect(Kind::Kv),
                connect(Kind::Workflow),
                connect(Kind::Replay)
            )?;
            Ok([kv, workflow, replay])
        })?;
        for link in &links {
            link.api("INFO", json!({}))?;
        }
        self.links.write().install(epoch, Some(links))
    }
    pub fn pause(&self) {
        self.fence();
    }
    pub(crate) fn fence(&self) -> u64 {
        let mut links = self.links.write();
        links.clients = None;
        links.epoch += 1;
        links.epoch
    }
    pub fn online(&self) -> bool {
        self.links.read().clients.as_ref().is_some_and(|links| {
            links
                .iter()
                .all(|c| c.client.connection_state() == async_nats::connection::State::Connected)
        })
    }
    fn link(&self, kind: Kind) -> Result<Connection> {
        #[cfg(feature = "local")]
        if let Some(local) = &self.local
            && !self.online()
        {
            local.ensure(self)?;
        }
        self.links
            .read()
            .clients
            .as_ref()
            .map(|links| links[kind as usize].clone())
            .ok_or_else(|| "network broker unavailable".into())
    }
    pub fn stream_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for kind in Kind::ALL {
            let link = self.link(kind)?;
            let mut offset = 0;
            loop {
                let r = link.api("STREAM.NAMES", json!({"offset":offset}))?;
                let total = r["total"].as_u64().ok_or("missing stream count")?;
                let before = names.len();
                if let Some(list) = r["streams"].as_array() {
                    for name in list {
                        names.push(name.as_str().ok_or("invalid stream name")?.to_string());
                    }
                }
                offset += names.len() - before;
                if offset as u64 >= total {
                    break;
                }
                if before == names.len() {
                    return Err("incomplete stream list".into());
                }
            }
        }
        Ok(names)
    }
    pub fn inspect(&self, name: &str) -> Result<Value> {
        self.link(Kind::of(name)?)?
            .api(&format!("STREAM.INFO.{name}"), json!({}))
    }
    /// Hash names to isolate application and environment subjects, including
    /// names containing dots, wildcards, and non-ASCII characters.
    pub fn namespace(&self, id: &str) -> Stream {
        self.resource(id, Kind::Kv)
    }
    pub fn project_scope(&self, app: &str) -> Result<String> {
        #[cfg(feature = "server")]
        if let Some(projects) = self.projects.get() {
            return projects
                .scope(self, app, crate::projects::Access::Open)?
                .ok_or_else(|| "missing project scope".into());
        }
        Ok(app.to_owned())
    }
    /// Resolve existing history on any server without registering an owner.
    pub fn history_scope(&self, app: &str) -> Result<Option<String>> {
        #[cfg(feature = "server")]
        if let Some(projects) = self.projects.get() {
            return projects.history_scope(self, app);
        }
        Ok(Some(app.to_owned()))
    }
    /// Local maintenance must only touch this server's registered history.
    pub fn registered_scope(&self, app: &str) -> Result<Option<String>> {
        #[cfg(feature = "server")]
        if let Some(projects) = self.projects.get() {
            return projects.scope(self, app, crate::projects::Access::Lookup);
        }
        Ok(Some(app.to_owned()))
    }
    #[cfg(feature = "server")]
    pub fn registered_projects(&self) -> Result<Vec<String>> {
        match self.projects.get() {
            Some(projects) => projects.registered(),
            None => Ok(Vec::new()),
        }
    }
    #[cfg(feature = "server")]
    pub fn abandon_project(&self, app: &str) -> Result<()> {
        if let Some(projects) = self.projects.get() {
            projects.scope(self, app, crate::projects::Access::Abandon)?;
        }
        Ok(())
    }
    #[cfg(feature = "server")]
    pub fn retire_project(&self, app: &str) -> Result<()> {
        if let Some(projects) = self.projects.get() {
            projects.scope(self, app, crate::projects::Access::Retire)?;
        }
        Ok(())
    }
    pub fn workflows(&self, app: &str) -> Stream {
        self.resource(app, Kind::Workflow)
    }
    pub fn channels(&self, app: &str) -> Stream {
        self.resource(app, Kind::Replay)
    }
    fn resource(&self, id: &str, kind: Kind) -> Stream {
        let hash = hex::encode(Sha256::digest(id.as_bytes()));
        let (name, subject) = match kind {
            Kind::Kv => (format!("KV_T{hash}"), format!("$KV.T{hash}")),
            Kind::Workflow => (format!("WF_{hash}"), format!("tako.wf.{hash}")),
            Kind::Replay => (format!("CH_{hash}"), format!("tako.ch.{hash}")),
        };
        Stream {
            bus: self.clone(),
            name,
            subject,
            kind,
        }
    }
}
#[cfg(feature = "server")]
pub(crate) fn remove_server(addr: String, key: String, name: &str) -> Result<()> {
    let client = wait(async move {
        Ok(
            async_nats::ConnectOptions::with_user_and_password("repair".into(), key)
                .ignore_discovered_servers()
                .request_timeout(Some(Duration::from_secs(4)))
                .connect(addr)
                .await?,
        )
    })?;
    let admin = Connection {
        client,
        replicas: 3,
    };
    match admin.api("SERVER.REMOVE", json!({"peer": name})) {
        Ok(v) if v["success"] == true => Ok(()),
        Err(e) if matches!(e.downcast_ref::<Rejected>(), Some(Rejected(10044))) => Ok(()),
        Ok(_) => Err("JetStream server removal was not confirmed".into()),
        Err(e) => Err(e),
    }
}

impl Connection {
    fn api(&self, api: &str, req: Value) -> Result<Value> {
        self.call(
            format!("$JS.API.{api}"),
            HeaderMap::new(),
            serde_json::to_vec(&req)?.into(),
        )
    }
    fn call(&self, subject: String, h: HeaderMap, bytes: bytes::Bytes) -> Result<Value> {
        let c = self.client.clone();
        wait(async move {
            let reply = c.request_with_headers(subject, h, bytes).await?;
            let v: Value = serde_json::from_slice(&reply.payload)?;
            if let Some(error) = v.get("error") {
                return Err(Rejected(error["err_code"].as_u64().unwrap_or_default()).into());
            }
            Ok(v)
        })
    }
}
impl Stream {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn ensure(&self) -> Result<()> {
        self.info(true).map(|_| ())
    }
    /// Validate the stream and return its metadata. Read-only maintenance
    /// must leave a missing stream absent, even if deletion just raced it.
    pub fn info(&self, create: bool) -> Result<Option<Value>> {
        let c = self.bus.link(self.kind)?;
        let info = match self.bus.inspect(&self.name) {
            Ok(info) => info,
            Err(e) if matches!(e.downcast_ref::<Rejected>(), Some(Rejected(10059))) => {
                if !create {
                    return Ok(None);
                }
                let mut cfg = json!({
                    "name": self.name,
                    "storage": "file",
                    "num_replicas": c.replicas,
                    "retention": "limits",
                    "discard": "new",
                    "allow_direct": false,
                    "subjects": [format!("{}.>", self.subject)],
                    "max_bytes": 8i64 << 20,
                });
                if self.kind == Kind::Workflow {
                    cfg["allow_atomic"] = json!(true);
                    cfg["allow_rollup_hdrs"] = json!(true);
                }
                if self.kind == Kind::Kv {
                    cfg["max_msgs_per_subject"] = json!(1);
                    cfg["allow_msg_ttl"] = json!(true);
                    cfg["allow_rollup_hdrs"] = json!(true);
                    cfg["deny_delete"] = json!(true);
                }
                c.api(&format!("STREAM.CREATE.{}", self.name), cfg)?
            }
            Err(e) => return Err(e),
        };
        let config = &info["config"];
        if config["num_replicas"] != c.replicas
            || (self.kind == Kind::Workflow
                && (config["allow_atomic"] != true || config["allow_rollup_hdrs"] != true))
            || (self.kind == Kind::Replay
                && !matches!(config["max_bytes"].as_i64(), Some(1..=REPLAY_LIMIT)))
            || config["storage"] != "file"
            || config["discard"] != "new"
            || config["retention"] != "limits"
            || config["allow_direct"] == true
            || config["max_age"].as_u64().unwrap_or_default() != 0
            || (self.kind != Kind::Kv
                && config["max_msgs_per_subject"]
                    .as_i64()
                    .is_some_and(|n| n > 0))
            || config["subjects"] != json!([format!("{}.>", self.subject)])
            || (self.kind == Kind::Kv
                && (config["max_msgs_per_subject"] != 1 || config["allow_msg_ttl"] != true))
        {
            return Err("incompatible JetStream resource settings".into());
        }
        Ok(Some(info))
    }
    pub fn delete(&self) -> Result<()> {
        match self
            .bus
            .link(self.kind)?
            .api(&format!("STREAM.DELETE.{}", self.name), json!({}))
        {
            Ok(reply) if reply["success"] == true => Ok(()),
            Err(e) if matches!(e.downcast_ref::<Rejected>(), Some(Rejected(10059))) => Ok(()),
            Err(e) => Err(e),
            _ => Err("stream deletion not confirmed".into()),
        }
    }
    pub fn bounds(&self) -> Result<(u64, u64)> {
        self.bounds_at().map(|(first, last, _)| (first, last))
    }
    /// The timestamp belongs to the same leader response as the sequence.
    pub fn bounds_at(&self) -> Result<(u64, u64, String)> {
        self.bounds_with_usage()
            .map(|(first, last, time, _)| (first, last, time))
    }

    pub fn bounds_with_usage(&self) -> Result<(u64, u64, String, Usage)> {
        let info = self.bus.inspect(&self.name)?;
        let s = &info["state"];
        Ok((
            s["first_seq"].as_u64().ok_or("no first sequence")?,
            s["last_seq"].as_u64().ok_or("no last sequence")?,
            info["ts"].as_str().ok_or("missing broker time")?.to_owned(),
            Usage {
                bytes: s["bytes"].as_u64().ok_or("missing usage")?,
                reserved: info["config"]["max_bytes"]
                    .as_u64()
                    .ok_or("missing reservation")?,
            },
        ))
    }
    /// Go through the stream leader. Direct gets may read a lagging replica.
    fn read(&self, q: Value) -> Result<Option<Record>> {
        let r = match self
            .bus
            .link(self.kind)?
            .api(&format!("STREAM.MSG.GET.{}", self.name), q)
        {
            Ok(r) => r,
            Err(e) if matches!(e.downcast_ref::<Rejected>(), Some(Rejected(10037))) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let m = &r["message"];
        Ok(Some(Record {
            seq: m["seq"].as_u64().ok_or("missing sequence")?,
            subject: m["subject"]
                .as_str()
                .and_then(|s| s.strip_prefix(&self.subject))
                .and_then(|s| s.strip_prefix('.'))
                .ok_or("wrong message subject")?
                .to_string(),
            bytes: STANDARD.decode(m["data"].as_str().unwrap_or(""))?,
        }))
    }
    pub fn last(&self, key: &str) -> Result<Option<Record>> {
        self.read(json!({"last_by_subj":format!("{}.{key}",self.subject)}))
    }
    pub fn next(&self, seq: u64) -> Result<Option<Record>> {
        self.read(json!({"seq":seq,"next_by_subj":format!("{}.>",self.subject)}))
    }
    /// Skip other rooms without allocating a consumer for every subscriber.
    pub fn next_for(&self, key: &str, seq: u64) -> Result<Option<Record>> {
        self.read(json!({"seq":seq,"next_by_subj":format!("{}.{key}",self.subject)}))
    }

    /// JetStream purges strictly before seq. A concurrent append survives.
    pub fn trim_room(&self, key: &str, before: u64) -> Result<()> {
        if self.kind != Kind::Replay
            || key.len() != 64
            || !key.bytes().all(|b| b.is_ascii_hexdigit())
            || before == 0
        {
            return Err("invalid replay prefix".into());
        }
        let res = self.bus.link(self.kind)?.api(
            &format!("STREAM.PURGE.{}", self.name),
            json!({"filter":format!("{}.{key}",self.subject),"seq":before}),
        )?;
        if res["success"] != true {
            return Err("channel history purge failed".into());
        }
        Ok(())
    }
    pub fn room_keys(&self, offset: usize) -> Result<Vec<String>> {
        if self.kind != Kind::Replay {
            return Err("not a replay stream".into());
        }
        let res = self.bus.link(self.kind)?.api(
            &format!("STREAM.INFO.{}", self.name),
            json!({"subjects_filter":format!("{}.>",self.subject),"offset":offset}),
        )?;
        let prefix = format!("{}.", self.subject);
        Ok(res["state"]["subjects"]
            .as_object()
            .into_iter()
            .flat_map(|obj| obj.keys())
            .filter_map(|name| name.strip_prefix(&prefix).map(str::to_owned))
            .collect())
    }
    #[cfg(feature = "testing")]
    pub fn grow_for_test(&self, doublings: u8) -> Result<()> {
        for _ in 0..doublings {
            self.grow()?;
        }
        Ok(())
    }

    // MaxBytes is a disk *reservation*. Reserve 8 MiB for each new stream
    // and increase it only on a definitive maximum-bytes rejection. An
    // existing stream keeps its reservation even if another stream fills.
    fn grow(&self) -> Result<()> {
        let mut config = self.bus.inspect(&self.name)?["config"].take();
        let current = config["max_bytes"].as_i64().ok_or("missing reservation")?;
        let limit = match self.kind {
            Kind::Kv => 512i64 << 20,
            Kind::Workflow => 2i64 << 30,
            Kind::Replay => REPLAY_LIMIT,
        };
        if current <= 0 || current >= limit {
            return Err(Rejected(10077).into());
        }
        config["max_bytes"] = json!((current * 2).min(limit));
        self.bus
            .link(self.kind)?
            .api(&format!("STREAM.UPDATE.{}", self.name), config)?;
        Ok(())
    }
    pub fn append(
        &self,
        key: &str,
        data: Vec<u8>,
        expected: Option<u64>,
        ttl_ms: Option<u64>,
    ) -> Result<u64> {
        self.publish(key, data, expected, ttl_ms, None)
    }

    /// Conditional publish across subjects in a single KV stream. Changing
    /// the snapshot marker fences any writer that read the previous marker.
    pub fn put_at_marker(
        &self,
        key: &str,
        data: Vec<u8>,
        ttl_ms: Option<u64>,
        marker: u64,
    ) -> Result<u64> {
        if self.kind != Kind::Kv {
            return Err("expected KV stream".into());
        }
        self.publish(key, data, Some(marker), ttl_ms, Some("pin"))
    }

    pub fn purge_snapshot(&self, marker: u64) -> Result<()> {
        if self.kind != Kind::Kv || marker == 0 {
            return Err("invalid KV checkpoint".into());
        }
        let c = self.bus.link(self.kind)?;
        let op = format!("STREAM.PURGE.{}", self.name);
        // A delayed cleanup must never erase a newer snapshot's fence.
        for query in [
            json!({"filter":format!("{}.pin", self.subject), "seq":marker + 1}),
            json!({"filter":format!("{}.before.{}.*", self.subject, marker)}),
        ] {
            if c.api(&op, query)?["success"] != true {
                return Err("snapshot cleanup failed".into());
            }
        }
        Ok(())
    }

    fn publish(
        &self,
        key: &str,
        data: Vec<u8>,
        expected: Option<u64>,
        ttl_ms: Option<u64>,
        fence: Option<&str>,
    ) -> Result<u64> {
        let mut h = HeaderMap::new();
        if let Some(subject) = fence {
            h.insert(
                "Nats-Expected-Last-Subject-Sequence-Subject",
                format!("{}.{subject}", self.subject).as_str(),
            );
        }
        if let Some(n) = expected {
            h.insert(
                if self.kind == Kind::Kv {
                    "Nats-Expected-Last-Subject-Sequence"
                } else {
                    "Nats-Expected-Last-Sequence"
                },
                n.to_string().as_str(),
            );
        }
        if let Some(ttl) = ttl_ms {
            // JetStream reclaims on whole seconds. The payload holds the
            // exact deadline and callers filter at millisecond precision.
            h.insert("Nats-TTL", ttl.div_ceil(1000).max(1).to_string().as_str());
        }
        h.insert("Nats-Expected-Stream", self.name.as_str());
        let subject = format!("{}.{key}", self.subject);
        let client = self.bus.link(self.kind)?;
        let data = bytes::Bytes::from(data);
        let ack = match client.call(subject.clone(), h.clone(), data.clone()) {
            Err(e) if matches!(e.downcast_ref::<Rejected>(), Some(Rejected(10077))) => {
                self.grow()?;
                client.call(subject, h, data)?
            }
            result => result?,
        };
        if ack["stream"] != self.name {
            return Err("invalid stream acknowledgement".into());
        }
        Ok(ack["seq"].as_u64().ok_or("missing commit sequence")?)
    }
    /// Both this image and its replacement must fit. Never borrow the
    /// second half of the reservation for ordinary writes.
    pub fn reserve_checkpoint(&self, frames: &[Vec<u8>]) -> Result<()> {
        if self.kind != Kind::Workflow
            || frames.len() > 1000
            || frames.iter().any(|f| f.len() + 512 > 8 << 20)
        {
            return Err("checkpoint exceeds atomic batch limits".into());
        }
        let required = batch_bytes(frames);
        loop {
            let info = self.bus.inspect(&self.name)?;
            let used = info["state"]["bytes"]
                .as_u64()
                .ok_or("missing stream usage")?;
            let reserved = info["config"]["max_bytes"]
                .as_u64()
                .ok_or("missing stream reservation")?;
            if required + used <= reserved && required <= reserved / 2 {
                return Ok(());
            }
            self.grow()?;
        }
    }

    /// Keep every part of a workflow checkpoint in one JetStream transaction.
    /// The leader checks the prior head at commit, just as for a single delta.
    pub fn checkpoint(&self, expected: u64, mut frames: Vec<Vec<u8>>, full: bool) -> Result<u64> {
        if self.kind != Kind::Workflow || frames.is_empty() || frames.len() > 1000 {
            return Err("invalid workflow checkpoint".into());
        }
        if !full && frames.len() == 1 {
            return self.append("commit", frames.pop().unwrap(), Some(expected), None);
        }
        let count = frames.len() as u64;
        let c = self.bus.link(self.kind)?.client;
        let subject = format!("{}.commit", self.subject);
        let name = self.name.clone();
        let batch = c.new_inbox().to_string().replace('.', "");
        let id = batch.clone();
        let ack = wait(async move {
            for (i, frame) in frames.into_iter().enumerate() {
                let mut headers = HeaderMap::new();
                headers.insert("Nats-Expected-Stream", name.as_str());
                headers.insert("Nats-Batch-Id", id.as_str());
                headers.insert("Nats-Batch-Sequence", (i + 1).to_string().as_str());
                if i == 0 {
                    headers.insert("Nats-Expected-Last-Sequence", expected.to_string().as_str());
                    // Replace the old prefix as part of this same atomic
                    // publish. A lost reply never leaves a purge to retry.
                    if full {
                        headers.insert("Nats-Rollup", "all");
                    }
                }
                if i as u64 + 1 == count {
                    headers.insert("Nats-Batch-Commit", "1");
                    let reply = c
                        .request_with_headers(subject, headers, frame.into())
                        .await?;
                    return Ok(serde_json::from_slice::<Value>(&reply.payload)?);
                }
                c.publish_with_headers(subject.clone(), headers, frame.into())
                    .await?;
            }
            Err("missing batch commit".into())
        })?;
        if let Some(code) = ack["error"]["err_code"].as_u64() {
            return Err(Rejected(code).into());
        }
        if ack["stream"] != self.name
            || ack["batch"] != batch
            || ack["count"] != count
            || ack["seq"] != expected + count
        {
            return Err("invalid atomic checkpoint acknowledgment".into());
        }
        Ok(expected + count)
    }
}
