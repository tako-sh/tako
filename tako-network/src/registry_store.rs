//! Durable network records in the network agent's runtime journal.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Write,
    sync::Arc,
};

use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    Ack, DeviceId, Member, MemberKind, NetworkDescriptor, RegistrySnapshot, Revocation,
    api::{RuntimeError, RuntimeResult},
    registry::MemberBindings,
    shared::{MAX_SHARED_BYTES, SharedRecord, SharedSnapshot},
};

pub const MAX_REGISTRY_ROWS: usize = 10_000;
pub const MAX_REGISTRY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_RECORD_BYTES: usize = 128 * 1024;
const MAX_ADMISSION_ROWS: usize = MAX_REGISTRY_ROWS / 2;
const MAX_ADMISSION_BYTES: usize = MAX_REGISTRY_BYTES / 2;
// A denial captures every known server, including those admitted on other replicas.
pub(crate) const MAX_REVOCATION_BYTES: usize = MAX_REGISTRY_ROWS * 67 + 1024;

const RECORDS: TableDefinition<&str, &[u8]> = TableDefinition::new("network_replica");
const REGISTRY: &str = "registry";
const SHARED: &str = "shared";

/// Trusted server storage only. Never expose these mutation methods as RPCs.
/// Membership and denial records are immutable. ACKs are local boot observations.
/// Snapshot capacity errors must fail closed at the caller, never fall back to old grants.
/// Mutations use `Capacity("registry admissions")` or `Capacity("registry record")`
/// only for candidate rejection before publication. Other capacity errors mean
/// unreadable registry state, including when a mutation encounters them internally.
pub trait RegistryStore {
    fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot>;
    fn append_member(&mut self, member: &Member) -> RuntimeResult<()>;
    fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()>;
    fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()>;

    /// Commits the runtime journal preparation and the revocation together.
    /// Stores sharing the runtime journal database override this to use one
    /// redb transaction, so neither side is durable without the other.
    fn append_revocation_atomic(
        &mut self,
        journal: &Database,
        revocation: &Revocation,
        prepare: &mut dyn FnMut(&WriteTransaction) -> RuntimeResult<bool>,
    ) -> RuntimeResult<()> {
        let mut tx = journal.begin_write()?;
        tx.set_durability(Durability::Immediate)?;
        tx.set_quick_repair(true);
        let changed = prepare(&tx)?;
        self.append_revocation(revocation)?;
        if changed {
            tx.commit()?;
        }
        Ok(())
    }

    fn shared_snapshot(&mut self) -> RuntimeResult<SharedSnapshot> {
        Err(RuntimeError::Invalid("shared record store unavailable"))
    }

