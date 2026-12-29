//! The catalog maps each logical namespace to an opaque generation. Restores
//! upload and validate a separate bucket before atomically changing the pointer.
use crate::{
    Clock, Stats, StoreError, StoreId, export, generate_token,
    store::{storage, weight},
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::Arc,
};
use tako_broker::{Bus, stream::Stream};
use tako_core::KvRequest;
type Result<T> = std::result::Result<T, StoreError>;
#[derive(Clone)]
pub(crate) struct Network {
    bus: Bus,
    home: String,
    clock: Clock,
    saved: Arc<Mutex<HashMap<String, (String, u64)>>>,
}
#[derive(Serialize, Deserialize)]
struct Pointer {
    generation: String,
    bucket: String,
}
#[derive(Serialize, Deserialize)]
struct Grant {
    hash: [u8; 32],
    names: BTreeMap<String, String>,
}
fn hash(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
fn address(home: &str, name: &StoreId) -> String {
    hash(&format!("namespace/{home}/{name}"))
}
fn acl(home: &str, scope: &str) -> String {
    hash(&format!("grant/{home}/{scope}"))
}
fn payload(key: &str, expires: u64, json: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(10 + key.len() + json.len());
    body.extend_from_slice(&expires.to_be_bytes());
    body.extend_from_slice(&(key.len() as u16).to_be_bytes());
    body.extend_from_slice(key.as_bytes());
    body.extend_from_slice(json);
    body
}
fn unpack(data: &[u8], now: u64) -> Result<Option<(&str, u64, &[u8])>> {
    if data.is_empty() {
        return Ok(None);
    }
    let invalid = || storage("invalid KV record");
    let expires = u64::from_be_bytes(data.get(..8).ok_or_else(invalid)?.try_into().unwrap());
    if expires != 0 && expires <= now {
        return Ok(None);
    }
    let len = u16::from_be_bytes(data.get(8..10).ok_or_else(invalid)?.try_into().unwrap()) as usize;
    let key = std::str::from_utf8(data.get(10..10 + len).ok_or_else(invalid)?).map_err(storage)?;
    Ok(Some((key, expires, &data[10 + len..])))
}
// The broker expires abandoned pins and their bounded copy-on-write data.
// If a pin expires before the scan finishes, the export fails closed.
const PIN_MS: u64 = 15 * 60 * 1000;

fn write(stream: &Stream, key: &str, bytes: Vec<u8>, ttl: Option<u64>) -> Result<()> {
    let mut pin = 0;
    for _ in 0..8 {
        if pin != 0
            && let Some(row) = stream.last(key).map_err(storage)?
            && row.seq < pin
            && !row.bytes.is_empty()
        {
            let subject = format!("before.{pin}.{key}");
            if let Err(e) = stream.append(&subject, row.bytes, Some(0), Some(PIN_MS * 2))
                && !tako_broker::stream::conflict(&e)
            {
                return Err(storage(e));
            }
        }
        match stream.put_at_marker(key, bytes.clone(), ttl, pin) {
            Ok(_) => return Ok(()),
            Err(e) if tako_broker::stream::conflict(&e) => {
                pin = stream.last("pin").map_err(storage)?.map_or(0, |r| r.seq);
            }
            Err(e) => return Err(storage(e)),
        }
    }
    Err(storage("KV snapshot changed repeatedly"))
}

fn scan(
    stream: &Stream,
    mut seq: u64,
    last: u64,
    filter: Option<&str>,
    mut visit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    while seq <= last && seq > 0 {
        let next = match filter {
            Some(subject) => stream.next_for(subject, seq),
            None => stream.next(seq),
        };
        let Some(row) = next.map_err(storage)? else {
            break;
        };
        if row.seq > last {
            break;
        }
        if row.seq < seq {
            return Err(storage("invalid snapshot sequence"));
        }
        seq = row.seq + 1;
        if filter.is_some() || row.subject.len() == 64 {
            visit(&row.bytes)?;
        }
    }
    Ok(())
}

impl Network {
    pub fn new(bus: Bus, home: String, clock: Clock) -> Self {
        Self {
            bus,
            home,
            clock,
            saved: Default::default(),
        }
    }
    fn catalog(&self) -> Stream {
        self.bus.namespace("@catalog")
    }
    fn stream(&self, bucket: &str) -> Stream {
        self.bus.namespace(&format!("kv/{bucket}"))
    }
    fn read(&self, home: &str, id: &StoreId) -> Result<(u64, Pointer)> {
        let row = self
            .catalog()
            .last(&address(home, id))
            .map_err(storage)?
            .ok_or(StoreError::Closed)?;
        if row.bytes.is_empty() {
            return Err(StoreError::Closed);
        }
        Ok((
            row.seq,
            serde_json::from_slice(&row.bytes).map_err(storage)?,
        ))
    }
    pub fn create(&self, id: &StoreId, generation: &str) -> Result<()> {
        let catalog = self.catalog();
        catalog.ensure().map_err(storage)?;
        let key = address(&self.home, id);
        let prior = catalog.last(&key).map_err(storage)?;
        if let Some(row) = &prior
            && !row.bytes.is_empty()
        {
            let p: Pointer = serde_json::from_slice(&row.bytes).map_err(storage)?;
            if p.generation == generation {
                return Ok(());
            }
            return Err(storage("namespace already exists"));
        }
        let p = Pointer {
            generation: generation.into(),
            bucket: generate_token(),
        };
        self.stream(&p.bucket).ensure().map_err(storage)?;
        catalog
            .append(
                &key,
                serde_json::to_vec(&p).map_err(storage)?,
                Some(prior.map_or(0, |r| r.seq)),
                None,
            )
            .map_err(storage)?;
        Ok(())
    }
    pub fn delete(&self, id: &StoreId) -> Result<()> {
        let (seq, p) = match self.read(&self.home, id) {
            Ok(v) => v,
            Err(StoreError::Closed) => return Ok(()),
            Err(e) => return Err(e),
        };
        self.catalog()
            .append(&address(&self.home, id), vec![], Some(seq), None)
            .map_err(storage)?;
        self.stream(&p.bucket).delete().map_err(storage)?;
        self.changed(id);
        Ok(())
    }
    pub fn grant(&self, scope: &str, ids: &BTreeSet<String>, token: &str) -> Result<()> {
        let mut names = BTreeMap::new();
        for name in ids {
            let id = StoreId::parse(name).map_err(storage)?;
            names.insert(name.clone(), self.read(&self.home, &id)?.1.generation);
        }
        let grant = Grant {
            hash: crate::hash_token(token),
            names,
        };
        self.catalog()
            .append(
                &acl(&self.home, scope),
                serde_json::to_vec(&grant).map_err(storage)?,
                None,
                None,
            )
            .map_err(storage)?;
        Ok(())
    }
    pub fn call(
        &self,
        id: &StoreId,
        peer: Option<(&str, &str, &str)>,
        request: KvRequest,
    ) -> Result<Option<Vec<u8>>> {
        let home = peer.map_or(self.home.as_str(), |(host, _, _)| host);
        let (_, p) = self.read(home, id)?;
        if let Some((_, scope, key)) = peer {
            let row = self
                .catalog()
                .last(&acl(home, scope))
                .map_err(storage)?
                .ok_or(StoreError::Closed)?;
            let grant: Grant = serde_json::from_slice(&row.bytes).map_err(storage)?;
            if !crate::host::constant_time_eq(&crate::hash_token(key), &grant.hash)
                || grant.names.get(id.as_str()) != Some(&p.generation)
            {
                return Err(StoreError::Closed);
            }
        }
        let stream = self.stream(&p.bucket);
        match request {
            KvRequest::Get { key } => {
                let Some(row) = stream.last(&hash(&key)).map_err(storage)? else {
                    return Ok(None);
                };
                if let Some((k, _, json)) = unpack(&row.bytes, (self.clock)())? {
                    if k != key {
                        return Err(storage("invalid KV address"));
                    }
                    return Ok(Some(json.to_vec()));
                }
            }
            KvRequest::Put { key, json, ttl_ms } => {
                let deadline = ttl_ms.map_or(0, |ttl| (self.clock)().saturating_add(ttl));
                write(
                    &stream,
                    &hash(&key),
                    payload(&key, deadline, json.as_bytes()),
                    ttl_ms,
                )?;
            }
            KvRequest::Delete { key } => {
                write(&stream, &hash(&key), vec![], Some(1000))?;
            }
        }
        Ok(None)
    }
    pub fn size(&self, id: &StoreId) -> Result<u64> {
        let (_, p) = self.read(&self.home, id)?;
        let info = self
            .bus
            .inspect(self.stream(&p.bucket).name())
            .map_err(storage)?;
        info["state"]["bytes"]
            .as_u64()
            .ok_or_else(|| storage("missing KV size"))
    }
    pub fn revision(&self, id: &StoreId) -> Result<(String, u64)> {
        let (_, p) = self.read(&self.home, id)?;
        let last = self.stream(&p.bucket).bounds().map_err(storage)?.1;
        Ok((p.bucket, last))
    }
    pub fn changed(&self, id: &StoreId) {
        self.saved.lock().remove(id.as_str());
    }
    pub fn mark(&self, id: &StoreId, revision: (String, u64)) {
        self.saved.lock().insert(id.to_string(), revision);
    }
    pub fn dirty(&self, id: &StoreId) -> bool {
        self.revision(id)
            .map_or(true, |r| self.saved.lock().get(id.as_str()) != Some(&r))
    }
    pub fn snapshot(&self, id: &StoreId, path: Option<&Path>) -> Result<(Stats, (String, u64))> {
        let (_, p) = self.read(&self.home, id)?;
        let stream = self.stream(&p.bucket);
        let now = (self.clock)();
        let Some(path) = path else {
            let (first, last) = stream.bounds().map_err(storage)?;
            let mut stats = Stats::default();
            scan(&stream, first, last, None, |data| {
                if let Some((key, expiry, value)) = unpack(data, now)? {
                    stats.keys += 1;
                    stats.bytes += weight(key, value.len());
                    stats.expires += u64::from(expiry != 0);
                }
                Ok(())
            })?;
            return Ok((stats, (p.bucket, last)));
        };
        let mut writer = export::Writer::create(path)?;
        let pin = stream
            .append("pin", vec![1], Some(0), Some(PIN_MS))
            .map_err(storage)?;
        let result = (|| {
            let mut insert = |data: &[u8]| {
                if let Some((key, expiry, value)) = unpack(data, now)? {
                    writer.insert(key, expiry, value)?;
                }
                Ok(())
            };
            let (first, _) = stream.bounds().map_err(storage)?;
            scan(&stream, first, pin - 1, None, &mut insert)?;
            // Every row displaced during the scan already has its original
            // version recorded. Later writes cannot change this finite cut.
            let (_, end) = stream.bounds().map_err(storage)?;
            scan(
                &stream,
                pin + 1,
                end,
                Some(&format!("before.{pin}.*")),
                &mut insert,
            )?;
            if stream.last("pin").map_err(storage)?.map(|r| r.seq) != Some(pin)
                || self.read(&self.home, id)?.1.bucket != p.bucket
            {
                return Err(storage("KV snapshot expired or namespace replaced"));
            }
            Ok((writer.finish(now)?, (p.bucket, pin)))
        })();
        if let Err(e) = stream.purge_snapshot(pin) {
            tracing::warn!(%e, "Temporary KV snapshot records will expire");
        }
        result
    }
    pub fn import(&self, id: &StoreId, path: &Path) -> Result<Stats> {
        let reader = export::Reader::open(path)?;
        reader.check()?;
        let (seq, mut p) = self.read(&self.home, id)?;
        let previous = self.stream(&p.bucket);
        p.bucket = generate_token();
        let next = self.stream(&p.bucket);
        next.ensure().map_err(storage)?;
        let mut stats = Stats::default();
        for row in reader.entries()? {
            let (key, expires, json) = row?;
            let now = (self.clock)();
            if expires > 0 && expires <= now {
                continue;
            }
            next.append(
                &hash(&key),
                payload(&key, expires, &json),
                None,
                (expires > 0).then(|| expires - now),
            )
            .map_err(storage)?;
            stats.keys += 1;
            stats.bytes += weight(&key, json.len());
            stats.expires += u64::from(expires != 0);
        }
        self.catalog()
            .append(
                &address(&self.home, id),
                serde_json::to_vec(&p).map_err(storage)?,
                Some(seq),
                None,
            )
            .map_err(storage)?;
        if let Err(e) = previous.delete() {
            tracing::warn!(%e,"retired namespace cleanup failed");
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tako_broker::testing::Cluster;

    #[test]
    #[ignore = "requires nats-server in PATH"]
    fn backup_fences_writes_without_stopping_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let mut cluster = Cluster::new(dir.path(), 43, 1);
        cluster.start();
        let n = Network::new(cluster.connect(0), "host".into(), crate::system_clock());
        let id = StoreId::parse("test").unwrap();
        n.create(&id, "initial").unwrap();
        let key = hash("hot");
        let bucket = n.read("host", &id).unwrap().1.bucket;
        let s = n.stream(&bucket);
        write(&s, &key, payload("hot", 0, b"1"), None).unwrap();
        let pin = s.append("pin", vec![1], Some(0), Some(PIN_MS)).unwrap();
        write(&s, &key, payload("hot", 0, b"2"), None).unwrap();
        write(&s, &key, vec![], Some(1000)).unwrap();
        let before = s.last(&format!("before.{pin}.{key}")).unwrap().unwrap();
        assert_eq!(before.bytes, payload("hot", 0, b"1"));
        s.purge_snapshot(pin).unwrap();
        write(&s, &key, payload("hot", 0, b"3"), None).unwrap();
        for i in 0..120 {
            let k = format!("key{i}");
            write(&s, &hash(&k), payload(&k, 0, b"123"), None).unwrap();
        }
        let worker = std::thread::spawn(move || {
            while s.last("pin").unwrap().is_none() {
                std::thread::yield_now();
            }
            write(&s, &hash("key119"), payload("key119", 0, b"456"), None).unwrap();
            write(&s, &key, payload("hot", 0, b"4"), None).unwrap();
        });
        let dest = dir.path().join("snap");
        let (stats, rev) = n.snapshot(&id, Some(&dest)).unwrap();
        worker.join().unwrap();
        assert_eq!(stats.keys, 121);
        let entries = export::Reader::open(&dest)
            .unwrap()
            .entries()
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert!(entries.iter().any(|(k, _, v)| k == "hot" && v == b"3"));
        assert!(entries.iter().any(|(k, _, v)| k == "key119" && v == b"123"));
        n.mark(&id, rev);
        assert!(n.dirty(&id));
    }
}
