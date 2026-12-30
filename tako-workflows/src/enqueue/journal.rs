//! A JetStream log per deployment identity. SQLite is a disposable query
//! index. Transactions publish the resulting rows, never a SQL string or a
//! command whose replay could read the clock or choose a different claim.
//! The stream's expected sequence serializes workers on different servers.
use super::hosted::schema_statements;
use parking_lot::Mutex;
use rusqlite::{
    Connection, params_from_iter,
    types::{Value as Sql, ValueRef},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tako_broker::{Bus, stream::Stream};
use tako_db::client::{Client, ClientError, Rows, Statement};
type Result<T> = std::result::Result<T, ClientError>;
fn unavailable(e: impl std::fmt::Display) -> ClientError {
    ClientError::Unavailable(format!("workflow journal: {e}"))
}
fn invalid(_: impl std::fmt::Display) -> ClientError {
    ClientError::Invalid("invalid workflow journal".into())
}
fn sql(e: rusqlite::Error) -> ClientError {
    ClientError::Statement {
        code: format!("WORKFLOW_{:?}", e.sqlite_error_code()),
    }
}

pub(super) enum Backend {
    Database(Client),
    Journal(Journal),
}
impl Backend {
    pub(super) fn batch(&self, statements: &[Statement]) -> Result<Vec<Rows>> {
        match self {
            Self::Database(client) => client.batch(statements),
            Self::Journal(j) => j.batch(statements),
        }
    }
    pub(super) fn read_batch(&self, statements: &[Statement]) -> Result<Vec<Rows>> {
        match self {
            Self::Database(client) => client.read_batch(statements),
            Self::Journal(j) => j.batch(statements),
        }
    }
}

pub(super) struct Journal {
    log: Stream,
    index: Mutex<Index>,
}
struct Index {
    db: Connection,
    applied: u64,
    tables: Vec<Table>,
}
struct Table {
    name: String,
    dump: String,
    insert: String,
}
/// A null row is a deletion. The rowid fixes queue order for equal deadlines.
#[derive(Serialize, Deserialize)]
struct Change(usize, i64, Option<Vec<Value>>);
#[derive(Serialize, Deserialize)]
struct Frame {
    version: u8,
    full: bool,
    changes: Vec<Change>,
}

fn arg(v: &Value) -> Result<Sql> {
    Ok(match v {
        Value::String(s) => Sql::Text(s.clone()),
        Value::Number(n) => Sql::Integer(n.as_i64().ok_or_else(|| invalid("integer range"))?),
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Null => Sql::Null,
        _ => return Err(invalid("non-scalar argument")),
    })
}

impl Index {
    fn new() -> Result<Self> {
        let db = Connection::open_in_memory().map_err(sql)?;
        for ddl in schema_statements() {
            db.execute_batch(&ddl).map_err(sql)?;
        }
        db.execute_batch("CREATE TEMP TABLE delta(t INTEGER,id INTEGER,record TEXT)")
            .map_err(sql)?;
        let names=db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name GLOB 'tako_workflow_*' ORDER BY name")
            .map_err(sql)?.query_map([],|r|r.get::<_,String>(0)).map_err(sql)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql)?;
        let mut tables = Vec::new();
        for (i, name) in names.into_iter().enumerate() {
            let cols = db
                .prepare(&format!("PRAGMA table_info({name})"))
                .map_err(sql)?
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(sql)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(sql)?;
            let values = cols
                .iter()
                .map(|c| format!("NEW.{c}"))
                .collect::<Vec<_>>()
                .join(",");
            for event in ["INSERT", "UPDATE"] {
                db.execute_batch(&format!(
                    "CREATE TEMP TRIGGER capture_{i}_{event} AFTER {event} ON {name}
                    BEGIN INSERT INTO delta VALUES ({i}, NEW.rowid, json_array({values})); END;"
                ))
                .map_err(sql)?;
            }
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER capture_{i}_delete AFTER DELETE ON {name}
                BEGIN INSERT INTO delta VALUES ({i}, OLD.rowid, NULL); END;"
            ))
            .map_err(sql)?;
            tables.push(Table {
                dump: format!(
                    "SELECT {i},rowid,json_array({}) FROM {name} ORDER BY rowid",
                    cols.join(",")
                ),
                insert: format!(
                    "INSERT OR REPLACE INTO {name}(rowid,{}) VALUES (?{})",
                    cols.join(","),
                    ",?".repeat(cols.len())
                ),
                name,
            });
        }
        Ok(Self {
            db,
            applied: 0,
            tables,
        })
    }

    fn refresh(&mut self, log: &Stream, first: u64, last: u64) -> Result<()> {
        if self.applied > last {
            return Err(unavailable("journal moved backwards"));
        }
        if last == self.applied {
            return Ok(());
        }
        let mut next = (self.applied + 1).max(first);
        while next <= last {
            let record = log
                .next(next)
                .map_err(unavailable)?
                .ok_or_else(|| unavailable("missing commit"))?;
            if record.seq > last {
                return Err(unavailable("journal compacted during refresh"));
            }
            if record.seq < next {
                return Err(invalid("journal sequence"));
            }
            self.apply(record.seq, &record.bytes)?;
            next = record.seq + 1;
        }
        Ok(())
    }

    fn apply(&mut self, seq: u64, mut bytes: &[u8]) -> Result<()> {
        let tx = self.db.transaction().map_err(sql)?;
        let mut first = true;
        loop {
            let len = zstd::zstd_safe::find_frame_compressed_size(bytes).map_err(invalid)?;
            let (block, tail) = bytes.split_at(len);
            let size = zstd::zstd_safe::get_frame_content_size(block)
                .map_err(invalid)?
                .filter(|&n| n <= MAX_FRAME_BYTES as u64)
                .ok_or_else(|| invalid("frame size"))?;
            let data = zstd::bulk::decompress(block, size as usize).map_err(invalid)?;
            let frame: Frame = serde_json::from_slice(&data).map_err(invalid)?;
            if frame.version != 0
                || (frame.full && !first)
                || (first && !frame.full && seq != self.applied + 1)
            {
                return Err(invalid("journal sequence"));
            }
            if frame.full {
                for t in &self.tables {
                    tx.execute(&format!("DELETE FROM {}", t.name), [])
                        .map_err(sql)?;
                }
            }
            for Change(i, rowid, values) in frame.changes {
                let t = self.tables.get(i).ok_or_else(|| invalid("table"))?;
                match values {
                    Some(v) => {
                        let mut args = vec![Sql::Integer(rowid)];
                        for x in v {
                            args.push(arg(&x)?);
                        }
                        tx.prepare_cached(&t.insert)
                            .map_err(sql)?
                            .execute(params_from_iter(args))
                            .map_err(sql)?;
                    }
                    None => {
                        tx.execute(&format!("DELETE FROM {} WHERE rowid=?1", t.name), [rowid])
                            .map_err(sql)?;
                    }
                }
            }
            tx.execute("DELETE FROM delta", []).map_err(sql)?;
            if tail.is_empty() {
                break;
            }
            bytes = tail;
            first = false;
        }
        tx.commit().map_err(sql)?;
        self.applied = seq;
        Ok(())
    }
}