    fn append_record(&mut self, _record: &SharedRecord) -> RuntimeResult<()> {
        Err(RuntimeError::Invalid("shared record store unavailable"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplicaSnapshot {
    pub registry: RegistrySnapshot,
    pub shared: SharedSnapshot,
}

impl ReplicaSnapshot {
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.registry.network.id != self.shared.network {
            return Err(RuntimeError::Conflict("replica network"));
        }
        validate_registry(&self.registry, &self.registry.network)?;
        self.shared.validate()
    }
}

pub struct RedbStore {
    db: Arc<Database>,
    network: NetworkDescriptor,
}

impl RedbStore {
    /// The runtime holds the process lock for this database. An initialized
    /// agent missing either state value requires operator recovery.
    pub fn open(
        db: Arc<Database>,
        bootstrap: &RegistrySnapshot,
        initialized: bool,
    ) -> RuntimeResult<Self> {
        let store = Self {
            db,
            network: bootstrap.network.clone(),
        };
        let tx = store.write()?;
        let mut commit = false;
        {
            let mut table = tx.open_table(RECORDS)?;
            let registry = table.get(REGISTRY)?.is_some();
            let shared = table.get(SHARED)?.is_some();
            match (registry, shared) {
                (true, true) => {
                    let mut existing = read_replica(&table, &store.network)?;
                    normalize_registry_order(&mut existing.registry);
                    existing.validate()?;
                    let merged = merge_registry(&existing.registry, bootstrap.clone())?;
                    if merged != existing.registry {
                        return Err(RuntimeError::Conflict("replica missing bootstrap records"));
                    }
                    let encoded = serde_json::to_vec(&merged)?;
                    let stored = table.get(REGISTRY)?.map(|row| row.value().to_vec());
                    if stored.as_deref() != Some(encoded.as_slice()) {
                        table.insert(REGISTRY, encoded.as_slice())?;
                        commit = true;
                    }
                }
                (false, false) if !initialized => {
                    let empty = RegistrySnapshot {
                        network: store.network.clone(),
                        members: Vec::new(),
                        revocations: Vec::new(),
                        acks: Vec::new(),
                    };
                    let registry = merge_registry(&empty, bootstrap.clone())?;
                    let shared = SharedSnapshot::empty(store.network.id.clone());
                    table.insert(REGISTRY, serde_json::to_vec(&registry)?.as_slice())?;
                    table.insert(SHARED, serde_json::to_vec(&shared)?.as_slice())?;
                    commit = true;
                }
                _ => {
                    return Err(RuntimeError::Invalid(
                        "initialized replica records missing; operator restore required",
                    ));
                }
            }
        }
        if commit {
            tx.commit()?;
        }
        Ok(store)
    }

    pub fn replica_snapshot(&mut self) -> RuntimeResult<ReplicaSnapshot> {
        let tx = self.db.begin_read()?;
        read_replica(&tx.open_table(RECORDS)?, &self.network)
    }

    /// Persist membership and denials before merging shared values. A bad
    /// shared record must never delay enforcement of a valid denial.
    pub fn merge_replica(&mut self, incoming: ReplicaSnapshot) -> RuntimeResult<()> {
        self.merge_replica_registry(incoming.registry)?;
        self.merge_replica_shared(&incoming.shared)
    }

    pub(crate) fn merge_replica_registry(
        &mut self,
        incoming: RegistrySnapshot,
    ) -> RuntimeResult<()> {
        self.update_registry(|local| {
            let merged = merge_registry(local, incoming)?;
            if merged == *local {
                return Ok(false);
            }
            *local = merged;
            Ok(true)
        })
    }

    fn write(&self) -> RuntimeResult<WriteTransaction> {
        let mut tx = self.db.begin_write()?;
        tx.set_durability(Durability::Immediate)?;
        tx.set_quick_repair(true);
        Ok(tx)
    }

    fn update_registry(
        &self,
        update: impl FnOnce(&mut RegistrySnapshot) -> RuntimeResult<bool>,
    ) -> RuntimeResult<()> {
        let tx = self.write()?;
        {
            let mut table = tx.open_table(RECORDS)?;
            let mut registry = read_registry(&table, &self.network)?;
            if !update(&mut registry)? {
                return Ok(());
            }
            bound_projection(&mut registry)?;
            registry.validate()?;
            let encoded = serde_json::to_vec(&registry)?;
            if table
                .get(REGISTRY)?
                .is_some_and(|old| old.value() == encoded)
            {
                return Ok(());
            }
            table.insert(REGISTRY, encoded.as_slice())?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn merge_replica_shared(&mut self, incoming: &SharedSnapshot) -> RuntimeResult<()> {
        if incoming.network != self.network.id {
            return Err(RuntimeError::Conflict("shared state network"));
        }
        incoming.validate()?;
        let tx = self.write()?;
        {
            let mut table = tx.open_table(RECORDS)?;
            let old = read_shared(&table, &self.network)?;
            let mut shared = old.clone();
            shared.merge(incoming)?;
            if shared == old {
                return Ok(());
            }
            table.insert(SHARED, serde_json::to_vec(&shared)?.as_slice())?;
        }
        tx.commit()?;
        Ok(())
    }
}

impl RegistryStore for RedbStore {
    fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
        let tx = self.db.begin_read()?;
        read_registry(&tx.open_table(RECORDS)?, &self.network)
    }

    fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
        member.validate_fields()?;
        check_record_size(member, MAX_RECORD_BYTES)?;
        self.update_registry(|snapshot| {
            let signer = if member.signed_by == member.device_id {
                &member.request
            } else {
                &snapshot
                    .members
                    .iter()
                    .find(|signer| signer.device_id == member.signed_by && signer.wg_verified)
                    .ok_or(RuntimeError::Domain(crate::error::invalid(
                        "member signature",
                        "unknown signer",
                    )))?
                    .request
            };
            member.verify_signature(signer)?;
            match snapshot
                .members
                .binary_search_by(|m| m.device_id.cmp(&member.device_id))
            {
                Ok(index) if snapshot.members[index] == *member => return Ok(false),
                Ok(_) => return Err(RuntimeError::Conflict("member")),
                Err(index) => snapshot.members.insert(index, member.clone()),
            }
            let mut without_acks = snapshot.clone();
            without_acks.acks.clear();
            if snapshot.members.len() + snapshot.revocations.len() + 1 > MAX_ADMISSION_ROWS
                || bounded_json_size(&without_acks)? > MAX_ADMISSION_BYTES
            {
                return Err(RuntimeError::Capacity("registry admissions"));
            }
            Ok(true)
        })
    }

    fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
        check_record_size(revocation, MAX_REVOCATION_BYTES)?;
        self.update_registry(|snapshot| insert_revocation(snapshot, revocation))
    }

    fn append_revocation_atomic(
        &mut self,
        journal: &Database,
        revocation: &Revocation,
        prepare: &mut dyn FnMut(&WriteTransaction) -> RuntimeResult<bool>,
    ) -> RuntimeResult<()> {
        if !std::ptr::eq(Arc::as_ptr(&self.db), journal) {
            let mut tx = journal.begin_write()?;
            tx.set_durability(Durability::Immediate)?;
            tx.set_quick_repair(true);
            let changed = prepare(&tx)?;
            self.append_revocation(revocation)?;
            if changed {
                tx.commit()?;
            }
            return Ok(());
        }
        check_record_size(revocation, MAX_REVOCATION_BYTES)?;
        let tx = self.write()?;
        let observed_changed = prepare(&tx)?;
        let registry_changed = {
            let mut table = tx.open_table(RECORDS)?;
            let mut registry = read_registry(&table, &self.network)?;
            let changed = insert_revocation(&mut registry, revocation)?;
            if changed {
                bound_projection(&mut registry)?;
                registry.validate()?;
                let encoded = serde_json::to_vec(&registry)?;
                if table
                    .get(REGISTRY)?
                    .is_none_or(|old| old.value() != encoded)
                {
                    table.insert(REGISTRY, encoded.as_slice())?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if observed_changed || registry_changed {
            tx.commit()?;
        }
        Ok(())
    }

    fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
        self.update_registry(|snapshot| {
            validate_ack(snapshot, ack)?;
            match snapshot
                .acks
                .binary_search_by(|existing| ack_key(existing).cmp(&ack_key(ack)))
            {
                Ok(index) if snapshot.acks[index] == *ack => return Ok(false),
                Ok(index) => snapshot.acks[index] = ack.clone(),
                Err(index) => snapshot.acks.insert(index, ack.clone()),
            }
            Ok(true)
        })
    }

    fn shared_snapshot(&mut self) -> RuntimeResult<SharedSnapshot> {
        let tx = self.db.begin_read()?;
        read_shared(&tx.open_table(RECORDS)?, &self.network)
    }

    fn append_record(&mut self, record: &SharedRecord) -> RuntimeResult<()> {
        self.merge_replica_shared(&SharedSnapshot {
            network: self.network.id.clone(),
            records: vec![record.clone()],
        })
    }
}

fn insert_revocation(
    snapshot: &mut RegistrySnapshot,
    revocation: &Revocation,
) -> RuntimeResult<bool> {
    let signer = snapshot
        .members
        .iter()
        .find(|member| member.device_id == revocation.signed_by)
        .ok_or_else(|| {
            RuntimeError::Domain(crate::error::invalid(
                "revocation signature",
                "unknown signer",
            ))
        })?;
    revocation.verify_signature(&signer.request)?;
    match snapshot
        .revocations
        .binary_search_by(|r| r.id.cmp(&revocation.id))
    {
        Ok(index) if snapshot.revocations[index] == *revocation => Ok(false),
        Ok(_) => Err(RuntimeError::Conflict("revocation")),
        Err(index) => {
            snapshot.revocations.insert(index, revocation.clone());
            Ok(true)
        }
    }
}

fn read_replica(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    network: &NetworkDescriptor,
) -> RuntimeResult<ReplicaSnapshot> {
    Ok(ReplicaSnapshot {
        registry: read_registry(table, network)?,
        shared: read_shared(table, network)?,
    })
}

fn read_registry(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    network: &NetworkDescriptor,
) -> RuntimeResult<RegistrySnapshot> {
    let registry: RegistrySnapshot = read_value(table, REGISTRY, MAX_REGISTRY_BYTES)?;
    if &registry.network != network {
        return Err(RuntimeError::Conflict("network descriptor"));
    }
    Ok(registry)
}

fn read_shared(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    network: &NetworkDescriptor,
) -> RuntimeResult<SharedSnapshot> {
    let shared: SharedSnapshot = read_value(table, SHARED, MAX_SHARED_BYTES)?;
    if shared.network != network.id {
        return Err(RuntimeError::Conflict("shared state network"));
    }
    Ok(shared)
}

fn read_value<T: DeserializeOwned>(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
    max_bytes: usize,
) -> RuntimeResult<T> {
    let bytes = table
        .get(key)?
        .ok_or(RuntimeError::Invalid("replica records missing"))?;
    if bytes.value().len() > max_bytes {
        return Err(RuntimeError::Capacity("replica stored bytes"));
    }
    Ok(serde_json::from_slice(bytes.value())?)
}

fn merge_registry(
    local: &RegistrySnapshot,
    incoming: RegistrySnapshot,
) -> RuntimeResult<RegistrySnapshot> {
    if incoming.network != local.network {
        return Err(RuntimeError::Conflict("network descriptor"));
    }
    // Only this server's completed enforcement may create a local ACK.
    let mut registry = local.clone();
    let acks = std::mem::take(&mut registry.acks);
    extend_registry(&mut registry, incoming.members, incoming.revocations)?;
    registry.acks = acks;
    normalize_registry_order(&mut registry);
    bound_projection(&mut registry)?;
    registry.validate()?;
    Ok(registry)
}

/// Append individually valid records to an already validated, ACK-free projection.
/// A signer must have been admitted before its dependents. Keep missing-signer
/// records off the work queue until that happens, including for reversed chains.
pub(crate) fn extend_registry(
    registry: &mut RegistrySnapshot,
    members: Vec<Member>,
    mut revocations: Vec<Revocation>,
) -> RuntimeResult<()> {
    if members.is_empty() && revocations.is_empty() {
        return Ok(());
    }
    let mut bytes = bounded_json_size(registry)?;
    let mut rows = registry.members.len() + registry.revocations.len() + 1;
    let mut signers: BTreeMap<_, _> = registry
        .members
        .iter()
        .enumerate()
        .map(|(i, member)| (member.device_id.clone(), i))
        .collect();
    let mut seen: BTreeSet<_> = registry.revocations.iter().map(|r| r.id.clone()).collect();
    let mut waiting = BTreeMap::<DeviceId, Vec<Member>>::new();
    let mut pending: VecDeque<_> = members.into_iter().map(|member| (member, None)).collect();
    loop {
        let mut bindings = MemberBindings::from_registry(registry)?;
        let mut conflicts = VecDeque::new();
        while let Some((member, verified_size)) = pending.pop_front() {
            if rows >= MAX_REGISTRY_ROWS {
                return Ok(());
            }
            if signers.contains_key(&member.device_id) {
                continue;
            }
            let size = if let Some(size) = verified_size {
                size
            } else {
                let signer = if member.signed_by == member.device_id {
                    &member.request
                } else if let Some(&index) = signers.get(&member.signed_by) {
                    &registry.members[index].request
                } else {
                    waiting
                        .entry(member.signed_by.clone())
                        .or_default()
                        .push(member);
                    continue;
                };
                let size = serde_json::to_vec(&member)?.len();
                if size > MAX_RECORD_BYTES
                    || member.validate_record(&registry.network, signer).is_err()
                {
                    continue;
                }
                size
            };
            // Appending to a nonempty JSON array also adds a comma.
            let next = bytes + size + usize::from(!registry.members.is_empty());
            if next > MAX_REGISTRY_BYTES {
                continue;
            }
            if bindings.insert(registry, &member).is_err() {
                // A denial may release a binding. The immutable record and its
                // signer will not change, so retain its verified size for retry.
                conflicts.push_back((member, Some(size)));
                continue;
            }
            if let Some(dependents) = waiting.remove(&member.device_id) {
                pending.extend(dependents.into_iter().map(|m| (m, None)));
            }
            signers.insert(member.device_id.clone(), registry.members.len());
            registry.members.push(member);
            rows += 1;
            bytes = next;
        }
        let mut retry = Vec::new();
        let before = registry.revocations.len();
        for revocation in revocations {
            if rows >= MAX_REGISTRY_ROWS {
                return Ok(());
            }
            if seen.contains(&revocation.id) {
                continue;
            }
            let Some(&index) = signers.get(&revocation.signed_by) else {
                retry.push(revocation);
                continue;
            };
            let size = serde_json::to_vec(&revocation)?.len();
            let next = bytes + size + usize::from(!registry.revocations.is_empty());
            if size > MAX_REVOCATION_BYTES
                || next > MAX_REGISTRY_BYTES
                || revocation
                    .validate_record(&registry.members[index].request)
                    .is_err()
            {
                continue;
            }
            seen.insert(revocation.id.clone());
            registry.revocations.push(revocation);
            rows += 1;
            bytes = next;
        }
        if conflicts.is_empty() || before == registry.revocations.len() {
            break;
        }
        pending = conflicts;
        revocations = retry;
    }
    Ok(())
}

pub(crate) fn normalize_registry_order(registry: &mut RegistrySnapshot) {
    // Store searches and ACK validation rely on these vectors staying ordered.
    registry
        .members
        .sort_by(|left, right| left.device_id.cmp(&right.device_id));
    registry
        .revocations
        .sort_by(|left, right| left.id.cmp(&right.id));
    registry
        .acks
        .sort_by(|left, right| ack_key(left).cmp(&ack_key(right)));
}

fn ack_key(ack: &Ack) -> (&crate::RevocationId, &crate::DeviceId) {
    (&ack.revocation, &ack.server)
}

fn validate_ack(snapshot: &RegistrySnapshot, ack: &Ack) -> RuntimeResult<()> {
    if snapshot
        .revocations
        .binary_search_by(|r| r.id.cmp(&ack.revocation))
        .is_err()
        || !snapshot
            .members
            .binary_search_by(|m| m.device_id.cmp(&ack.server))
            .is_ok_and(|index| {
                let member = &snapshot.members[index];
                member.wg_verified && matches!(member.kind, MemberKind::Server(_))
            })
    {
        return Err(RuntimeError::Invalid("ACK target or server"));
    }
    Ok(())
}

fn validate_registry(
    snapshot: &RegistrySnapshot,
    network: &NetworkDescriptor,
) -> RuntimeResult<()> {
    if &snapshot.network != network {
        return Err(RuntimeError::Conflict("network descriptor"));
    }
    if snapshot.members.len() + snapshot.revocations.len() + snapshot.acks.len() + 1
        > MAX_REGISTRY_ROWS
    {
        return Err(RuntimeError::Capacity("registry snapshot"));
    }
    bounded_json_size(snapshot)?;
    for member in &snapshot.members {
        check_record_size(member, MAX_RECORD_BYTES)?;
    }
    for revocation in &snapshot.revocations {
        check_record_size(revocation, MAX_REVOCATION_BYTES)?;
    }
    snapshot.validate()?;
    Ok(())
}

fn check_record_size(value: &impl Serialize, max: usize) -> RuntimeResult<()> {
    if serde_json::to_vec(value)?.len() > max {
        return Err(RuntimeError::Capacity("registry record"));
    }
    Ok(())
}

pub(crate) fn bounded_json_size(value: &impl Serialize) -> RuntimeResult<usize> {
    struct Counter {
        bytes: usize,
        exceeded: bool,
    }
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_REGISTRY_BYTES - self.bytes {
                self.exceeded = true;
                return Err(std::io::Error::other("registry bytes"));
            }
            self.bytes += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        bytes: 0,
        exceeded: false,
    };
    let result = serde_json::to_writer(&mut counter, value);
    if counter.exceeded {
        return Err(RuntimeError::Capacity("registry bytes"));
    }
    result?;
    Ok(counter.bytes)
}

/// ACKs are evidence of progress. Omitting one only reports pending.
pub(crate) fn bound_projection(snapshot: &mut RegistrySnapshot) -> RuntimeResult<()> {
    let acks = std::mem::take(&mut snapshot.acks);
    let rows = snapshot.members.len() + snapshot.revocations.len() + 1;
    if rows > MAX_REGISTRY_ROWS {
        return Err(RuntimeError::Capacity("registry projection"));
    }
    let mut bytes = bounded_json_size(snapshot)?;
    for ack in acks {
        if rows + snapshot.acks.len() >= MAX_REGISTRY_ROWS {
            break;
        }
        let size = serde_json::to_vec(&ack)?.len() + usize::from(!snapshot.acks.is_empty());
        if bytes + size <= MAX_REGISTRY_BYTES {
            bytes += size;
            snapshot.acks.push(ack);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DeviceKind, LocalDeviceKeys, NetworkId, Permissions, RequestId, RevocationId, ServerInfo,
        shared::{DATABASE_SCOPE, PlainContent, RecordAddress, RecordKind},
    };

    fn bootstrap() -> (RegistrySnapshot, LocalDeviceKeys) {
        let server_keys = LocalDeviceKeys::generate().unwrap();
        let admin_keys = LocalDeviceKeys::generate().unwrap();
        let network = NetworkId::random().unwrap();
        let initial_admin = admin_keys.device_id(&network, DeviceKind::Laptop).unwrap();
        let mut snapshot = RegistrySnapshot {
            network: NetworkDescriptor {
                name: "test".parse().unwrap(),
                id: network,
                initial_admin: initial_admin.clone(),
            },
            members: Vec::new(),
            revocations: Vec::new(),
            acks: Vec::new(),
        };
        for (keys, kind, role, approved_by, client) in [
            (
                &admin_keys,
                DeviceKind::Laptop,
                MemberKind::Laptop,
                None,
                Some("admin"),
            ),
            (
                &server_keys,
                DeviceKind::Server,
                MemberKind::Server(ServerInfo {
                    wireguard_endpoint: "192.0.2.1:51820".parse().unwrap(),
                    ssh_host_key: server_keys.ssh_public_key().unwrap(),
                    ssh_port: 22,
                    https_certificate_pem: None,
                    https_spki_sha256: None,
                    https_port: 443,
                }),
                Some(initial_admin.clone()),
                None,
            ),
        ] {
            let sequence = snapshot.members.len() as u64 + 1;
            let device_id = keys.device_id(&snapshot.network.id, kind).unwrap();
            let mut member = Member {
                network_id: snapshot.network.id.clone(),
                device_id: device_id.clone(),
                request: keys
                    .enrollment_request(None, kind, "test".parse().unwrap())
                    .unwrap(),
                kind: role,
                permissions: Permissions::Full,
                approved_by,
                independent_root: false,
                wg_verified: true,
                created_at: 1,
                sequence,
                expires_at: None,
                client: client.map(|name| name.parse().unwrap()),
                signed_by: device_id.clone(),
                signature: String::new(),
            };
            let (signer_keys, signer) = if device_id == snapshot.network.initial_admin {
                (keys, device_id.clone())
            } else {
                (&admin_keys, snapshot.network.initial_admin.clone())
            };
            member.sign(signer_keys, signer).unwrap();
            snapshot.members.push(member);
        }
        (snapshot, admin_keys)
    }

    fn revoke_server(snapshot: &RegistrySnapshot, keys: &LocalDeviceKeys) -> Revocation {
        Revocation::of(
            RevocationId::random().unwrap(),
            &snapshot.members[1],
            snapshot.network.initial_admin.clone(),
            Default::default(),
            2,
            3,
            keys,
            snapshot.network.initial_admin.clone(),
        )
        .unwrap()
    }

    fn placement(snapshot: &RegistrySnapshot) -> SharedRecord {
        SharedRecord {
            id: RequestId::random().unwrap(),
            address: RecordAddress {
                scope: DATABASE_SCOPE.parse().unwrap(),
                kind: RecordKind::Database,
                name: "test".to_string(),
            },
            revision: 1,
            issuer: snapshot.members[1].device_id.clone(),
            author: snapshot.network.initial_admin.clone(),
            value: None,
            plaintext: Some(PlainContent {
                value: "database placement".to_string(),
                expires_on: None,
            }),
            keys: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn returning_replica_catches_up_and_stale_replay_cannot_restore_access() {
        let dir = crate::private_tempdir();
        let a_path = dir.path().join("a.redb");
        let b_path = dir.path().join("b.redb");
        let (bootstrap, bootstrap_keys) = bootstrap();
        let mut a = RedbStore::open(
            Arc::new(Database::create(&a_path).unwrap()),
            &bootstrap,
            false,
        )
        .unwrap();
        let mut b = RedbStore::open(
            Arc::new(Database::create(&b_path).unwrap()),
            &bootstrap,
            false,
        )
        .unwrap();
        let record = placement(&bootstrap);
        a.append_record(&record).unwrap();
        b.merge_replica(a.replica_snapshot().unwrap()).unwrap();
        let stale = b.replica_snapshot().unwrap();
        let revocation = revoke_server(&bootstrap, &bootstrap_keys);
        assert!(
            stale
                .registry
                .effective_members(1)
                .unwrap()
                .contains_key(&revocation.target)
        );
        a.append_revocation(&revocation).unwrap();
        let deletion = SharedRecord {
            id: RequestId::random().unwrap(),
            revision: 2,
            plaintext: None,
            ..record
        };
        a.append_record(&deletion).unwrap();

        b.merge_replica(a.replica_snapshot().unwrap()).unwrap();
        drop(b);
        let mut b =
            RedbStore::open(Arc::new(Database::open(&b_path).unwrap()), &bootstrap, true).unwrap();
        b.merge_replica(stale).unwrap();
        let current = b.replica_snapshot().unwrap();
        assert_eq!(current, a.replica_snapshot().unwrap());
        assert_eq!(current.registry.revocations, vec![revocation.clone()]);
        assert!(
            !current
                .registry
                .effective_members(3)
                .unwrap()
                .contains_key(&revocation.target)
        );
        assert_eq!(current.shared.records, vec![deletion]);
    }

    #[test]
    fn conflicting_shared_record_preserves_the_replicated_denial() {
        let dir = crate::private_tempdir();
        let path = dir.path().join("test.redb");
        let (bootstrap, bootstrap_keys) = bootstrap();
        let mut store = RedbStore::open(
            Arc::new(Database::create(&path).unwrap()),
            &bootstrap,
            false,
        )
        .unwrap();
        store.append_record(&placement(&bootstrap)).unwrap();
        let original = store.replica_snapshot().unwrap();
        let mut conflicting = original.clone();
        let denial = revoke_server(&bootstrap, &bootstrap_keys);
        conflicting.registry.revocations.push(denial.clone());
        conflicting.shared.records[0]
            .plaintext
            .as_mut()
            .unwrap()
            .value = "other value".into();
        assert!(matches!(
            store.merge_replica(conflicting),
            Err(RuntimeError::Conflict("record operation"))
        ));
        drop(store);
        let mut store =
            RedbStore::open(Arc::new(Database::open(&path).unwrap()), &bootstrap, true).unwrap();
        let updated = store.replica_snapshot().unwrap();
        assert_eq!(updated.registry.revocations, vec![denial]);
        assert_eq!(updated.shared, original.shared);
    }

    #[test]
    fn ack_is_replaced_by_the_current_boot_and_stays_local() {
        let dir = crate::private_tempdir();
        let (bootstrap, bootstrap_keys) = bootstrap();
        let mut local = RedbStore::open(
            Arc::new(Database::create(dir.path().join("local.redb")).unwrap()),
            &bootstrap,
            false,
        )
        .unwrap();
        let mut peer = RedbStore::open(
            Arc::new(Database::create(dir.path().join("peer.redb")).unwrap()),
            &bootstrap,
            false,
        )
        .unwrap();
        let denial = revoke_server(&bootstrap, &bootstrap_keys);
        local.append_revocation(&denial).unwrap();
        let old = Ack {
            revocation: denial.id.clone(),
            server: bootstrap.members[1].device_id.clone(),
            boot: "22".repeat(16).parse().unwrap(),
        };
        let current = Ack {
            boot: "11".repeat(16).parse().unwrap(),
            ..old.clone()
        };
        local.append_ack(&old).unwrap();
        local.append_ack(&current).unwrap();
        let sent = local.replica_snapshot().unwrap();
        assert_eq!(sent.registry.acks, vec![current]);
        peer.merge_replica(sent).unwrap();
        let seen = peer.snapshot().unwrap();
        assert_eq!(seen.revocations, vec![denial]);
        assert!(seen.acks.is_empty());
    }
    #[test]
    fn replicated_conflicting_and_unsigned_records_are_quarantined_individually() {
        let dir = crate::private_tempdir();
        let (snapshot, admin_keys) = bootstrap();
        let mut store = RedbStore::open(
            Arc::new(Database::create(dir.path().join("quarantine.redb")).unwrap()),
            &snapshot,
            false,
        )
        .unwrap();
        let revocation = revoke_server(&snapshot, &admin_keys);
        let mut conflicting = snapshot.members[0].clone();
        conflicting.permissions = Permissions::Deploy(Default::default());
        conflicting
            .sign(&admin_keys, snapshot.network.initial_admin.clone())
            .unwrap();
        let mut unsigned = revocation.clone();
        unsigned.id = RevocationId::random().unwrap();
        unsigned.signature.clear();
        let mut wrong_signer = revocation.clone();
        wrong_signer.id = RevocationId::random().unwrap();
        wrong_signer
            .sign(
                &LocalDeviceKeys::generate().unwrap(),
                snapshot.network.initial_admin.clone(),
            )
            .unwrap();
        store
            .merge_replica_registry(RegistrySnapshot {
                network: snapshot.network.clone(),
                members: vec![conflicting],
                revocations: vec![unsigned, wrong_signer, revocation.clone()],
                acks: Vec::new(),
            })
            .unwrap();
        let merged = store.snapshot().unwrap();
        let mut expected = snapshot.members.clone();
        expected.sort_by(|left, right| left.device_id.cmp(&right.device_id));
        assert_eq!(merged.members, expected);
        assert_eq!(merged.revocations, vec![revocation]);
    }

    #[test]
    fn catch_up_checks_each_candidate_once_even_with_invalid_and_reordered_records() {
        use crate::registry::RECORD_CHECKS;
        let (snapshot, admin) = bootstrap();
        let mut accepted = RegistrySnapshot {
            network: snapshot.network.clone(),
            members: Vec::new(),
            revocations: Vec::new(),
            acks: Vec::new(),
        };
        let mut members = snapshot.members.clone();
        members.reverse();
        let mut invalid = members[0].clone();
        invalid.signature.clear();
        members.insert(0, invalid);
        let mut revocations: Vec<_> = (0..12).map(|_| revoke_server(&snapshot, &admin)).collect();
        let mut invalid = revocations[0].clone();
        invalid.signature.clear();
        revocations.insert(0, invalid);
        let candidates = members.len() + revocations.len();
        RECORD_CHECKS.set(0);
        extend_registry(&mut accepted, members, revocations).unwrap();
        assert_eq!(RECORD_CHECKS.get(), candidates);
        assert_eq!(accepted.members, snapshot.members);
        assert_eq!(accepted.revocations.len(), 12);
        accepted.validate().unwrap();

        // Replaying the same snapshot should only look up already accepted IDs.
        let repeated = accepted.clone();
        RECORD_CHECKS.set(0);
        extend_registry(&mut accepted, repeated.members, repeated.revocations).unwrap();
        assert_eq!(RECORD_CHECKS.get(), 0);
    }

    #[test]
    fn replicated_records_stay_sorted_and_dependent_records_are_retried() {
        let dir = crate::private_tempdir();
        let (snapshot, admin_keys) = bootstrap();
        let empty = RegistrySnapshot {
            network: snapshot.network.clone(),
            members: Vec::new(),
            revocations: Vec::new(),
            acks: Vec::new(),
        };
        let mut store = RedbStore::open(
            Arc::new(Database::create(dir.path().join("sorted.redb")).unwrap()),
            &empty,
            false,
        )
        .unwrap();
        let mut incoming = snapshot.clone();
        // The server record is signed by the initial admin, which sorts later.
        incoming.members.reverse();
        store.merge_replica_registry(incoming).unwrap();
        let mut expected = snapshot.clone();
        expected
            .members
            .sort_by(|left, right| left.device_id.cmp(&right.device_id));
        let merged = store.snapshot().unwrap();
        assert_eq!(merged.members, expected.members);
        assert_eq!(merged.revocations, expected.revocations);

        // ACK validation binary-searches the sorted member and revocation arrays.
        let revocation = revoke_server(&snapshot, &admin_keys);
        store.append_revocation(&revocation).unwrap();
        store
            .append_ack(&Ack {
                revocation: revocation.id.clone(),
                server: snapshot.members[1].device_id.clone(),
                boot: "11".repeat(16).parse().unwrap(),
            })
            .unwrap();
        assert_eq!(store.snapshot().unwrap().acks.len(), 1);
    }

    #[test]
    fn reopen_normalizes_previously_unsorted_replica_order() {
        let dir = crate::private_tempdir();
        let (mut snapshot, _) = bootstrap();
        snapshot
            .members
            .sort_by(|left, right| left.device_id.cmp(&right.device_id));
        let path = dir.path().join("reopen.redb");
        let db = Arc::new(Database::create(&path).unwrap());
        let store = RedbStore::open(db.clone(), &snapshot, false).unwrap();
        drop(store);
        let mut unsorted = snapshot.clone();
        unsorted.members.reverse();
        let shared = SharedSnapshot::empty(snapshot.network.id.clone());
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(RECORDS).unwrap();
            table
                .insert(REGISTRY, serde_json::to_vec(&unsorted).unwrap().as_slice())
                .unwrap();
            table
                .insert(SHARED, serde_json::to_vec(&shared).unwrap().as_slice())
                .unwrap();
        }
        tx.commit().unwrap();
        let mut reopened = RedbStore::open(db, &snapshot, true).unwrap();
        assert_eq!(reopened.snapshot().unwrap(), snapshot);
    }

    #[test]
    fn full_ack_budget_does_not_block_replicated_records() {
        let (snapshot, admin_keys) = bootstrap();
        let revocation = revoke_server(&snapshot, &admin_keys);
        let server = snapshot.members[1].device_id.clone();
        let acks = (0..(MAX_REGISTRY_ROWS - snapshot.members.len() - 1))
            .map(|_| Ack {
                revocation: revocation.id.clone(),
                server: server.clone(),
                boot: "11".repeat(16).parse().unwrap(),
            })
            .collect();
        let mut local = snapshot.clone();
        local.acks = acks;
        normalize_registry_order(&mut local);
        assert!(validate_registry(&local, &local.network).is_ok());
        let merged = merge_registry(
            &local,
            RegistrySnapshot {
                network: snapshot.network.clone(),
                members: Vec::new(),
                revocations: vec![revocation.clone()],
                acks: Vec::new(),
            },
        )
        .unwrap();
        assert!(merged.revocations.contains(&revocation));
        assert_eq!(merged.members, local.members);
        assert!(merged.acks.len() < local.acks.len());
        assert!(validate_registry(&merged, &merged.network).is_ok());
    }

    #[test]
    fn atomic_revocation_commit_rolls_back_both_sides_on_prepare_error() {
        let dir = crate::private_tempdir();
        let (snapshot, admin_keys) = bootstrap();
        let db = Arc::new(Database::create(dir.path().join("atomic.redb")).unwrap());
        let mut store = RedbStore::open(db.clone(), &snapshot, false).unwrap();
        let revocation = revoke_server(&snapshot, &admin_keys);
        let observed_payload = serde_json::to_string(&snapshot.members[0]).unwrap();
        let observed_table: TableDefinition<(&str, &str), &str> =
            TableDefinition::new("observed_probe");
        let mut prepare = |txn: &WriteTransaction| -> RuntimeResult<bool> {
            txn.open_table(observed_table)?.insert(
                ("member", snapshot.members[0].device_id.to_string().as_str()),
                observed_payload.as_str(),
            )?;
            Ok(true)
        };
        store
            .append_revocation_atomic(&db, &revocation, &mut prepare)
            .unwrap();
        let merged = store.snapshot().unwrap();
        assert_eq!(merged.revocations, vec![revocation.clone()]);
        let observed = db
            .begin_read()
            .unwrap()
            .open_table(observed_table)
            .unwrap()
            .get(("member", snapshot.members[0].device_id.to_string().as_str()))
            .unwrap()
            .is_some();
        assert!(observed);

        // A failure after journal preparation rolls back the observed row and
        // never changes the registry.
        let mut forged = revocation.clone();
        forged.id = RevocationId::random().unwrap();
        let mut prepare_ok = |txn: &WriteTransaction| -> RuntimeResult<bool> {
            txn.open_table(observed_table)?
                .insert(("member", "dummy"), "dummy")?;
            Ok(true)
        };
        assert!(
            store
                .append_revocation_atomic(&db, &forged, &mut prepare_ok)
                .is_err()
        );
        assert_eq!(store.snapshot().unwrap().revocations, vec![revocation]);
        assert!(
            db.begin_read()
                .unwrap()
                .open_table(observed_table)
                .unwrap()
                .get(("member", "dummy"))
                .unwrap()
                .is_none()
        );
    }
}
