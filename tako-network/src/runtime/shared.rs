use super::*;
use crate::ProjectEnv;
use crate::shared::{
    PUBLICATION_RETRY_SECONDS, RecordAddress, RecordMutation, RecordReceipt, SharedRecord,
    SharedSnapshot,
};
use sha2::{Digest, Sha256};

const MAX_PUBLICATION_RECEIPTS: u64 = 100_000;
const MAX_RECENT_OPERATIONS: u64 = 100_000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    mutation_hash: String,
    receipt: RecordReceipt,
    // Only an unfinished write retains ciphertext. Once acknowledged, the
    // receipt alone answers retries without reviving an overwritten value.
    pending: Option<SharedRecord>,
}

impl<S: RegistryStore> ServerRuntime<S> {
    /// Open `scope`'s current values with this server's key grants, for the
    /// local server process applying a deploy. Never reachable over RPC.
    pub fn scope_secrets(
        &mut self,
        scope: &ProjectEnv,
        published: &[crate::shared::PublishedVersion],
    ) -> RuntimeResult<crate::shared::ScopeSecrets> {
        let state = self.shared_snapshot()?;
        let latest = state.latest()?;
        let caught_up = published.iter().all(|version| {
            let address = RecordAddress {
                scope: version.kind.scope_for(scope),
                kind: version.kind,
                name: version.name.clone(),
            };
            latest
                .get(&address)
                .is_some_and(|record| record.revision >= version.revision)
        });
        // Pin exactly the versions injected into this project. A rotation
        // elsewhere in the workspace must not invalidate an unrelated release.
        let mut digest = Sha256::new();
        let mut values = Vec::new();
        let mut missing_keys = Vec::new();
        for (address, record) in &latest {
            if address.scope != address.kind.scope_for(scope) {
                continue;
            }
            match record.open(&state, &self.keys, &self.config.server_id) {
                Ok(Some(bytes)) => {
                    let content: crate::shared::RecordContent = serde_json::from_slice(&bytes)?;
                    if address.kind == crate::shared::RecordKind::WorkspaceSecret
                        && !content.bindings.includes(scope)
                    {
                        continue;
                    }
                    digest.update(serde_json::to_vec(&(address, &record.id))?);
                    values.push(crate::shared::ScopeValue {
                        kind: address.kind,
                        name: address.name.clone(),
                        content,
                    })
                }
                Ok(None) => {}
                Err(_) => missing_keys.push(address.name.clone()),
            }
        }
        Ok(crate::shared::ScopeSecrets {
            digest: hex::encode(digest.finalize()),
            caught_up,
            missing_keys,
            values,
        })
    }

    fn shared_snapshot(&mut self) -> RuntimeResult<SharedSnapshot> {
        let snapshot = self.store.shared_snapshot()?;
        snapshot.validate()?;
        if snapshot.network != self.config.network.id {
            return Err(RuntimeError::Conflict("shared state network"));
        }
        let mut observed = SharedSnapshot::empty(self.config.network.id.clone());
        {
            let txn = self.db.begin_read()?;
            let table = txn.open_table(SHARED_OBSERVED)?;
            for row in table.range(("secret", "")..("secret\0", ""))? {
                let (key, payload) = row?;
                let payload = payload.value();
                if payload.len() > crate::shared::MAX_SHARED_RECORD_BYTES {
                    return Err(RuntimeError::Capacity("observed shared record"));
                }
                let record: SharedRecord = serde_json::from_str(payload)?;
                if serde_json::to_string(&record.address)? != key.value().1 {
                    return Err(RuntimeError::Invalid("observed shared record address"));
                }
                observed.records.push(record);
            }
        }
        observed.merge(&snapshot)?;
        // Repair with the durable current value if replication is temporarily
        // missing it. This cache is one record per address, not a value history.
        let replicated: BTreeMap<_, _> = snapshot
            .records
            .iter()
            .map(|record| (&record.id, record))
            .collect();
        for record in &observed.records {
            if replicated.get(&record.id).copied() != Some(record) {
                self.store.append_record(record)?;
            }
        }
        // One write transaction replaces every record row.
        let txn = write(&self.db)?;
        {
            // Reads without an RPC timestamp use the durable clock floor.
            let now = txn
                .open_table(IDENTITY)?
                .get(())?
                .ok_or(RuntimeError::Invalid("missing runtime identity"))?
                .value()
                .2;
            let mut operations = OperationBindings::open(&txn, now, MAX_RECENT_OPERATIONS)?;
            let mut table = txn.open_table(SHARED_OBSERVED)?;
            table.retain_in(("secret", "")..("secret\0", ""), |_, _| false)?;
            for record in &observed.records {
                let address = serde_json::to_string(&record.address)?;
                operations.bind(&record.id.to_string(), &address)?;
                if table
                    .insert(
                        ("secret", address.as_str()),
                        serde_json::to_string(record)?.as_str(),
                    )?
                    .is_some()
                {
                    return Err(RuntimeError::Conflict("duplicate current record"));
                }
            }
        }
        txn.commit()?;
        Ok(observed)
    }

