use super::{CorrosionStore, parse_query, parse_transaction, record_key, record_payload};
use crate::api::{RuntimeError, RuntimeResult};
use crate::shared::{MAX_SHARED_RECORD_BYTES, SharedRecord, SharedSnapshot, SharedStore};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

type RowKey = (String, String, String);

impl SharedStore for CorrosionStore {
    fn shared_snapshot(&mut self) -> RuntimeResult<SharedSnapshot> {
        let (snapshot, observed) = self.load_shared()?;
        self.replace_shared(&snapshot, &observed)?;
        Ok(snapshot)
    }

    fn append_record(&mut self, record: &SharedRecord) -> RuntimeResult<()> {
        let (mut snapshot, observed) = self.load_shared()?;
        let mut addition = SharedSnapshot::empty(self.network.id.clone());
        addition.records.push(record.clone());
        snapshot.merge(&addition)?;
        self.replace_shared(&snapshot, &observed)?;
        Ok(())
    }
}

impl CorrosionStore {
    fn load_shared(&self) -> RuntimeResult<(SharedSnapshot, Vec<RowKey>)> {
        let mut snapshot = SharedSnapshot::empty(self.network.id.clone());
        let mut observed = Vec::new();
        let kind = "secret";
        let high = parse_query(&self.post("/v1/queries", &json!([
            "SELECT kind, record_id, digest, payload FROM tako_shared_records WHERE kind=? ORDER BY record_id DESC, digest DESC LIMIT 1", [kind]
        ]))?)?;
        let Some(high) = high.first() else {
            return Ok((snapshot, observed));
        };
        let upper = record_key(high)?;
        let mut cursor = (String::new(), String::new(), String::new());
        loop {
            let page = parse_query(&self.post("/v1/queries", &json!([
                "SELECT kind, record_id, digest, payload FROM tako_shared_records WHERE kind=? AND (record_id, digest) > (?, ?) AND (record_id, digest) <= (?, ?) ORDER BY record_id, digest LIMIT 32",
                [kind, cursor.1, cursor.2, upper.1, upper.2]
            ]))?)?;
            if page.is_empty() {
                break;
            }
            if page.len() > 32 {
                return Err(RuntimeError::Corrosion("shared state page size"));
            }
            let mut values = SharedSnapshot::empty(self.network.id.clone());
            for row in page {
                let key = record_key(&row)?;
                if key.0 != kind || key <= cursor || key > upper {
                    return Err(RuntimeError::Corrosion("shared state page order"));
                }
                cursor = key.clone();
                let payload = record_payload(&row)?;
                if payload.len() > MAX_SHARED_RECORD_BYTES {
                    return Err(RuntimeError::Capacity("shared record"));
                }
                let record: SharedRecord = serde_json::from_str(payload)?;
                if record.id.to_string() != key.1 {
                    return Err(RuntimeError::Corrosion("record operation ID"));
                }
                values.records.push(record);
                observed.push(key);
            }
            snapshot.merge(&values)?;
        }
        snapshot.validate()?;
        Ok((snapshot, observed))
    }