fn run(db: &Connection, s: &Statement, now: i64) -> Result<Rows> {
    let mut params = s.args.iter().map(arg).collect::<Result<Vec<_>>>()?;
    // All executors evaluate lease deadlines against the same stream leader's
    // clock. Bind it as an argument so the cached statement can be reused.
    let query;
    let text = if s.sql.contains(super::hosted::DB_NOW_MS) {
        params.push(Sql::Integer(now));
        query = s
            .sql
            .replace(super::hosted::DB_NOW_MS, &format!("?{}", params.len()));
        &query
    } else {
        &s.sql
    };
    let mut stmt = db.prepare_cached(text).map_err(sql)?;
    let columns = stmt.column_count();
    let mut rows = stmt.query(params_from_iter(params)).map_err(sql)?;
    let mut results = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let mut result = Vec::with_capacity(columns);
        for index in 0..columns {
            result.push(match row.get_ref(index).map_err(sql)? {
                ValueRef::Integer(n) => n.into(),
                ValueRef::Text(t) => std::str::from_utf8(t).map_err(invalid)?.into(),
                ValueRef::Null => Value::Null,
                _ => return Err(invalid("unexpected result type")),
            });
        }
        results.push(result);
    }
    Ok(results)
}

const MAX_FRAME_BYTES: usize = 128 << 20;
const MESSAGE_BYTES: usize = 4 << 20;