    pub(super) fn publish_record(
        &mut self,
        mutation: RecordMutation,
        author: &DeviceId,
        registry: &RegistrySnapshot,
        now: u64,
        access: Option<&crate::platform::Access>,
    ) -> RuntimeResult<RpcResponse> {
        mutation.address.validate()?;
        if !mutation
            .address
            .writable(registry.permissions(author, now)?)
            && !(mutation.address.kind == crate::shared::RecordKind::WorkspaceSecret
                && access.is_some_and(|a| !a.write.is_empty()))
        {
            return Err(RuntimeError::Denied);
        }
        if mutation.expires_at <= now
            || mutation.expires_at
                > now
                    .saturating_add(PUBLICATION_RETRY_SECONDS)
                    .saturating_add(self.config.limits.auth_window_seconds)
        {
            return Err(RuntimeError::Invalid("publication deadline"));
        }
        self.purge_publications(now)?;
        let id = mutation.id.to_string();
        let hash = hex::encode(Sha256::digest(&serde_json::to_vec(&mutation)?));
        let address = serde_json::to_string(&mutation.address)?;
        if let Some((_, previous)) = SHARED_OPERATION_IDS.get(&self.db, &id)?
            && previous != address
        {
            return Err(RuntimeError::Conflict("record operation"));
        }
        let previous = SHARED_PUBLICATIONS.get(&self.db, &id)?;
        let mut publication = if let Some((_, previous)) = previous {
            let saved: Publication = serde_json::from_str(&previous)?;
            if &saved.receipt.author != author || saved.mutation_hash != hash {
                return Err(RuntimeError::Conflict("record operation"));
            }
            saved
        } else {
            let state = self.shared_snapshot()?;
            if state.records.iter().any(|record| record.id == mutation.id) {
                return Err(RuntimeError::Conflict("record operation issuer"));
            }
            if matches!(
                mutation.address.kind,
                crate::shared::RecordKind::Database | crate::shared::RecordKind::NetworkStorage
            ) && state
                .latest()?
                .get(&mutation.address)
                .is_some_and(|record| record.revision > mutation.observed_revision)
            {
                return Err(RuntimeError::Conflict(
                    "directory entry changed, sync first",
                ));
            }
            let revision = state
                .latest()?
                .get(&mutation.address)
                .map_or(0, |previous| previous.revision)
                .max(mutation.observed_revision)
                .checked_add(1)
                .ok_or(RuntimeError::Capacity("record revision"))?;
            let plaintext = mutation
                .value
                .as_ref()
                .map(|value| {
                    value.open(
                        &self.keys,
                        &mutation.context(&self.config.network.id).map_err(|_| {
                            crate::error::invalid("record command", "invalid context")
                        })?,
                    )
                })
                .transpose()?;
            let content = plaintext
                .as_deref()
                .map(|bytes| serde_json::from_slice::<crate::shared::RecordContent>(bytes))
                .transpose()?;
            if let Some(content) = &content {
                content.validate()?;
            }
            if mutation.address.kind == crate::shared::RecordKind::WorkspaceSecret {
                use crate::shared::*;
                let target = &mutation.address.scope;
                let latest = state.latest()?;
                let current = latest.get(&mutation.address);
                if current.is_some_and(|r| r.revision > mutation.observed_revision) {
                    return Err(RuntimeError::Conflict(
                        "workspace secret changed, sync first",
                    ));
                }
                if let Some(access) = access {
                    // Delegated writers may rotate a value only while every target
                    // is within their grant. Rebinding and removal require full access.
                    let next: RecordContent =
                        serde_json::from_slice(plaintext.as_deref().ok_or(RuntimeError::Denied)?)?;
                    let permitted = |project: &str| {
                        access.write.iter().any(|s| {
                            workspace_scope(s) == *target && crate::shared::project(s) == project
                        })
                    };
                    if next.bindings.targets().next().is_none()
                        || !next.bindings.targets().all(|(p, _)| permitted(p))
                    {
                        return Err(RuntimeError::Denied);
                    }
                    if let Some(current) = current
                        && let Some(bytes) =
                            current.open(&state, &self.keys, &self.config.server_id)?
                    {
                        let old: RecordContent = serde_json::from_slice(&bytes)?;
                        if old.bindings != next.bindings {
                            return Err(RuntimeError::Denied);
                        }
                    } else if next.bindings.targets().count() != 1 {
                        return Err(RuntimeError::Denied);
                    }
                }
            }
            let record = SharedRecord::create(
                &mutation,
                plaintext.as_ref().map(|value| value.as_slice()),
                revision,
                self.config.server_id.clone(),
                author.clone(),
                registry,
                now,
            )?;
            let publication = Publication {
                mutation_hash: hash,
                receipt: (&record).into(),
                pending: Some(record),
            };
            let txn = write(&self.db)?;
            OperationBindings::open(&txn, now, MAX_RECENT_OPERATIONS)?.bind(&id, &address)?;
            if SHARED_PUBLICATIONS.count(&txn)? >= MAX_PUBLICATION_RECEIPTS {
                return Err(RuntimeError::Capacity("publication receipts"));
            }
            // Journal the exact ciphertext before proposing. A timeout can
            // mean the quorum committed and the reply was lost. Pending
            // entries are private and never enter read or replication paths.
            SHARED_PUBLICATIONS.put(
                &txn,
                &id,
                journal_time(mutation.expires_at)?,
                &serde_json::to_string(&publication)?,
            )?;
            txn.commit()?;
            publication
        };
        if let Some(record) = &publication.pending {
            // The destination hash, any claim release and the sealed value
            // become authoritative in the same entry. Credentials stay here.
            let binding = if record.address.kind == crate::shared::RecordKind::NetworkStorage {
                let bytes = record
                    .open(
                        &SharedSnapshot::empty(self.config.network.id.clone()),
                        &self.keys,
                        &self.config.server_id,
                    )?
                    .ok_or(RuntimeError::Invalid(
                        "network storage cannot be disconnected",
                    ))?;
                Some(serde_json::from_slice::<crate::shared::RecordContent>(
                    &bytes,
                )?)
            } else {
                None
            };
            (self.confirm)(
                &self.config,
                DirectoryChange::Publish {
                    record,
                    storage: binding.as_ref().map(|content| content.value.as_str()),
                },
            )?;
            self.store.append_record(record)?;
            let state = self.shared_snapshot()?;
            if state
                .latest()?
                .get(&record.address)
                .is_none_or(|current| current.order() < record.order())
            {
                return Err(RuntimeError::Invalid("published record absent"));
            }
            publication.pending = None;
            let txn = write(&self.db)?;
            SHARED_PUBLICATIONS.update(&txn, &id, &serde_json::to_string(&publication)?)?;
            txn.commit()?;
        }
        Ok(RpcResponse::RecordPublished(publication.receipt))
    }