    fn replace_shared(&self, snapshot: &SharedSnapshot, observed: &[RowKey]) -> RuntimeResult<()> {
        snapshot.validate()?;
        let seen: BTreeSet<_> = observed.iter().collect();
        let mut keep = BTreeSet::new();
        let mut statements = Vec::new();
        for record in &snapshot.records {
            let payload = serde_json::to_string(record)?;
            let digest = hex::encode(Sha256::digest(payload.as_bytes()));
            let key = ("secret".to_string(), record.id.to_string(), digest);
            if !seen.contains(&key) {
                statements.push(json!([
                    "INSERT OR IGNORE INTO tako_shared_records (kind, record_id, digest, payload) VALUES (?, ?, ?, ?)",
                    [&key.0, &key.1, &key.2, &payload]
                ]));
            }
            keep.insert(key);
        }
        // Insert current values before removing superseded versions, including
        // during a partial request failure. Delete only rows this read observed:
        // unseen concurrent candidates are resolved by the next reconciliation.
        for key in observed {
            if !keep.contains(key) {
                statements.push(json!([
                    "DELETE FROM tako_shared_records WHERE kind=? AND record_id=? AND digest=?",
                    [&key.0, &key.1, &key.2]
                ]));
            }
        }
        for batch in statements.chunks(32) {
            let bytes = self.post("/v1/transactions", &json!(batch))?;
            parse_transaction(&bytes, batch.len())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DeviceKind, LocalDeviceKeys, NetworkDescriptor, NetworkId, RequestId,
        shared::{RecordAddress, RecordKind, SHARED_SCHEMA},
    };
    use std::cell::RefCell;
    thread_local! { static DB: RefCell<rusqlite::Connection> = RefCell::new(rusqlite::Connection::open_in_memory().unwrap()); }
    fn transport(path: &str, body: &serde_json::Value) -> RuntimeResult<Vec<u8>> {
        DB.with_borrow(|db| {
            if path == "/v1/transactions" {
                let mut results = Vec::new();
                for statement in body.as_array().unwrap() {
                    let args: Vec<_> = statement[1]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap())
                        .collect();
                    let count = db
                        .execute(
                            statement[0].as_str().unwrap(),
                            rusqlite::params_from_iter(args),
                        )
                        .unwrap();
                    results.push(json!({"rows_affected":count}));
                }
                return Ok(serde_json::to_vec(&json!({"results":results})).unwrap());
            }
            assert_eq!(path, "/v1/queries");
            let args: Vec<_> = body[1]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let mut statement = db.prepare(body[0].as_str().unwrap()).unwrap();
            let columns = statement
                .column_names()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let rows = statement
                .query_map(rusqlite::params_from_iter(args), |row| {
                    (0..4)
                        .map(|i| row.get::<_, String>(i))
                        .collect::<Result<Vec<_>, _>>()
                })
                .unwrap();
            let mut lines = vec![json!({"columns":columns}).to_string()];
            for (index, row) in rows.enumerate() {
                lines.push(json!({"row":[index,row.unwrap()]}).to_string());
            }
            lines.push(json!({"eoq":{}}).to_string());
            Ok(lines.join("\n").into_bytes())
        })
    }
    #[test]
    fn shared_sql_paginates_retries_and_rejects_conflicting_or_corrupt_records() {
        DB.with_borrow(|db| {
            db.execute_batch("DROP TABLE IF EXISTS tako_shared_records")
                .unwrap();
            db.execute_batch(SHARED_SCHEMA).unwrap();
        });
        let network = NetworkId::random().unwrap();
        let id = LocalDeviceKeys::generate()
            .unwrap()
            .device_id(&network, DeviceKind::Server)
            .unwrap();
        let mut store = CorrosionStore::new(
            "http://127.0.0.1:9834",
            super::super::BearerToken::new("fixture-token-not-a-credential".into()).unwrap(),
            NetworkDescriptor {
                id: network,
                name: "test".parse().unwrap(),
                initial_admin: id.clone(),
            },
        )
        .unwrap();
        store.transport = Some(transport);
        let mut last = None;
        for revision in 1..=65 {
            let record = SharedRecord {
                id: RequestId::random().unwrap(),
                address: RecordAddress {
                    scope: "app/production".parse().unwrap(),
                    kind: RecordKind::App,
                    name: "TOKEN".into(),
                },
                revision,
                issuer: id.clone(),
                author: id.clone(),
                value: None,
                keys: Default::default(),
                plaintext: None,
            };
            SharedStore::append_record(&mut store, &record).unwrap();
            last = Some(record);
        }
        let record = last.unwrap();
        SharedStore::append_record(&mut store, &record).unwrap();
        let snapshot = SharedStore::shared_snapshot(&mut store).unwrap();
        assert_eq!(snapshot.records.len(), 1);
        assert_eq!(snapshot.latest().unwrap()[&record.address].revision, 65);
        DB.with_borrow(|db| {
            assert_eq!(
                db.query_row("SELECT count(*) FROM tako_shared_records", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                1
            );
        });
        let mut conflict = record.clone();
        conflict.revision += 1;
        assert!(SharedStore::append_record(&mut store, &conflict).is_err());
        // Corrosion can merge two immutable payloads for one operation; fail closed.
        let payload = serde_json::to_string(&conflict).unwrap();
        let digest = hex::encode(Sha256::digest(payload.as_bytes()));
        DB.with_borrow(|db| {
            db.execute(
                "INSERT INTO tako_shared_records VALUES ('secret',?,?,?)",
                rusqlite::params![record.id.to_string(), digest, payload],
            )
            .unwrap()
        });
        assert!(SharedStore::shared_snapshot(&mut store).is_err());
        DB.with_borrow(|db| {
            db.execute("UPDATE tako_shared_records SET payload='{}'", [])
                .unwrap()
        });
        assert!(SharedStore::shared_snapshot(&mut store).is_err());
    }
}
