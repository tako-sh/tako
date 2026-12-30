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
            let data = zstd::bulk::decompress(&record.bytes, 128 * 1024 * 1024).map_err(invalid)?;
            let frame: Frame = serde_json::from_slice(&data).map_err(invalid)?;
            if frame.version != 0
                || record.seq < next
                || (!frame.full && record.seq != self.applied + 1)
            {
                return Err(invalid("journal sequence"));
            }
            let tx = self.db.transaction().map_err(sql)?;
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
            tx.commit().map_err(sql)?;
            self.applied = record.seq;
            next = record.seq + 1;
        }
        Ok(())
    }
}

fn collect(db: &Connection, query: &str, out: &mut Vec<Change>) -> Result<()> {
    let mut stmt = db.prepare(query).map_err(sql)?;
    let mut rows = stmt.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let data: Option<String> = row.get(2).map_err(sql)?;
        out.push(Change(
            row.get::<_, u32>(0).map_err(sql)? as usize,
            row.get(1).map_err(sql)?,
            data.as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(invalid)?,
        ));
    }
    Ok(())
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

fn encode(frame: &Frame) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(frame).map_err(invalid)?;
    if bytes.len() > 128 * 1024 * 1024 {
        return Err(invalid("transaction too large"));
    }
    zstd::bulk::compress(&bytes, 1).map_err(invalid)
}

fn checkpoint(db: &Connection, tables: &[Table]) -> Result<Vec<Vec<u8>>> {
    let mut frames = vec![];
    let mut frame = Frame {
        version: 0,
        full: true,
        changes: vec![],
    };
    let mut size = 0;
    for t in tables {
        let mut stmt = db.prepare(&t.dump).map_err(sql)?;
        let mut rows = stmt.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let record: String = row.get(2).map_err(sql)?;
            if size + record.len() > 4 * 1024 * 1024 && !frame.changes.is_empty() {
                frames.push(encode(&frame)?);
                frame.full = false;
                frame.changes.clear();
                size = 0;
            }
            size += record.len() + 48;
            frame.changes.push(Change(
                row.get::<_, u32>(0).map_err(sql)? as usize,
                row.get(1).map_err(sql)?,
                Some(serde_json::from_str(&record).map_err(invalid)?),
            ));
        }
    }
    frames.push(encode(&frame)?);
    Ok(frames)
}

impl Journal {
    pub(super) fn open(bus: &Bus, app: &str, create: bool) -> Result<Self> {
        let log = bus.workflows(&bus.project_scope(app).map_err(unavailable)?);
        if create {
            log.ensure().map_err(unavailable)?;
        }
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
            let mut changes = Vec::new();
            collect(
                &tx,
                "SELECT t,id,record FROM delta ORDER BY rowid",
                &mut changes,
            )?;
            if changes.is_empty() {
                return Ok(results);
            }
            // A full image may exceed a single NATS message. Its first
            // frame resets the index, subsequent frames append to it. The
            // entire batch shares one compare-and-set and one broker ack.
            let due = last.is_multiple_of(128)
                && (last.saturating_sub(first) >= 1023 || usage >= 256 << 20);
            let snapshot = if due {
                let frames = checkpoint(&tx, tables)?;
                match self.log.reserve_checkpoint(&frames) {
                    Ok(()) => Some(frames),
                    Err(error) => {
                        // No frames have been sent. Preserve room for small
                        // commits (including retention) and retry compaction
                        // at the next interval. Never retry an ambiguous ack.
                        tracing::warn!(%error, "Deferring workflow checkpoint");
                        None
                    }
                }
            } else {
                None
            };
            let full = snapshot.is_some();
            let frames = match snapshot {
                Some(frames) => frames,
                None => vec![encode(&Frame {
                    version: 0,
                    full: false,
                    changes,
                })?],
            };
            tx.execute("DELETE FROM delta", []).map_err(sql)?;
            let seq = match self.log.checkpoint(*applied, frames) {
                Ok(seq) => seq,
                Err(e) if tako_broker::stream::conflict(&e) => continue,
                // A missing ack may mean the commit succeeded. Never replay
                // the command here. The next call catches up from the broker.
                Err(e) => return Err(ClientError::Uncertain(e.to_string())),
            };
            tx.commit()
                .map_err(|_| ClientError::Uncertain("local index commit failed".into()))?;
            *applied = seq;
            if full && let Err(error) = self.log.compact(last + 1) {
                tracing::warn!(%error,"Workflow history compaction deferred");
            }
            return Ok(results);
        }
        Err(unavailable("concurrent workflow commits"))
    }
}
