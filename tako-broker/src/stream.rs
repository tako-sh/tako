//! Synchronous facade for use on KV and workflow blocking executors.
//! All applications on this server share a connection, including after a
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
pub struct Bus(Arc<RwLock<Option<Connection>>>);
#[derive(Clone)]
struct Connection {
    client: Client,
    replicas: usize,
}
impl PartialEq for Bus {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Bus {}
#[derive(Clone)]
pub struct Stream {
    bus: Bus,
    name: String,
    subject: String,
    kv: bool,
}
#[derive(Debug)]
pub struct Record {
    pub seq: u64,
    pub subject: String,
    pub bytes: Vec<u8>,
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
    pub fn connect(&self, servers: Vec<String>, token: String, replicas: usize) -> Result<()> {
        if ![1, 3].contains(&replicas) || servers.is_empty() {
            return Err("invalid JetStream placement".into());
        }
        let client = wait(async move {
            let client = async_nats::ConnectOptions::with_token(token)
                .request_timeout(Some(Duration::from_secs(4)))
                .ignore_discovered_servers()
                .connection_timeout(Duration::from_secs(2))
                .connect(servers)
                .await?;
            Ok(client)
        })?;
        let link = Connection { client, replicas };
        link.api("INFO", json!({}))?;
        *self.0.write() = Some(link);
        Ok(())
    }
    pub fn pause(&self) {
        *self.0.write() = None;
    }
    pub fn online(&self) -> bool {
        self.0.read().as_ref().is_some_and(|c| {
            c.client.connection_state() == async_nats::connection::State::Connected
        })
    }
    fn link(&self) -> Result<Connection> {
        self.0
            .read()
            .clone()
            .ok_or_else(|| "network broker unavailable".into())
    }
    pub fn stream_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        loop {
            let r = self
                .link()?
                .api("STREAM.NAMES", json!({"offset":names.len()}))?;
            let total = r["total"].as_u64().ok_or("missing stream count")?;
            let before = names.len();
            if let Some(list) = r["streams"].as_array() {
                for name in list {
                    names.push(name.as_str().ok_or("invalid stream name")?.to_string());
                }
            }
            if names.len() as u64 >= total {
                return Ok(names);
            }
            if before == names.len() {
                return Err("incomplete stream list".into());
            }
        }
    }
    pub fn inspect(&self, name: &str) -> Result<Value> {
        self.link()?.api(&format!("STREAM.INFO.{name}"), json!({}))
    }
    /// Hash names to isolate application and environment subjects, including
    /// names containing dots, wildcards, and non-ASCII characters.
    pub fn namespace(&self, id: &str) -> Stream {
        self.resource(id, true)
    }
    pub fn workflows(&self, app: &str) -> Stream {
        self.resource(app, false)
    }
    fn resource(&self, id: &str, kv: bool) -> Stream {
        let hash = hex::encode(Sha256::digest(id.as_bytes()));
        let (name, subject) = if kv {
            (format!("KV_T{hash}"), format!("$KV.T{hash}"))
        } else {
            (format!("WF_{hash}"), format!("tako.wf.{hash}"))
        };
        Stream {
            bus: self.clone(),
            name,
            subject,
            kv,
        }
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
        let c = self.bus.link()?;
        let info = match self.bus.inspect(&self.name) {
            Ok(info) => info,
            Err(e) if matches!(e.downcast_ref::<Rejected>(), Some(Rejected(10059))) => {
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
                if self.kv {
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
            || config["storage"] != "file"
            || config["discard"] != "new"
            || config["retention"] != "limits"
            || config["allow_direct"] == true
            || config["max_age"].as_u64().unwrap_or_default() != 0
            || (!self.kv
                && config["max_msgs_per_subject"]
                    .as_i64()
                    .is_some_and(|n| n > 0))
            || config["subjects"] != json!([format!("{}.>", self.subject)])
            || (self.kv && (config["max_msgs_per_subject"] != 1 || config["allow_msg_ttl"] != true))
        {
            return Err("incompatible JetStream resource settings".into());
        }
        Ok(())
    }
    pub fn delete(&self) -> Result<()> {
        self.bus
            .link()?
            .api(&format!("STREAM.DELETE.{}", self.name), json!({}))?;
        Ok(())
    }
    pub fn bounds(&self) -> Result<(u64, u64)> {
        self.bounds_at().map(|(first, last, _)| (first, last))
    }
    /// The timestamp belongs to the same leader response as the sequence.
    pub fn bounds_at(&self) -> Result<(u64, u64, String)> {
        let info = self.bus.inspect(&self.name)?;
        let s = &info["state"];
        Ok((
            s["first_seq"].as_u64().ok_or("no first sequence")?,
            s["last_seq"].as_u64().ok_or("no last sequence")?,
            info["ts"].as_str().ok_or("missing broker time")?.to_owned(),
        ))
    }
    /// Go through the stream leader. Direct gets may read a lagging replica.
    fn read(&self, q: Value) -> Result<Option<Record>> {
        let r = match self
            .bus
            .link()?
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
    // MaxBytes is a disk *reservation*. Reserve 8 MiB for each new stream
    // and increase it only on a definitive maximum-bytes rejection. An
    // existing stream keeps its reservation even if another stream fills.
    fn grow(&self) -> Result<()> {
        let mut config = self.bus.inspect(&self.name)?["config"].take();
        let current = config["max_bytes"].as_i64().ok_or("missing reservation")?;
        let limit = if self.kv { 512i64 << 20 } else { 2i64 << 30 };
        if current <= 0 || current >= limit {
            return Err(Rejected(10077).into());
        }
        config["max_bytes"] = json!((current * 2).min(limit));
        self.bus
            .link()?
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
        let mut h = HeaderMap::new();
        if let Some(n) = expected {
            h.insert(
                if self.kv {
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
        let client = self.bus.link()?;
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
    /// Remove the prefix strictly before a committed checkpoint.
    pub fn compact(&self, before: u64) -> Result<()> {
        self.bus.link()?.api(
            &format!("STREAM.PURGE.{}", self.name),
            json!({"seq":before}),
        )?;
        Ok(())
    }
}