// JetStream counts messages, not raw rows. Concatenate independent zstd
// frames so the 1 GiB checkpoint budget fits in the 1,000-message batch
// even for highly compressible data. Replay decodes one frame at a time.
fn pack(messages: &mut Vec<Vec<u8>>, frame: &Frame) -> Result<()> {
    let bytes = serde_json::to_vec(frame).map_err(invalid)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(invalid("transaction too large"));
    }
    let block = zstd::bulk::compress(&bytes, 1).map_err(invalid)?;
    if let Some(last) = messages.last_mut()
        && last.len() + block.len() <= MESSAGE_BYTES
    {
        last.extend_from_slice(&block);
    } else {
        messages.push(block);
    }
    Ok(())
}

// Limit memory and wire size for both checkpoint images and bulk updates.
// Only the first frame of a full image is allowed to reset the index.
fn frames<'a>(
    db: &Connection,
    queries: impl IntoIterator<Item = &'a str>,
    full: bool,
) -> Result<Vec<Vec<u8>>> {
    let mut frames = vec![];
    let mut frame = Frame {
        version: 0,
        full,
        changes: vec![],
    };
    let mut size = 0;
    for query in queries {
        let mut stmt = db.prepare(query).map_err(sql)?;
        let mut rows = stmt.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let record: Option<String> = row.get(2).map_err(sql)?;
            let len = record.as_ref().map_or(0, String::len) + 48;
            if size + len > 4 * 1024 * 1024 && !frame.changes.is_empty() {
                pack(&mut frames, &frame)?;
                frame.full = false;
                frame.changes.clear();
                size = 0;
            }
            size += len;
            frame.changes.push(Change(
                row.get::<_, u32>(0).map_err(sql)? as usize,
                row.get(1).map_err(sql)?,
                record
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(invalid)?,
            ));
        }
    }
    pack(&mut frames, &frame)?;
    Ok(frames)
}

impl Journal {
    pub(super) fn open(bus: &Bus, app: &str, create: bool) -> Result<Self> {
        let log = if create {
            let log = bus.workflows(&bus.project_scope(app).map_err(unavailable)?);
            log.ensure().map_err(unavailable)?;
            log
        } else {
            let scope = bus
                .history_scope(app)
                .map_err(unavailable)?
                .ok_or_else(|| unavailable("project has no registered history"))?;
            bus.workflows(&scope)
        };
        let mut index = Index::new()?;
        let (first, last) = log.bounds().map_err(unavailable)?;
        index.refresh(&log, first, last)?;
        Ok(Self {
            log,
            index: Mutex::new(index),
        })
    }