    fn purge_publications(&self, now: u64) -> RuntimeResult<()> {
        let txn = write(&self.db)?;
        SHARED_PUBLICATIONS.purge_through(&txn, journal_time(now)?)?;
        SHARED_OPERATION_IDS.purge_through(&txn, now)?;
        txn.commit()?;
        Ok(())
    }

    pub(super) fn pull_records(
        &mut self,
        signer: &DeviceId,
        scope: Option<&crate::ProjectEnv>,
        registry: &RegistrySnapshot,
        now: u64,
        access: Option<&crate::platform::Access>,
    ) -> RuntimeResult<RpcResponse> {
        let effective = registry.effective_members(now)?;
        let member = effective.get(signer).ok_or(RuntimeError::Denied)?;
        if let Some(access) = access {
            // Never persist temporary device wraps in the replicated state.
            // Deployment alone permits database placement metadata, no values.
            let directory = |s: &crate::ProjectEnv| {
                s.as_str() == crate::shared::DATABASE_SCOPE && !access.deploy.is_empty()
            };
            if let Some(s) = scope
                && !directory(s)
                && !access.read.contains(s)
                && !access.deploy.contains(s)
            {
                return Err(RuntimeError::Denied);
            }
            let state = self.shared_snapshot()?;
            let mut filtered = SharedSnapshot::empty(state.network.clone());
            for record in &state.records {
                let addr = &record.address;
                if scope.is_some_and(|s| addr.kind.scope_for(s) != addr.scope) {
                    continue;
                }
                match addr.kind {
                    crate::shared::RecordKind::WorkspaceSecret => {
                        let Some(bytes) =
                            record.open(&state, &self.keys, &self.config.server_id)?
                        else {
                            continue;
                        };
                        let content: crate::shared::RecordContent = serde_json::from_slice(&bytes)?;
                        if !access.read.iter().any(|s| {
                            scope.is_none_or(|requested| requested == s)
                                && addr.kind.scope_for(s) == addr.scope
                                && content.bindings.includes(s)
                        }) {
                            continue;
                        }

                        filtered.records.push(if record.value.is_some() {
                            record.wrap_for(&state, &self.keys, &self.config.server_id, member)?
                        } else {
                            record.clone()
                        });
                    }
                    crate::shared::RecordKind::Database if directory(&addr.scope) => {
                        filtered.records.push(record.clone())
                    }
                    _ => {}
                }
            }
            filtered.validate()?;
            return Ok(RpcResponse::Records(filtered));
        }
        // Deployers read the database directory; the filter below leaves out
        // what they may not read, such as snapshot keys.
        let database_directory = |scope: &crate::ProjectEnv| {
            scope.as_str() == crate::shared::DATABASE_SCOPE && member.permissions.deploys()
        };
        if let Some(scope) = scope
            && !member.permissions.can_deploy(scope)
            && !database_directory(scope)
        {
            return Err(RuntimeError::Denied);
        }
        let state = self
            .shared_snapshot()?
            .for_permissions(&member.permissions)?;
        let mut filtered = state.clone();
        filtered.records.retain(|record| {
            scope.is_none_or(|scope| record.address.scope == record.address.kind.scope_for(scope))
        });
        for record in &mut filtered.records {
            // A server that has not received a record's key yet returns the
            // record without one, so one record cannot fail the whole pull.
            // The reader asks another server for the key.
            if record.value.is_some()
                && !record.keys.contains_key(signer)
                && record
                    .content_key(&state, &self.keys, &self.config.server_id)
                    .is_ok()
            {
                let granted = record.grant(&state, &self.keys, &self.config.server_id, member)?;
                self.store.append_record(&granted)?;
                *record = granted;
            }
        }
        filtered.validate()?;
        // Persist newly wrapped keys before acknowledging them.
        self.shared_snapshot()?;
        Ok(RpcResponse::Records(filtered))
    }

