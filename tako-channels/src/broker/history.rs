//! One file-backed JetStream stream per project/environment, one hashed subject
//! per parameterized room. Each publish commits its lifecycle, replay floor and
//! event together. No separate KV index can get ahead of an acknowledged event.
use super::*;
use crate::{CLOSE_MESSAGE_TYPE, MAX_STREAMS, store::IDLE_STREAM_GRACE_MS};
use sha2::{Digest, Sha256};
use tako_broker::stream::{Record, Stream};

#[derive(Serialize, Deserialize)]
struct Entry {
    epoch: [u8; 16],
    // Recovery changes the public cursor scope without rewriting the
    // historical predecessor chain or any stored events.
    #[serde(skip)]
    recovery: Option<[u8; 16]>,
    at: i64,
    lifecycle: ChannelLifecycle,
    // A sync can extend activity without allocating a user-visible position.
    head: u64,
    // On disk, head is the last event immediately preceding this record.
    // Preserve it during decoding to detect holes after concurrent trims.
    #[serde(skip)]
    predecessor: u64,
    floor: u64,
    event: Option<ChannelPublishPayload>,
}
impl Entry {
    fn decode(record: Record) -> Result<Self> {
        let mut entry: Entry = serde_json::from_slice(&record.bytes).map_err(invalid)?;
        entry.predecessor = entry.head;
        if entry.event.is_some() {
            entry.head = record.seq;
        }
        if entry.floor > entry.head || entry.head > record.seq || record.seq > i64::MAX as u64 {
            return Err(invalid("bounds"));
        }
        Ok(entry)
    }
    fn empty(at: i64) -> Result<Self> {
        let mut epoch = [0; 16];
        getrandom::fill(&mut epoch).map_err(invalid)?;
        Ok(Self {
            epoch,
            recovery: None,
            at,
            lifecycle: ChannelLifecycle::default(),
            head: 0,
            predecessor: 0,
            floor: 0,
            event: None,
        })
    }
    fn closed(&self) -> bool {
        self.event
            .as_ref()
            .is_some_and(|event| event.r#type == CLOSE_MESSAGE_TYPE)
    }
    fn cursor_epoch(&self) -> [u8; 16] {
        let Some(recovery) = self.recovery else {
            return self.epoch;
        };
        let hash = Sha256::new()
            .chain_update(self.epoch)
            .chain_update(recovery)
            .finalize();
        hash[..16].try_into().unwrap()
    }
    fn message(&self, channel: &str) -> Result<ChannelMessage> {
        let payload = self.event.as_ref().ok_or_else(|| invalid("message"))?;
        Ok(ChannelMessage {
            id: ReplayCursor::scoped(self.cursor_epoch(), channel, self.head as i64).to_string(),
            event_id: None,
            channel: channel.into(),
            r#type: payload.r#type.clone(),
            data: payload.data.clone(),
        })
    }
    fn cursor(&self, channel: &str, requested: Option<ReplayCursor>) -> Result<ReplayCursor> {
        let head = ReplayCursor::scoped(self.cursor_epoch(), channel, self.head as i64);
        if let Some(cursor) = requested {
            if head.scope != cursor.scope
                || !(self.floor as i64..=self.head as i64).contains(&cursor.position)
            {
                return Err(ChannelError::StaleCursor);
            }
            Ok(cursor)
        } else {
            Ok(head)
        }
    }
    // Use the leader's timestamp for both expiry and activity. Expired
    // positions stay below the floor when a later deployment extends a window.
    fn advance(&mut self, stream: &Stream, key: &str, now: i64) -> Result<()> {
        let ttl = self.lifecycle.inactivity_ttl_ms;
        if ttl > 0 && self.at.saturating_add_unsigned(ttl) < now {
            self.floor = self.head;
            return Ok(());
        }
        let window = self.lifecycle.replay_window_ms;
        let mut pos = self.floor;
        while pos < self.head {
            let Some(record) = stream.next_for(key, pos + 1).map_err(unavailable)? else {
                return Err(ChannelError::StaleCursor);
            };
            if record.seq <= pos {
                return Err(invalid("sequence"));
            }
            pos = record.seq;
            let row = Entry::decode(record)?;
            if row.epoch != self.epoch || row.head > self.head {
                return Err(ChannelError::StaleCursor);
            }
            // The first retained record remembers the last purged position,
            // even when cleanup raced a reader or the retention window grew.
            self.floor = self.floor.max(row.predecessor);
            if row.event.is_some() {
                if window == 0 || row.at.saturating_add_unsigned(window) >= now {
                    break;
                }
                self.floor = pos;
            }
        }
        Ok(())
    }
    fn page(
        &self,
        stream: &Stream,
        key: &str,
        channel: &str,
        after: Option<ReplayCursor>,
        limit: u32,
    ) -> Result<(Vec<ChannelMessage>, bool)> {
        let mut pos = if after.is_some() {
            self.cursor(channel, after)?.position as u64
        } else {
            self.floor
        };
        let mut previous = pos;
        let mut out = Vec::new();
        let mut budget = MAX_FRAME / 2;
        while pos < self.head && out.len() < (limit as usize).min(256) {
            let Some(row) = stream.next_for(key, pos + 1).map_err(unavailable)? else {
                return Err(ChannelError::StaleCursor);
            };
            if row.seq <= pos || row.seq > self.head {
                return Err(ChannelError::StaleCursor);
            }
            let size = row.bytes.len() + channel.len() + 256;
            if size > budget && !out.is_empty() {
                break;
            }
            pos = row.seq;
            let mut entry = Entry::decode(row)?;
            entry.recovery = self.recovery;
            if entry.epoch != self.epoch || entry.predecessor != previous {
                return Err(ChannelError::StaleCursor);
            }
            if entry.event.is_some() {
                previous = entry.head;
                budget = budget.saturating_sub(size);
                out.push(entry.message(channel)?)
            }
        }
        Ok((out, pos < self.head))
    }
}
fn subject(channel: &str) -> String {
    hex::encode(Sha256::digest(channel.as_bytes()))
}

fn prune(stream: &Stream, now: i64, offset: usize) -> Result<usize> {
    let keys = stream.room_keys(offset).map_err(unavailable)?;
    let mut count = 0;
    for key in keys.iter().take(64) {
        count += 1;
        let Some(last) = stream.last(key).map_err(unavailable)? else {
            continue;
        };
        let seq = last.seq;
        let mut state = Entry::decode(last)?;
        state.advance(stream, key, now)?;
        let idle = state
            .at
            .saturating_add_unsigned(state.lifecycle.max_connection_lifetime_ms)
            .saturating_add(IDLE_STREAM_GRACE_MS)
            < now;
        // Never purge the record carrying the current replay floor until the
        // entire room expires. A recreated room always gets a fresh epoch.
        let before = if state.floor == state.head && idle {
            seq + 1
        } else if state.floor == state.head {
            seq
        } else {
            state.floor + 1
        };
        if before > 1 {
            stream.trim_room(key, before).map_err(unavailable)?
        }
    }
    Ok(if count == 0 { 0 } else { offset + count })
}

pub(super) fn execute(bus: &Bus, req: Request) -> Result<serde_json::Value> {
    // A proxy may still be polling or pruning as the agent deletes the
    // project. Background work must never reopen a retired generation.
    let background = matches!(&req.op, Operation::Prune(_) | Operation::Heads(..));
    let absent = || match &req.op {
        Operation::Prune(_) => Ok(serde_json::json!(0)),
        Operation::Heads(..) => Ok(serde_json::json!([[], 0])),
        _ => Err(unavailable("stream removed")),
    };
    let scope = if background {
        let Some(scope) = bus.registered_scope(&req.app).map_err(unavailable)? else {
            return absent();
        };
        scope
    } else {
        bus.project_scope(&req.app).map_err(unavailable)?
    };
    let stream = bus.channels(&scope);
    for attempt in 0..16 {
        let Some(info) = stream
            .info(!background && attempt == 0)
            .map_err(unavailable)?
        else {
            return absent();
        };
        let last = info["state"]["last_seq"]
            .as_u64()
            .ok_or_else(|| invalid("sequence"))?;
        let stamp = info["ts"].as_str().ok_or_else(|| invalid("clock"))?;
        let now = chrono::DateTime::parse_from_rfc3339(stamp)
            .map_err(invalid)?
            .timestamp_millis();
        let channel = match &req.op {
            Operation::Prune(offset) => {
                return serde_json::to_value(prune(&stream, now, *offset)?).map_err(invalid);
            }
            Operation::Heads(channels, since) => {
                let mut heads = Heads::new();
                if *since != Some(last) {
                    for channel in channels {
                        if let Some(record) = stream.last(&subject(channel)).map_err(unavailable)? {
                            heads.push((channel.clone(), Entry::decode(record)?.head as i64));
                        }
                    }
                }
                return serde_json::to_value((heads, last)).map_err(invalid);
            }
            Operation::Sync(c, _)
            | Operation::Publish(c, _, _)
            | Operation::Read(c, _, _)
            | Operation::CloseMarker(c)
            | Operation::Cursor(c, _) => c,
        };
        let key = subject(channel);
        let existing = stream.last(&key).map_err(unavailable)?;
        let previous = existing.as_ref().map_or(0, |row| row.seq);
        if previous > last {
            continue;
        }
        let mut state = match existing {
            Some(row) => Entry::decode(row)?,
            None => {
                match &req.op {
                    Operation::Cursor(_, Some(_)) | Operation::Read(_, Some(_), _) => {
                        return Err(ChannelError::StaleCursor);
                    }
                    Operation::Read(..) => return Ok(serde_json::json!([[], false])),
                    Operation::CloseMarker(_) => return Ok(serde_json::Value::Null),
                    _ => {}
                }
                if info["state"]["num_subjects"].as_i64().unwrap_or(0) >= MAX_STREAMS {
                    return Err(ChannelError::StreamLimit);
                }
                Entry::empty(now)?
            }
        };
        if let Some(recovery) = info["config"]["metadata"]["tako_recovery_id"].as_str() {
            let mut bytes = [0; 16];
            hex::decode_to_slice(recovery, &mut bytes).map_err(invalid)?;
            state.recovery = Some(bytes);
        }
        state.advance(&stream, &key, now)?;
        let (payload, settings) = match &req.op {
            Operation::Read(_, after, limit) => {
                return serde_json::to_value(state.page(&stream, &key, channel, *after, *limit)?)
                    .map_err(invalid);
            }
            Operation::Cursor(_, requested) if previous > 0 => {
                return serde_json::to_value(state.cursor(channel, *requested)?).map_err(invalid);
            }
            Operation::Cursor(..) => (None, None),
            Operation::CloseMarker(_) => {
                return if state.closed() && state.head > state.floor {
                    serde_json::to_value(state.message(channel)?).map_err(invalid)
                } else {
                    Ok(serde_json::Value::Null)
                };
            }
            Operation::Publish(_, payload, life) => {
                if state.closed() {
                    if payload.r#type != CLOSE_MESSAGE_TYPE {
                        return Err(ChannelError::StreamClosed);
                    }
                    return serde_json::to_value((state.message(channel)?, false)).map_err(invalid);
                }
                (Some(payload.clone()), life.as_ref())
            }
            Operation::Sync(_, life) => {
                if state.closed()
                    || (previous != 0
                        && state.lifecycle == *life
                        && state.at.saturating_add(1000) > now
                        && life.inactivity_ttl_ms == 0)
                {
                    return Ok(serde_json::Value::Null);
                }
                (None, Some(life))
            }
            _ => unreachable!(),
        };
        if let Some(life) = settings {
            if life.ephemeral {
                return Err(ChannelError::BadRequest(
                    "ephemeral events have no replay".into(),
                ));
            }
            let max_lifetime = if previous == 0 {
                0
            } else {
                state.lifecycle.max_connection_lifetime_ms
            };
            state.lifecycle = life.clone();
            state.lifecycle.max_connection_lifetime_ms =
                max_lifetime.max(life.max_connection_lifetime_ms);
        }
        state.at = state.at.max(now);
        state.event = payload;
        let bytes = serde_json::to_vec(&state).map_err(invalid)?;
        // Reject a stale lifecycle or close decision. Only a definitive CAS
        // conflict can retry. A lost acknowledgement may already have committed.
        let seq = match stream.append(&key, bytes, Some(last), None) {
            Ok(seq) => seq,
            Err(e) if tako_broker::stream::conflict(&e) => continue,
            Err(e) => return Err(unavailable(e)),
        };
        if previous > 0
            && state.floor == state.head
            && let Err(error) = stream.trim_room(&key, previous + 1)
        {
            tracing::warn!(%error, "channel prefix cleanup deferred");
        }
        return if state.event.is_some() {
            state.head = seq;
            serde_json::to_value((state.message(channel)?, true)).map_err(invalid)
        } else if matches!(req.op, Operation::Cursor(..)) {
            serde_json::to_value(state.cursor(channel, None)?).map_err(invalid)
        } else {
            Ok(serde_json::Value::Null)
        };
    }
    Err(unavailable("concurrent publishes"))
}