    fn batch(&self, statements: &[Statement]) -> Result<Vec<Rows>> {
        let mut index = self.index.lock();
        for _ in 0..16 {
            let (first, last, stamp, usage) = self.log.bounds_with_usage().map_err(unavailable)?;
            let now = chrono::DateTime::parse_from_rfc3339(&stamp)
                .map_err(invalid)?
                .timestamp_millis();
            index.refresh(&self.log, first, last)?;
            let Index {
                db,
                tables,
                applied,
            } = &mut *index;
            let tx = db.transaction().map_err(sql)?;
            let results = statements
                .iter()
                .map(|s| run(&tx, s, now))
                .collect::<Result<Vec<_>>>()?;
            if !tx
                .query_row("SELECT EXISTS(SELECT 1 FROM delta)", [], |r| {
                    r.get::<_, bool>(0)
                })
                .map_err(sql)?
            {
                return Ok(results);
            }
            // Bound replay time and keep enough reserved space for a new
            // checkpoint. At capacity, pruning can still replace the entire
            // log with a smaller image even when no more deltas would fit.
            let due = last.is_multiple_of(128)
                && (last.saturating_sub(first) >= 1023 || usage.bytes >= 256 << 20);
            let delta = if due {
                None
            } else {
                let parts = frames(&tx, ["SELECT t,id,record FROM delta ORDER BY rowid"], false)?;
                usage.fits_delta(&parts).then_some(parts)
            };
            let full = delta.is_none();
            let frames = match delta {
                Some(parts) => parts,
                None => {
                    let parts = frames(&tx, tables.iter().map(|t| t.dump.as_str()), true)?;
                    self.log.reserve_checkpoint(&parts).map_err(unavailable)?;
                    parts
                }
            };
            tx.execute("DELETE FROM delta", []).map_err(sql)?;
            let seq = match self.log.checkpoint(*applied, frames, full) {
                Ok(seq) => seq,
                Err(e) if tako_broker::stream::conflict(&e) => continue,
                // A missing ack may mean the commit succeeded. Never replay
                // the command here. The next call catches up from the broker.
                Err(e) => return Err(ClientError::Uncertain(e.to_string())),
            };
            tx.commit()
                .map_err(|_| ClientError::Uncertain("local index commit failed".into()))?;
            *applied = seq;
            return Ok(results);
        }
        Err(unavailable("concurrent workflow commits"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires nats-server"]
    fn operator_open_never_creates_or_revives_a_workflow_stream() {
        let root = tempfile::tempdir().unwrap();
        let mut cluster = tako_broker::testing::Cluster::new(root.path(), 92, 1);
        cluster.start();
        let owner = cluster.connect(0);
        let observer = cluster.connect(0);
        let app = "shop/production";
        let log = owner.workflows(app);
        assert!(Journal::open(&observer, app, false).is_err());
        assert!(log.info(false).unwrap().is_none());
        Journal::open(&owner, app, true).unwrap();
        Journal::open(&observer, app, false).unwrap();
        log.delete().unwrap();
        assert!(Journal::open(&observer, app, false).is_err());
        assert!(log.info(false).unwrap().is_none());
    }

    #[test]
    fn compact_checkpoint_replays_over_a_thousand_frames_as_one_commit() {
        let mut index = Index::new().unwrap();
        let table = index
            .tables
            .iter()
            .position(|t| t.name == "tako_workflow_meta")
            .unwrap();
        let mut messages = vec![];
        for id in 1..=1001_i64 {
            let frame = Frame {
                version: 0,
                full: id == 1,
                changes: vec![Change(
                    table,
                    id,
                    Some(vec![id.to_string().into(), id.into()]),
                )],
            };
            pack(&mut messages, &frame).unwrap();
        }
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        let count = |index: &Index| {
            index
                .db
                .query_row("SELECT count(*) FROM tako_workflow_meta", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        // A truncated final frame must not advance the cursor or expose a
        // partially applied image.
        let initial = count(&index);
        assert!(index.apply(51, &message[..message.len() - 1]).is_err());
        assert_eq!(index.applied, 0);
        assert_eq!(count(&index), initial);
        index.apply(51, message).unwrap();
        assert_eq!(index.applied, 51);
        assert_eq!(count(&index), 1001);
    }
}
