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
    // While staging, cleanup points at the candidate. The same CAS that
    // installs it transfers cleanup responsibility to the displaced bucket.
    cleanup: Option<String>,
    imported: bool,
    fenced: bool,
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
const FENCE: &[u8] = b"closed";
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
                pin = match stream.last("pin").map_err(storage)? {
                    Some(row) if row.bytes == FENCE => return Err(StoreError::Closed),
                    Some(row) => row.seq,
                    None => 0,
                };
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
    fn pointer(&self, home: &str, id: &StoreId) -> Result<(u64, Pointer)> {
        let row = self
            .catalog()
            .last(&address(home, id))
            .map_err(storage)?
            .ok_or(StoreError::Closed)?;
        Ok((
            row.seq,
            serde_json::from_slice(&row.bytes).map_err(storage)?,
        ))
    }
    fn read(&self, home: &str, id: &StoreId) -> Result<(u64, Pointer)> {
        let row = self.pointer(home, id)?;
        if row.1.bucket.is_empty() {
            return Err(StoreError::Closed);
        }
        Ok(row)
    }
    fn publish(&self, id: &StoreId, seq: u64, p: &Pointer) -> Result<u64> {
        self.catalog()
            .append(
                &address(&self.home, id),
                serde_json::to_vec(p).map_err(storage)?,
                Some(seq),
                None,
            )
            .map_err(storage)
    }
    // Only the namespace authority may run lifecycle operations, serialized
    // with imports. Read committed state even after a lost publication ack.
    pub fn reconcile(&self, id: &StoreId) -> Result<()> {
        self.reconciled_pointer(id, None).map(|_| ())
    }
    fn reconciled_pointer(
        &self,
        id: &StoreId,
        generation: Option<&str>,
    ) -> Result<Option<(u64, Pointer)>> {
        let (mut seq, mut p) = match self.pointer(&self.home, id) {
            Ok(row) => row,
            Err(StoreError::Closed) => return Ok(None),
            Err(e) => return Err(e),
        };
        if generation.is_some_and(|expected| p.generation != expected) {
            return Err(storage("namespace generation changed"));
        }
        if let Some(bucket) = p.cleanup.clone() {
            if bucket == p.bucket {
                return Err(storage("refusing to delete live namespace"));
            }
            // Invalidate any outstanding candidate CAS before reclaiming it.
            seq = self.publish(id, seq, &p)?;
            self.stream(&bucket).delete().map_err(storage)?;
            p.cleanup = None;
            seq = self.publish(id, seq, &p)?;
        }
        Ok(Some((seq, p)))
    }
    pub fn primary(&self, id: &StoreId) -> Result<Option<String>> {
        let (_, p) = self.read(&self.home, id)?;
        Ok(p.imported.then_some(p.bucket))
    }
    pub fn create(&self, id: &StoreId, generation: &str) -> Result<()> {
        self.catalog().ensure().map_err(storage)?;
        self.reconcile(id)?;
        let seq = match self.pointer(&self.home, id) {
            Ok((seq, p)) if p.bucket.is_empty() => seq,
            Ok((_, p)) if p.generation == generation => return Ok(()),
            Ok(_) => return Err(storage("namespace already exists")),
            Err(StoreError::Closed) => 0,
            Err(e) => return Err(e),
        };
        let bucket = generate_token();
        let mut p = Pointer {
            generation: generation.into(),
            bucket: String::new(),
            cleanup: Some(bucket.clone()),
            imported: false,
            fenced: false,
        };
        let stage = self.publish(id, seq, &p)?;
        self.stream(&bucket).ensure().map_err(storage)?;
        p.bucket = bucket;
        p.cleanup = None;
        self.publish(id, stage, &p)?;
        Ok(())
    }
    pub fn fence(&self, home: &str, id: &StoreId, generation: &str) -> Result<()> {
        let (seq, mut p) = self.read(home, id)?;
        if p.generation != generation {
            return Err(storage("namespace generation changed"));
        }
        if p.fenced {
            return Ok(());
        }
        // Writers with a cached bucket also compare this subject on every
        // write. Never overwrite an export pin that may still be cleared.
        let stream = self.stream(&p.bucket);
        if let Err(e) = stream.append("pin", FENCE.to_vec(), Some(0), None)
            && !stream
                .last("pin")
                .map_err(storage)?
                .is_some_and(|r| r.bytes == FENCE)
        {
            return Err(storage(e));
        }
        p.fenced = true;
        self.catalog()
            .append(
                &address(home, id),
                serde_json::to_vec(&p).map_err(storage)?,
                Some(seq),
                None,
            )
            .map_err(storage)?;
        Ok(())
    }
    // A move can pass through several revoked destinations. Reclaim only
    // copies of this generation, and only from an active imported primary.
    pub fn retire_revoked(&self, id: &StoreId, generation: &str, revoked: &[String]) -> Result<()> {
        let (_, current) = self.read(&self.home, id)?;
        if current.generation != generation
            || current.fenced
            || !current.imported
            || revoked.contains(&self.home)
        {
            return Err(StoreError::Closed);
        }
        for home in revoked {
            match self.pointer(home, id) {
                Ok((_, p))
                    if p.generation == generation
                        && (!p.bucket.is_empty() || p.cleanup.is_some()) =>
                {
                    self.delete_orphan(home, id, generation)?;
                }
                Ok(_) | Err(StoreError::Closed) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn delete_orphan(&self, home: &str, id: &StoreId, generation: &str) -> Result<()> {
        if home == self.home {
            return Err(storage("cannot retire a local namespace as an orphan"));
        }
        // Reuse the ordinary two-phase deletion, including recovery of a
        // bucket whose deletion was interrupted after the pointer changed.
        Self::new(self.bus.clone(), home.to_owned(), self.clock.clone())
            .delete(id, Some(generation))
    }
    pub fn delete(&self, id: &StoreId, generation: Option<&str>) -> Result<()> {
        let Some((seq, mut p)) = self.reconciled_pointer(id, generation)? else {
            return Ok(());
        };
        if p.bucket.is_empty() {
            return Ok(());
        }
        p.cleanup = Some(std::mem::take(&mut p.bucket));
        self.publish(id, seq, &p)?;
        self.changed(id);
        self.reconciled_pointer(id, generation).map(|_| ())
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
        if p.fenced {
            return Err(StoreError::Closed);
        }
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
        self.reconcile(id)?;
        let result = self.install(id, path);
        if let Err(error) = self.reconcile(id) {
            tracing::warn!(%error,"KV cleanup will retry during housekeeping");
        }
        result
    }

    fn install(&self, id: &StoreId, path: &Path) -> Result<Stats> {
        let reader = export::Reader::open(path)?;
        reader.check()?;
        let (seq, mut p) = self.read(&self.home, id)?;
        if p.fenced {
            return Err(StoreError::Closed);
        }
        let bucket = generate_token();
        p.cleanup = Some(bucket.clone());
        let stage = self.publish(id, seq, &p)?;
        let next = self.stream(&bucket);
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
        p.cleanup = Some(std::mem::replace(&mut p.bucket, bucket));
        p.imported = true;
        self.publish(id, stage, &p)?;
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tako_broker::testing::Cluster;

    #[test]
    #[ignore = "requires nats-server in PATH"]
    fn network_namespace_retires_after_home_loss_before_reusing_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut cluster = Cluster::new(dir.path(), 48, 1);
        cluster.start();
        let old = Network::new(cluster.connect(0), "old".into(), crate::system_clock());
        let peer = Network::new(cluster.connect(0), "peer".into(), crate::system_clock());
        let id = StoreId::parse("sessions").unwrap();
        old.create(&id, "original").unwrap();
        old.grant("app/prod", &["sessions".into()].into(), "grant")
            .unwrap();
        let binding = Some(("old", "app/prod", "grant"));
        let put = || KvRequest::Put {
            key: "key".into(),
            json: "1".into(),
            ttl_ms: None,
        };
        let bucket = old.read("old", &id).unwrap().1.bucket;
        drop(old);
        assert!(peer.delete_orphan("old", &id, "wrong").is_err());
        peer.call(&id, binding, put()).unwrap();
        peer.delete_orphan("old", &id, "original").unwrap();
        peer.delete_orphan("old", &id, "original").unwrap();
        assert!(
            !peer
                .bus
                .stream_names()
                .unwrap()
                .contains(&peer.stream(&bucket).name().to_owned())
        );
        peer.create(&id, "replacement").unwrap();
        assert!(peer.call(&id, binding, put()).is_err());
        assert!(
            peer.call(&id, None, KvRequest::Get { key: "key".into() })
                .unwrap()
                .is_none()
        );
        peer.call(&id, None, put()).unwrap();
    }

    #[test]
    #[ignore = "requires nats-server in PATH"]
    fn revoked_move_copies_require_an_active_replacement_of_the_same_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut cluster = Cluster::new(dir.path(), 49, 1);
        cluster.start();
        let bus = cluster.connect(0);
        let home = |name: &str| Network::new(bus.clone(), name.into(), crate::system_clock());
        let id = StoreId::parse("sessions").unwrap();
        let current = home("current");
        for source in ["old", "redirect", "current"] {
            home(source).create(&id, "moved").unwrap();
        }
        home("other").create(&id, "different").unwrap();
        let revoked = ["old", "redirect", "other"].map(String::from);
        assert!(current.retire_revoked(&id, "moved", &revoked).is_err());
        let file = dir.path().join("snapshot");
        home("old").snapshot(&id, Some(&file)).unwrap();
        current.import(&id, &file).unwrap();
        // A prior cleanup may have crashed after its pointer CAS.
        let old = home("old");
        let (seq, mut p) = old.read("old", &id).unwrap();
        p.cleanup = Some(std::mem::take(&mut p.bucket));
        old.publish(&id, seq, &p).unwrap();
        current.retire_revoked(&id, "moved", &revoked).unwrap();
        assert!(old.pointer("old", &id).unwrap().1.cleanup.is_none());
        assert!(current.read("redirect", &id).is_err());
        assert!(current.read("other", &id).is_ok());
        current.fence("current", &id, "moved").unwrap();
        assert!(current.retire_revoked(&id, "moved", &revoked).is_err());
    }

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
        let (seq, mut p) = n.read("host", &id).unwrap();
        let candidate = generate_token();
        p.cleanup = Some(candidate.clone());
        n.publish(&id, seq, &p).unwrap();
        n.stream(&candidate).ensure().unwrap();
        let restarted = Network::new(n.bus.clone(), "host".into(), crate::system_clock());
        restarted.reconcile(&id).unwrap();
        assert!(n.bus.inspect(n.stream(&candidate).name()).is_err());
        assert_eq!(restarted.primary(&id).unwrap(), None);
        restarted.import(&id, &dest).unwrap();
        assert!(restarted.primary(&id).unwrap().is_some());
        assert!(n.bus.inspect(n.stream(&bucket).name()).is_err());
        n.mark(&id, rev);
        assert!(n.dirty(&id));
        let active = n.stream(&n.primary(&id).unwrap().unwrap());
        assert!(n.fence("host", &id, "wrong").is_err());
        n.fence("host", &id, "initial").unwrap();
        restarted.fence("host", &id, "initial").unwrap();
        assert!(matches!(
            write(&active, &hash("hot"), vec![], None),
            Err(StoreError::Closed)
        ));
        assert!(restarted.import(&id, &dest).is_err());
        assert!(
            restarted
                .call(&id, None, KvRequest::Get { key: "hot".into() })
                .is_err()
        );
    }
}