pub(super) fn dispatch(bus: &Bus, req: Request) -> Vec<u8> {
    reply(execute(bus, req))
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires nats-server"]
fn prune_removes_only_the_expired_prefix() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = tako_broker::testing::Cluster::new(root.path(), 13, 1);
    cluster.start();
    let stream = cluster.connect(0).channels("shop/production");
    stream.ensure().unwrap();
    let key = subject("retention");
    let mut entry = Entry::empty(1_000).unwrap();
    entry.lifecycle.replay_window_ms = 3_000;
    entry.event = Some(ChannelPublishPayload {
        r#type: "message".into(),
        data: serde_json::json!({}),
    });
    let append = |entry: &Entry| {
        stream
            .append(
                &key,
                serde_json::to_vec(entry).unwrap(),
                Some(entry.head),
                None,
            )
            .unwrap()
    };
    let first = append(&entry);
    entry.head = first;
    entry.at = 2_000;
    let second = append(&entry);

    // Use the same clock input as the broker, including the inclusive boundary.
    let oldest = || stream.next_for(&key, 1).unwrap().unwrap().seq;
    prune(&stream, 4_000, 0).unwrap();
    assert_eq!(oldest(), first);
    prune(&stream, 4_001, 0).unwrap();
    assert_eq!(oldest(), second);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires nats-server"]
fn polling_and_pruning_never_recreate_retired_streams() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = tako_broker::testing::Cluster::new(root.path(), 14, 1);
    cluster.start();
    let bus = cluster.connect(0);
    let app = "shop/production";
    let stream = bus.channels(app);
    let client = Client::new(Endpoint::Direct(bus), app.into());
    let _ = client.replay_cursor("orders", None).unwrap();
    let keys = ["orders".to_string()];
    client.latest_ids(&keys).unwrap();
    stream.delete().unwrap();
    client.prune().unwrap();
    assert_eq!(client.latest_ids(&keys).unwrap(), (Vec::new(), true));
    assert!(stream.info(false).unwrap().is_none());
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires nats-server"]
fn full_stream_after_restart_prunes_even_if_first_publish_fails() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = tako_broker::testing::Cluster::new(root.path(), 87, 1);
    cluster.start();
    let bus = cluster.connect(0);
    let app = "shop/production";
    let stream = bus.channels(app);
    stream.ensure().unwrap();
    let key = subject("retention");
    let mut entry = Entry::empty(1_000).unwrap();
    entry.lifecycle.inactivity_ttl_ms = 1;
    // Leave room for record headers, but not for another event.
    let payload = ChannelPublishPayload {
        r#type: "message".into(),
        data: serde_json::json!("x".repeat(tako_broker::stream::REPLAY_LIMIT as usize / 41 + 2048)),
    };
    entry.event = Some(payload.clone());
    let bytes = serde_json::to_vec(&entry).unwrap();
    for _ in 0..40 {
        stream.append(&key, bytes.clone(), None, None).unwrap();
    }
    let client = Client::new(Endpoint::Direct(bus), app.into());
    assert!(client.publish("new", &payload, None).is_err());
    client.prune().unwrap();
    assert!(stream.last(&key).unwrap().is_none());
    client.publish("new", &payload, None).unwrap();
}

#[test]
fn restore_rejects_old_cursors_even_at_an_identical_sequence() {
    let mut entry = Entry::empty(0).unwrap();
    entry.head = 42;
    let original = entry.cursor("room", None).unwrap();
    let stored = serde_json::to_vec(&entry).unwrap();
    entry.recovery = Some([9; 16]);
    assert!(matches!(
        entry.cursor("room", Some(original)),
        Err(ChannelError::StaleCursor)
    ));
    let current = entry.cursor("room", None).unwrap();
    assert!(entry.cursor("room", Some(current)).is_ok());
    assert_eq!(stored, serde_json::to_vec(&entry).unwrap());
}