    /// Supply current value keys to newly admitted servers. Superseded versions
    /// are never granted, and each successful reconciliation also retires them.
    pub fn reconcile_record_keys(&mut self, now: u64) -> RuntimeResult<()> {
        self.purge_publications(now)?;
        let registry = self.snapshot()?;
        self.require_server(&registry, now)?;
        let state = self.shared_snapshot()?;
        let members = registry.effective_members(now)?;
        let mut published = 0;
        for current in &state.records {
            if current.value.is_none()
                || current
                    .content_key(&state, &self.keys, &self.config.server_id)
                    .is_err()
            {
                continue;
            }
            let mut record = current.clone();
            for member in members.values().filter(|member| {
                matches!(member.kind, MemberKind::Server(_))
                    && current.address.readable(&member.permissions)
                    && !current.keys.contains_key(&member.device_id)
            }) {
                record = record.grant(&state, &self.keys, &self.config.server_id, member)?;
                published += 1;
                if published >= 32 {
                    break;
                }
            }
            if record != *current {
                self.store.append_record(&record)?;
            }
            if published >= 32 {
                break;
            }
        }
        self.shared_snapshot()?;
        Ok(())
    }
}

/// Remember superseded IDs beyond short receipt deadlines, up to one full
/// retry window from first observation. Current records are also checked by
/// SharedSnapshot::merge, and active receipts remain authoritative on eviction.
struct OperationBindings<'a> {
    ids: redb::Table<'a, &'static str, (u64, &'static str)>,
    expiry: redb::Table<'a, (u64, &'static str), ()>,
    receipts: redb::Table<'a, &'static str, (u64, &'static str)>,
    deadline: u64,
    capacity: u64,
}

impl<'a> OperationBindings<'a> {
    fn open(txn: &'a redb::WriteTransaction, now: u64, capacity: u64) -> RuntimeResult<Self> {
        Ok(Self {
            ids: txn.open_table(SHARED_OPERATION_IDS.0)?,
            expiry: txn.open_table(SHARED_OPERATION_IDS.1)?,
            receipts: txn.open_table(SHARED_PUBLICATIONS.0)?,
            deadline: now.saturating_add(PUBLICATION_RETRY_SECONDS),
            capacity,
        })
    }

    fn bind(&mut self, id: &str, address: &str) -> RuntimeResult<()> {
        use redb::ReadableTableMetadata;
        if let Some(previous) = self.ids.get(id)? {
            return if previous.value().1 == address {
                Ok(())
            } else {
                Err(RuntimeError::Conflict("record operation"))
            };
        }
        if let Some(receipt) = self.receipts.get(id)? {
            let publication: Publication = serde_json::from_str(receipt.value().1)?;
            if serde_json::to_string(&publication.receipt.address)? != address {
                return Err(RuntimeError::Conflict("record operation"));
            }
        }
        if self.ids.len()? >= self.capacity {
            let (oldest, _) = self
                .expiry
                .pop_first()?
                .ok_or(RuntimeError::Invalid("missing operation expiry"))?;
            self.ids.remove(oldest.value().1)?;
        }
        self.ids.insert(id, (self.deadline, address))?;
        self.expiry.insert((self.deadline, id), ())?;
        Ok(())
    }
}

#[test]
fn recent_operation_bindings_rotate_and_expire_without_extending_on_read() {
    let dir = crate::private_tempdir();
    let db = Database::create(dir.path().join("operations.redb")).unwrap();
    let txn = write(&db).unwrap();
    for (now, id) in [(1, "a"), (2, "b"), (3, "b"), (4, "c")] {
        OperationBindings::open(&txn, now, 2)
            .unwrap()
            .bind(id, "key")
            .unwrap();
    }
    txn.commit().unwrap();
    assert!(SHARED_OPERATION_IDS.get(&db, "a").unwrap().is_none());
    let txn = write(&db).unwrap();
    SHARED_OPERATION_IDS
        .purge_through(&txn, 2 + PUBLICATION_RETRY_SECONDS)
        .unwrap();
    txn.commit().unwrap();
    assert!(SHARED_OPERATION_IDS.get(&db, "b").unwrap().is_none());
    assert!(SHARED_OPERATION_IDS.get(&db, "c").unwrap().is_some());
}
