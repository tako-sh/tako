//! Serialized native authorization and enrollment state. The parent owns TLS,
//! the clock, local-operator bootstrap, privileged reconciliation, and readiness.
use std::{collections::BTreeMap, fs::File, net::Ipv6Addr, path::Path, sync::Arc};

use redb::{Database, ReadableDatabase, ReadableTable};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

mod invitation;
mod journal;
mod platform;
mod shared;

use journal::{
    CONSUMED_NONCES, IDENTITY, INVITATIONS, OBSERVED_RECORDS, PENDING_ENTITLEMENTS,
    REVOCATION_NONCES, SHARED_OBSERVED, SHARED_OPERATION_IDS, SHARED_PUBLICATIONS, write,
};
pub use journal::{JournalSummary, verify_journal};

use crate::{
    Ack, Approval, BootId, DeviceId, DeviceKind, LocalDeviceKeys, Member, MemberKind,
    NetworkDescriptor, NetworkPublicProfile, PendingApprovalProfile, PendingWgChallenge,
    Permissions, RegistrySnapshot, RequestId, Revocation, RevocationId, ServerInfo, SshPublicKey,
    SshUser, WgChallenge, WgPublicKey,
    api::{
        ApproveRequest, ReplicaReply, RpcRequest, RpcResponse, RuntimeError, RuntimeResult,
        SignedRequest,
    },
    registry_store::{
        MAX_RECORD_BYTES, MAX_REGISTRY_BYTES, MAX_REGISTRY_ROWS, RedbStore, RegistryStore,
        ReplicaSnapshot, bound_projection, bounded_json_size, extend_registry,
        normalize_registry_order,
    },
};

#[derive(Clone, Debug)]
pub struct RuntimeLimits {
    pub max_pending: usize,
    pub max_challenges: usize,
    /// Each replay pool holds at most this many nonces. Revocations use a separate
    /// pool, and each signer gets at most ceil(max_replays / 16) in either pool.
    pub max_replays: usize,
    pub auth_window_seconds: u64,
    pub challenge_seconds: u64,
    pub entitlement_seconds: u64,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_pending: 1024,
            max_challenges: 256,
            max_replays: 20_000,
            auth_window_seconds: 120,
            challenge_seconds: 120,
            entitlement_seconds: 7 * 86400,
        }
    }
}

impl RuntimeLimits {
    fn validate(&self) -> RuntimeResult<()> {
        if self.max_pending == 0
            || self.max_pending > 10_000
            || self.max_challenges == 0
            || self.max_challenges > 4096
            || self.max_replays == 0
            || self.max_replays > 100_000
            || self.auth_window_seconds == 0
            || self.auth_window_seconds > 300
            || self.challenge_seconds == 0
            || self.challenge_seconds > 300
            || self.entitlement_seconds == 0
            || self.entitlement_seconds > 30 * 86400
        {
            return Err(RuntimeError::Invalid("runtime limits"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub network: NetworkDescriptor,
    pub server_id: DeviceId,
    pub boot_id: BootId,
    pub limits: RuntimeLimits,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entitlement {
    grant: ApproveRequest,
    approver: DeviceId,
    #[serde(default)]
    independent_root: bool,
    candidate: Option<Member>,
}

struct ChallengeState {
    pending_id: RequestId,
    expires_at: u64,
    proof: PendingWgChallenge,
}

enum RegistryOperation {
    Snapshot,
    Mutation,
}

/// Only the local writer may publish these changes, after authenticating
/// the caller. Replicas consume the resulting signed records as usual.
pub enum DirectoryChange<'a> {
    Retire(&'a DeviceId),
    Publish {
        record: &'a crate::shared::SharedRecord,
        storage: Option<&'a str>,
    },
}

pub type ConfirmChange = fn(&RuntimeConfig, DirectoryChange<'_>) -> RuntimeResult<()>;

pub struct ServerRuntime<S: RegistryStore> {
    confirm: ConfirmChange,
    store: S,
    keys: LocalDeviceKeys,
    config: RuntimeConfig,
    db: Arc<Database>,
    challenges: BTreeMap<RequestId, ChallengeState>,
    tunnel_leases: BTreeMap<DeviceId, crate::transport::Lease>,
    _lock: File,
}

pub struct HostDesiredState {
    pub private_key: Zeroizing<String>,
    pub address: Ipv6Addr,
    pub peers: Vec<HostPeer>,
    pub ssh_authorizations: Vec<SshAuthorization>,
    pub snapshot: RegistrySnapshot,
    pub tunnel_leases: BTreeMap<DeviceId, crate::transport::Lease>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPeer {
    pub device_id: DeviceId,
    pub public_key: WgPublicKey,
    pub allowed_ip: String,
    pub endpoint: Option<std::net::SocketAddr>,
    pub permissions: Permissions,
    pub tunnel_lease: crate::transport::Lease,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshAuthorization {
    pub device_id: DeviceId,
    pub user: SshUser,
    pub public_key: SshPublicKey,
}

impl ServerRuntime<RedbStore> {
    pub fn open_replica(
        bootstrap: &RegistrySnapshot,
        initialized: bool,
        keys: LocalDeviceKeys,
        config: RuntimeConfig,
        state_path: &Path,
        confirm: ConfirmChange,
    ) -> RuntimeResult<Self> {
        Self::open_with_store(keys, config, state_path, confirm, |db| {
            RedbStore::open(db.clone(), bootstrap, initialized)
        })
    }

    /// Recover the current committed directory even if the issuer died
    /// before projecting its own write or answering the client.
    pub fn merge_committed_records(
        &mut self,
        records: Vec<crate::shared::SharedRecord>,
    ) -> RuntimeResult<()> {
        self.store
            .merge_replica_shared(&crate::shared::SharedSnapshot {
                network: self.config.network.id.clone(),
                records,
            })
    }

    pub fn merge_replica(&mut self, incoming: ReplicaSnapshot) -> RuntimeResult<()> {
        self.store.merge_replica_registry(incoming.registry)?;
        self.store.merge_replica_shared(&incoming.shared)
    }

    pub fn merge_replica_denials(
        &mut self,
        revocations: Vec<Revocation>,
        members: Vec<Member>,
    ) -> RuntimeResult<()> {
        let local = self.store.snapshot()?;
        let mut merged_members = local.members;
        for member in members {
            if let Some(existing) = merged_members
                .iter()
                .find(|existing| existing.device_id == member.device_id)
            {
                if existing != &member {
                    return Err(RuntimeError::Conflict("member"));
                }
            } else {
                merged_members.push(member);
            }
        }
        let incoming = RegistrySnapshot {
            network: self.config.network.clone(),
            members: merged_members,
            revocations: revocations.clone(),
            acks: Vec::new(),
        };
        incoming.validate()?;
        let member = incoming
            .members
            .iter()
            .find(|member| member.device_id == self.config.server_id)
            .ok_or(RuntimeError::Denied)?;
        if incoming.revocations.is_empty()
            || incoming.approval_denials(member, u64::MAX)?.len() != incoming.revocations.len()
        {
            return Err(RuntimeError::Invalid("unexpected peer denial"));
        }
        self.merge_replica(ReplicaSnapshot {
            registry: incoming,
            shared: crate::shared::SharedSnapshot::empty(self.config.network.id.clone()),
        })?;
        let applied = self.store.snapshot()?;
        if !revocations
            .iter()
            .all(|revocation| applied.revocations.contains(revocation))
        {
            return Err(RuntimeError::Invalid("peer denial not applied"));
        }
        Ok(())
    }
}

impl<S: RegistryStore> ServerRuntime<S> {
    /// `state_path` must be inside a protected, owner-only server state directory.
    /// Keep this runtime on a blocking worker; its process lock lasts until drop.
    ///
    /// `state_path` names the journal by its stem: the runtime keeps a redb
    /// journal at `<stem>.redb` and locks `<stem>.runtime-lock`.
    pub fn open(
        store: S,
        keys: LocalDeviceKeys,
        config: RuntimeConfig,
        state_path: &Path,
        confirm: ConfirmChange,
    ) -> RuntimeResult<Self> {
        Self::open_with_store(keys, config, state_path, confirm, |_| Ok(store))
    }

    fn open_with_store(
        keys: LocalDeviceKeys,
        config: RuntimeConfig,
        state_path: &Path,
        confirm: ConfirmChange,
        build_store: impl FnOnce(&Arc<Database>) -> RuntimeResult<S>,
    ) -> RuntimeResult<Self> {
        config.limits.validate()?;
        if keys.device_id(&config.network.id, DeviceKind::Server)? != config.server_id {
            return Err(RuntimeError::Invalid("server keys do not match config"));
        }
        let lock = journal::private_options()
            .create(true)
            .truncate(false)
            .open(state_path.with_extension("runtime-lock"))?;
        lock.try_lock()
            .map_err(|_| RuntimeError::Invalid("runtime database already in use"))?;
        let db = Arc::new(journal::open(
            state_path,
            &journal::Identity {
                network: serde_json::to_string(&config.network)?,
                server: config.server_id.to_string(),
                auth_window: journal_time(config.limits.auth_window_seconds)?,
            },
        )?);
        let store = build_store(&db)?;
        let mut runtime = Self {
            confirm,
            store,
            keys,
            config,
            db,
            challenges: BTreeMap::new(),
            tunnel_leases: BTreeMap::new(),
            _lock: lock,
        };
        runtime.snapshot()?;
        Ok(runtime)
    }

    pub fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
        self.with_registry(RegistryOperation::Snapshot, |runtime| {
            let snapshot = runtime.store.snapshot()?;
            runtime.observe(snapshot)
        })
    }

    fn with_registry<T>(
        &mut self,
        _operation: RegistryOperation,
        action: impl FnOnce(&mut Self) -> RuntimeResult<T>,
    ) -> RuntimeResult<T> {
        action(self)
    }

    fn observe(&mut self, snapshot: RegistrySnapshot) -> RuntimeResult<RegistrySnapshot> {
        if snapshot.network != self.config.network {
            return Err(RuntimeError::Conflict("network descriptor"));
        }
        // One write transaction: conflicting or invalid incoming records are
        // quarantined individually while accepted records and unrelated state
        // remain usable. An unchanged journal needs no durable commit.
        let txn = write(&self.db)?;
        let (changed, mut snapshot) = observe_records(&txn, snapshot, &self.config.network)?;
        bound_projection(&mut snapshot)?;
        validate_snapshot(&snapshot, &self.config.network)?;
        if changed {
            txn.commit()?;
        }
        Ok(snapshot)
    }

    /// Atomically observes the denial and revalidates its authority against the
    /// merged journal before appending it to the registry store. The journal
    /// preparation and store append share one transaction when the store uses
    /// the runtime database, otherwise the store append commits first.
    fn commit_revocation(
        &mut self,
        observed: RegistrySnapshot,
        revocation: &Revocation,
        by: &DeviceId,
        now: u64,
    ) -> RuntimeResult<()> {
        let network = self.config.network.clone();
        let mut prepare = |txn: &redb::WriteTransaction| -> RuntimeResult<bool> {
            let (changed, mut merged) = observe_records(txn, observed.clone(), &network)?;
            bound_projection(&mut merged)?;
            validate_snapshot(&merged, &network)?;
            merged.confirm_revocation(revocation, by, now)?;
            Ok(changed)
        };
        self.store
            .append_revocation_atomic(&self.db, revocation, &mut prepare)
    }

    /// Durably records `now` as the latest time seen, refusing a clock that
    /// moved backwards past it.
    fn advance_clock(&self, now: u64) -> RuntimeResult<()> {
        let now = journal_time(now)?;
        let txn = write(&self.db)?;
        {
            let mut identity = txn.open_table(IDENTITY)?;
            let stored = identity.get(())?.map(|row| {
                let (network, server, last_time, auth_window) = row.value();
                (
                    network.to_owned(),
                    server.to_owned(),
                    last_time,
                    auth_window,
                )
            });
            let Some((network, server, last_time, auth_window)) = stored else {
                return Err(RuntimeError::Invalid("server clock moved backwards"));
            };
            if last_time > now {
                return Err(RuntimeError::Invalid("server clock moved backwards"));
            }
            if last_time == now {
                return Ok(());
            }
            identity.insert((), (network.as_str(), server.as_str(), now, auth_window))?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn handle(
        &mut self,
        signed: SignedRequest,
        method: &str,
        path: &str,
        now: u64,
    ) -> RuntimeResult<RpcResponse> {
        signed.check_size()?;
        if signed.network_id != self.config.network.id
            || signed.server_id != self.config.server_id
            || method != "POST"
            || path != signed.request.path()
            || now > i64::MAX as u64 - 600
            || signed.timestamp.abs_diff(now) > self.config.limits.auth_window_seconds
        {
            return Err(RuntimeError::Authentication);
        }
        // Reject invalid signatures and unknown signers before loading or
        // validating the full snapshot. This keeps unauthenticated traffic from
        // driving snapshot validation or journal observation.
        self.preauthenticate(&signed, now)?;
        self.advance_clock(now)?;
        let snapshot = self.snapshot()?;
        // Re-publication of a durable denial needs identity proof, not restored
        // effective authority. It can only publish the exact stored record.
        if let RpcRequest::Revoke { id, target } = &signed.request
            && let Some(previous) = snapshot.revocations.iter().find(|r| &r.id == id)
        {
            if previous.by != signed.signer || &previous.target != target {
                return Err(RuntimeError::Conflict("revocation ID"));
            }
            let member = snapshot
                .members
                .iter()
                .find(|m| m.device_id == signed.signer)
                .ok_or(RuntimeError::Denied)?;
            signed.verify(&member.request)?;
            if !member.wg_verified || !member.permissions.is_full() {
                return Err(RuntimeError::Denied);
            }
            self.consume_nonce(&signed, now)?;
            return Ok(RpcResponse::Revoked(
                self.republish_revocation(&previous.id)?,
            ));
        }
        self.require_server(&snapshot, now)?;
        // A returning server may still believe its pre-outage grant is valid.
        // Authenticate its historical identity to return only its own denials.
        if matches!(signed.request, RpcRequest::Replicate { .. })
            && !snapshot
                .effective_members(now)?
                .contains_key(&signed.signer)
            && let Some(member) = snapshot.members.iter().find(|member| {
                member.device_id == signed.signer
                    && member.wg_verified
                    && matches!(member.kind, MemberKind::Server(_))
                    && member.permissions.is_full()
            })
        {
            signed.verify(&member.request)?;
            let revocations = snapshot.approval_denials(member, now)?;
            if !revocations.is_empty() {
                self.consume_nonce(&signed, now)?;
                let members = denial_members(&snapshot, &revocations);
                return Ok(RpcResponse::Replica(ReplicaReply::Denied {
                    revocations,
                    members,
                }));
            }
        }
        if let RpcRequest::JoinPlatform(request) = &signed.request {
            let claims = self.platform_claims(&signed, now)?;
            self.consume_nonce(&signed, now)?;
            // Never allow an applicant to choose a conflicting client name.
            let client = format!("platform-{}", &signed.signer.to_string()[..32]).parse()?;
            let grant = ApproveRequest {
                pending_id: request.request_id.clone(),
                request: (**request).clone(),
                kind: MemberKind::Laptop,
                client: Some(client),
                permissions: Permissions::Platform {
                    workspace: claims.workspace,
                    member: claims.member,
                },
                expires_at: claims.expires,
                member_expires_at: None,
            };
            return self.approve_pending(grant, self.config.server_id.clone(), snapshot, now);
        }
        let mut access = None;
        let defer_nonce = matches!(&signed.request, RpcRequest::ClaimInvitation(_));
        let entitlement = match &signed.request {
            RpcRequest::ClaimInvitation(claim) => {
                if claim.request.device_id_for(&self.config.network.id)? != signed.signer {
                    return Err(RuntimeError::Authentication);
                }
                // Request proof, invitation lookup, and token verification happen
                // before a nonce is consumed in `claim_invitation`.
                None
            }
            RpcRequest::Begin { pending_id } | RpcRequest::Complete { pending_id, .. } => {
                let entitlement = self.pending(pending_id, now)?;
                if entitlement
                    .grant
                    .request
                    .device_id_for(&self.config.network.id)?
                    != signed.signer
                {
                    return Err(RuntimeError::Authentication);
                }
                signed.verify(&entitlement.grant.request)?;
                Some(entitlement)
            }
            _ => {
                let effective = snapshot.effective_members(now)?;
                let member = effective.get(&signed.signer).ok_or(RuntimeError::Denied)?;
                signed.verify(&member.request)?;
                access = self.platform_access(&signed, &member.permissions, now)?;
                if matches!(
                    signed.request,
                    RpcRequest::ConfigurePlatform { .. }
                        | RpcRequest::Approve(_)
                        | RpcRequest::AttestPairing { .. }
                        | RpcRequest::CreateInvitation(_)
                        | RpcRequest::Revoke { .. }
                        | RpcRequest::WireguardKey { .. }
                ) && !member.permissions.is_full()
                {
                    return Err(RuntimeError::Denied);
                }
                if matches!(signed.request, RpcRequest::Replicate { .. })
                    && (!member.permissions.is_full()
                        || !matches!(member.kind, MemberKind::Server(_)))
                {
                    return Err(RuntimeError::Denied);
                }
                None
            }
        };
        if !defer_nonce {
            self.consume_nonce(&signed, now)?;
        }
        self.challenges
            .retain(|_, challenge| challenge.expires_at > now);
        let claim_signer = signed.signer.clone();
        let claim_nonce = signed.nonce.clone();
        let claim_timestamp = signed.timestamp;
        match signed.request {
            RpcRequest::JoinPlatform(_) => Err(RuntimeError::Denied),
            RpcRequest::ConfigurePlatform { trust } => self.configure_platform(trust),
            RpcRequest::WireguardKey { generation } => {
                self.prune_tunnel_leases(&snapshot, now)?;
                let members = snapshot.effective_members(now)?;
                let member = members.get(&signed.signer).ok_or(RuntimeError::Denied)?;
                // A single initiator per server pair prevents simultaneous
                // rotations from installing different keys at the two ends.
                if signed.signer == self.config.server_id
                    || (matches!(member.kind, MemberKind::Server(_))
                        && signed.signer >= self.config.server_id)
                {
                    return Err(RuntimeError::Denied);
                }
                let existing = self
                    .tunnel_leases
                    .get(&signed.signer)
                    .filter(|lease| lease.generation == generation && lease.valid(now));
                let lease = match existing {
                    Some(lease) => lease.clone(),
                    None => {
                        if self.tunnel_leases.len() >= 256
                            && !self.tunnel_leases.contains_key(&signed.signer)
                        {
                            return Err(RuntimeError::Capacity("tunnel leases"));
                        }
                        let local = members
                            .get(&self.config.server_id)
                            .ok_or(RuntimeError::Denied)?;
                        let expiry = member.expires_at.into_iter().chain(local.expires_at).min();
                        crate::transport::Lease::issue(generation, now, expiry)?
                    }
                };
                let sealed = lease.seal(
                    &self.config.network.id,
                    &self.config.server_id,
                    &signed.signer,
                    &member.request.encryption_public_key,
                )?;
                self.tunnel_leases.insert(signed.signer, lease);
                Ok(RpcResponse::WireguardKey(sealed))
            }
            RpcRequest::Authorize { ref action } => {
                action.validate()?;
                let permissions = if let Some(access) = access {
                    // Unscoped probes still go through the native command policy.
                    if access.deploy.is_empty()
                        || action.scope().is_some_and(|s| !access.deploy.contains(s))
                    {
                        return Err(RuntimeError::Denied);
                    }
                    access.permissions()
                } else {
                    snapshot.permissions(&signed.signer, now)?.clone()
                };
                Ok(RpcResponse::Authorized {
                    signer: signed.signer,
                    permissions,
                    action: action.clone(),
                })
            }
            RpcRequest::CreateInvitation(grant) => {
                self.create_invitation(*grant, signed.signer, snapshot, now)
            }
            RpcRequest::ClaimInvitation(claim) => self.claim_invitation(
                *claim,
                &claim_signer,
                &claim_nonce,
                claim_timestamp,
                snapshot,
                now,
            ),
            RpcRequest::Snapshot => Ok(RpcResponse::Snapshot(snapshot)),
            RpcRequest::Replicate { known } => {
                let state = ReplicaSnapshot {
                    registry: RegistrySnapshot {
                        acks: Vec::new(),
                        ..snapshot
                    },
                    shared: self.store.shared_snapshot()?,
                };
                let digest = ReplicaReply::digest(&state)?;
                Ok(RpcResponse::Replica(ReplicaReply::State {
                    digest,
                    state: (known != Some(digest)).then_some(state),
                    lease: None,
                }))
            }
            RpcRequest::AttestPairing { device, binding } => {
                let effective = snapshot.effective_members(now)?;
                if !effective.get(&device).is_some_and(|member| {
                    matches!(&member.kind, MemberKind::Server(_)) && member.permissions.is_full()
                }) {
                    return Err(RuntimeError::Denied);
                }
                let signature =
                    crate::pairing::attest(&self.keys, &device, &binding, &snapshot, now)?;
                Ok(RpcResponse::PairingAttested {
                    snapshot,
                    signature,
                })
            }
            RpcRequest::PullRecords { scope } => self.pull_records(
                &signed.signer,
                scope.as_ref(),
                &snapshot,
                now,
                access.as_ref(),
            ),
            RpcRequest::PublishRecord(mutation) => {
                self.publish_record(*mutation, &signed.signer, &snapshot, now, access.as_ref())
            }
            RpcRequest::Approve(grant) => {
                self.approve_pending(*grant, signed.signer, snapshot, now)
            }
            RpcRequest::Begin { pending_id } => self.begin(
                pending_id,
                entitlement.ok_or(RuntimeError::PendingUnavailable)?,
                snapshot,
                now,
            ),
            RpcRequest::Complete {
                pending_id,
                challenge_id,
                proof,
            } => self.complete(
                pending_id,
                challenge_id,
                proof,
                entitlement.ok_or(RuntimeError::PendingUnavailable)?,
                snapshot,
                now,
            ),
            RpcRequest::Revoke { id, target } => {
                let revocation = snapshot.plan_revocation(
                    id,
                    &signed.signer,
                    &target,
                    now,
                    &self.keys,
                    self.config.server_id.clone(),
                )?;
                if revocation.captured_servers.contains(&target)
                    && !snapshot.revocations.contains(&revocation)
                {
                    (self.confirm)(&self.config, DirectoryChange::Retire(&target))?;
                }
                let mut observed = snapshot;
                if !observed.revocations.contains(&revocation) {
                    observed.revocations.push(revocation.clone());
                }
                self.with_registry(RegistryOperation::Mutation, |runtime| {
                    runtime.commit_revocation(observed, &revocation, &signed.signer, now)
                })?;
                Ok(RpcResponse::Revoked(revocation))
            }
        }
    }

    /// Bounded, cheap pre-authentication before full snapshot validation.
    /// Known identities verify the request signature here; invitation and
    /// pending flows use their self-contained or durable key material.
    fn preauthenticate(&mut self, signed: &SignedRequest, now: u64) -> RuntimeResult<()> {
        match &signed.request {
            RpcRequest::JoinPlatform(request) => {
                self.platform_claims(signed, now)?;
                if request.kind != DeviceKind::Laptop
                    || request.network_id.as_ref() != Some(&self.config.network.id)
                    || request.device_id_for(&self.config.network.id)? != signed.signer
                {
                    return Err(RuntimeError::Denied);
                }
                signed.verify(request)?;
            }
            RpcRequest::ClaimInvitation(claim) => {
                // Cheap bounded invitation lookup/token check before any proof
                // verification or snapshot work.
                self.verify_claim_token(&claim.id, &claim.token, now)?;
                if claim.request.device_id_for(&self.config.network.id)? != signed.signer {
                    return Err(RuntimeError::Authentication);
                }
                signed.verify(&claim.request)?;
            }
            RpcRequest::Begin { pending_id } | RpcRequest::Complete { pending_id, .. } => {
                let entitlement = self.pending(pending_id, now)?;
                if entitlement
                    .grant
                    .request
                    .device_id_for(&self.config.network.id)?
                    != signed.signer
                {
                    return Err(RuntimeError::Authentication);
                }
                signed.verify(&entitlement.grant.request)?;
            }
            _ => {
                let request = self
                    .lookup_member_request(&signed.signer)?
                    .ok_or(RuntimeError::Denied)?;
                signed.verify(&request)?;
            }
        }
        Ok(())
    }

    /// Reads only the signer's durable member record, never validating the
    /// whole registry snapshot for unauthenticated requests.
    fn lookup_member_request(
        &mut self,
        signer: &DeviceId,
    ) -> RuntimeResult<Option<crate::EnrollmentRequest>> {
        let snapshot = self.store.snapshot()?;
        if snapshot.members.len() + snapshot.revocations.len() + snapshot.acks.len() + 1
            > MAX_REGISTRY_ROWS
        {
            return Err(RuntimeError::Capacity("registry snapshot"));
        }
        if let Some(member) = snapshot
            .members
            .iter()
            .find(|member| &member.device_id == signer && member.wg_verified)
        {
            return Ok(Some(member.request.clone()));
        }
        let txn = self.db.begin_read()?;
        let observed = txn.open_table(OBSERVED_RECORDS)?;
        let Some(row) = observed.get(("member", signer.to_string().as_str()))? else {
            return Ok(None);
        };
        let payload = row.value();
        if payload.len() > MAX_RECORD_BYTES {
            return Err(RuntimeError::Capacity("observed registry record"));
        }
        let member: Member = serde_json::from_str(payload)?;
        if member.device_id != *signer || !member.wg_verified {
            return Ok(None);
        }
        Ok(Some(member.request))
    }

    fn require_server(&self, snapshot: &RegistrySnapshot, now: u64) -> RuntimeResult<()> {
        let effective = snapshot.effective_members(now)?;
        if !effective.get(&self.config.server_id).is_some_and(|member| {
            matches!(member.kind, MemberKind::Server(_)) && member.permissions.is_full()
        }) {
            return Err(RuntimeError::Denied);
        }
        Ok(())
    }

    /// One write transaction: expired nonces are collected, then this nonce
    /// is checked against both pools and recorded, or nothing changes.
    fn consume_nonce(&mut self, signed: &SignedRequest, now: u64) -> RuntimeResult<()> {
        self.consume_nonce_parts(
            &signed.signer,
            &signed.nonce,
            signed.timestamp,
            matches!(&signed.request, RpcRequest::Revoke { .. }),
            now,
        )
    }

    fn consume_nonce_parts(
        &mut self,
        signer_id: &DeviceId,
        nonce_id: &RequestId,
        timestamp: u64,
        is_revoke: bool,
        now: u64,
    ) -> RuntimeResult<()> {
        let now = journal_time(now)?;
        let expires = journal_time(timestamp + self.config.limits.auth_window_seconds)?;
        let signer = signer_id.to_string();
        let nonce = nonce_id.to_string();
        let txn = write(&self.db)?;
        CONSUMED_NONCES.purge_before(&txn, now)?;
        REVOCATION_NONCES.purge_before(&txn, now)?;
        if CONSUMED_NONCES.contains(&txn, &signer, &nonce)?
            || REVOCATION_NONCES.contains(&txn, &signer, &nonce)?
        {
            return Err(RuntimeError::Replay);
        }
        let pool = if is_revoke {
            REVOCATION_NONCES
        } else {
            CONSUMED_NONCES
        };
        let (count, principal) = pool.counts(&txn, &signer)?;
        let principal_limit = self.config.limits.max_replays.div_ceil(16);
        if count >= self.config.limits.max_replays as u64 || principal >= principal_limit as u64 {
            return Err(RuntimeError::Capacity("replays"));
        }
        pool.insert(&txn, &signer, &nonce, expires)?;
        PENDING_ENTITLEMENTS.purge_through(&txn, now)?;
        txn.commit()?;
        Ok(())
    }

    fn pending(&self, id: &RequestId, now: u64) -> RuntimeResult<Entitlement> {
        let now = journal_time(now)?;
        let payload = PENDING_ENTITLEMENTS
            .get(&self.db, &id.to_string())?
            .and_then(|(expires, payload)| (expires > now).then_some(payload))
            .ok_or(RuntimeError::PendingUnavailable)?;
        if payload.len() > MAX_RECORD_BYTES * 2 {
            return Err(RuntimeError::Capacity("pending record"));
        }
        Ok(serde_json::from_str(&payload)?)
    }

    fn approve_pending(
        &mut self,
        grant: ApproveRequest,
        approver: DeviceId,
        snapshot: RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<RpcResponse> {
        self.approve_pending_with_authority(grant, approver, false, snapshot, now)
    }

    fn approve_pending_with_authority(
        &mut self,
        grant: ApproveRequest,
        approver: DeviceId,
        independent_root: bool,
        snapshot: RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<RpcResponse> {
        let entitlement = Entitlement {
            grant,
            approver,
            independent_root,
            candidate: None,
        };
        self.check_grant(&entitlement, &snapshot, now)?;
        if entitlement.grant.expires_at - now > self.config.limits.entitlement_seconds {
            return Err(RuntimeError::Invalid(
                "entitlement exceeds maximum lifetime",
            ));
        }
        let pins = server_pins(&snapshot, now)?;
        if !pins
            .get(&self.config.server_id)
            .is_some_and(|s| s.https_certificate_pem.is_some())
        {
            return Err(RuntimeError::Invalid(
                "issuer requires a public HTTPS certificate",
            ));
        }
        let existing =
            PENDING_ENTITLEMENTS.get(&self.db, &entitlement.grant.pending_id.to_string())?;
        if let Some((_, existing)) = existing {
            let previous: Entitlement = serde_json::from_str(&existing)?;
            if previous.grant != entitlement.grant
                || previous.approver != entitlement.approver
                || previous.independent_root != entitlement.independent_root
            {
                return Err(RuntimeError::Conflict("pending ID"));
            }
        } else {
            self.save_pending(&entitlement, Some(self.config.limits.max_pending))?;
        }
        Ok(RpcResponse::Pending(PendingApprovalProfile {
            request: entitlement.grant.request,
            pending_id: entitlement.grant.pending_id,
            issuer: self.config.server_id.clone(),
            expires_at: entitlement.grant.expires_at,
            trusted_servers: pins,
            snapshot,
        }))
    }

    /// Saves the entitlement; an existing row keeps its original expiry. A new
    /// row is refused once `capacity` rows exist.
    fn save_pending(
        &self,
        entitlement: &Entitlement,
        capacity: Option<usize>,
    ) -> RuntimeResult<()> {
        let payload = serde_json::to_string(entitlement)?;
        if payload.len() > MAX_RECORD_BYTES * 2 {
            return Err(RuntimeError::Capacity("pending record"));
        }
        let txn = write(&self.db)?;
        if let Some(max) = capacity
            && PENDING_ENTITLEMENTS.count(&txn)? >= max as u64
        {
            return Err(RuntimeError::Capacity("pending entitlements"));
        }
        PENDING_ENTITLEMENTS.put(
            &txn,
            &entitlement.grant.pending_id.to_string(),
            journal_time(entitlement.grant.expires_at)?,
            &payload,
        )?;
        txn.commit()?;
        Ok(())
    }

    fn check_grant(
        &self,
        entitlement: &Entitlement,
        snapshot: &RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<()> {
        let grant = &entitlement.grant;
        grant.request.verify()?;
        grant.permissions.validate()?;
        let id = grant.request.device_id_for(&self.config.network.id)?;
        if grant.kind.device_kind() != grant.request.kind || id == entitlement.approver {
            return Err(RuntimeError::Invalid("grant kind or self-approval"));
        }
        if now >= grant.expires_at
            || grant.expires_at > i64::MAX as u64
            || grant
                .request
                .expires_at
                .is_some_and(|e| e <= now || grant.expires_at > e)
            || grant.member_expires_at.is_some_and(|e| e <= now)
        {
            return Err(RuntimeError::PendingUnavailable);
        }
        if let MemberKind::Server(info) = &grant.kind {
            info.validate()?;
        }
        if matches!(grant.kind, MemberKind::Laptop) != grant.client.is_some() {
            return Err(RuntimeError::Invalid(
                "clients need a name; servers have none",
            ));
        }
        if entitlement.independent_root {
            // This bit only comes from a durable invitation minted by the
            // authenticated local host operator, never from a public request.
            if entitlement.approver != self.config.server_id
                || !matches!(grant.kind, MemberKind::Laptop)
                || !grant.permissions.is_full()
            {
                return Err(RuntimeError::Denied);
            }
            self.require_server(snapshot, now)?;
        } else {
            let effective = snapshot.effective_members(now)?;
            let parent = effective
                .get(&entitlement.approver)
                .ok_or(RuntimeError::Denied)?;
            if !parent.permissions.can_delegate(&grant.permissions)
                || parent
                    .expires_at
                    .is_some_and(|e| grant.member_expires_at.is_none_or(|child| child > e))
            {
                return Err(RuntimeError::Denied);
            }
        }
        let wg_fingerprint = grant.request.wg_public_key.fingerprint();
        let ssh_fingerprint = grant.request.ssh_public_key.fingerprint()?;
        if snapshot.revocations.iter().any(|revocation| {
            revocation.target == id
                || revocation.wg_fingerprint == wg_fingerprint
                || revocation.ssh_fingerprint == ssh_fingerprint
        }) {
            return Err(RuntimeError::Denied);
        }
        Ok(())
    }

    fn active_profile(
        &self,
        entitlement: &Entitlement,
        snapshot: &RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<Option<NetworkPublicProfile>> {
        let Some(candidate) = &entitlement.candidate else {
            return Ok(None);
        };
        let Some(existing) = snapshot
            .members
            .iter()
            .find(|m| m.device_id == candidate.device_id)
        else {
            return Ok(None);
        };
        if existing != candidate {
            return Err(RuntimeError::Conflict("activated member"));
        }
        if !snapshot
            .effective_members(now)?
            .contains_key(&candidate.device_id)
        {
            return Err(RuntimeError::Denied);
        }
        Ok(Some(NetworkPublicProfile {
            request: entitlement.grant.request.clone(),
            trusted_servers: server_pins(snapshot, now)?,
            snapshot: snapshot.clone(),
        }))
    }

    fn begin(
        &mut self,
        pending_id: RequestId,
        entitlement: Entitlement,
        snapshot: RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<RpcResponse> {
        self.check_grant(&entitlement, &snapshot, now)?;
        if let Some(profile) = self.active_profile(&entitlement, &snapshot, now)? {
            return Ok(RpcResponse::Active(profile));
        }
        self.challenges
            .retain(|_, state| state.pending_id != pending_id);
        if self.challenges.len() >= self.config.limits.max_challenges {
            return Err(RuntimeError::Capacity("WG challenges"));
        }
        let expires =
            (now + self.config.limits.challenge_seconds).min(entitlement.grant.expires_at);
        let (challenge, proof) = WgChallenge::begin(
            &entitlement.grant.request,
            self.config.network.id.clone(),
            now,
            expires,
        )?;
        let challenge_id = RequestId::random()?;
        self.challenges.insert(
            challenge_id.clone(),
            ChallengeState {
                pending_id,
                expires_at: expires,
                proof,
            },
        );
        Ok(RpcResponse::Challenge {
            challenge_id,
            challenge,
        })
    }

    fn complete(
        &mut self,
        pending_id: RequestId,
        challenge_id: RequestId,
        proof: crate::WgProof,
        mut entitlement: Entitlement,
        snapshot: RegistrySnapshot,
        now: u64,
    ) -> RuntimeResult<RpcResponse> {
        self.check_grant(&entitlement, &snapshot, now)?;
        if let Some(profile) = self.active_profile(&entitlement, &snapshot, now)? {
            return Ok(RpcResponse::Active(profile));
        }
        // Check ownership before consuming another applicant's challenge.
        let state = self
            .challenges
            .get(&challenge_id)
            .ok_or(RuntimeError::ChallengeUnavailable)?;
        if state.pending_id != pending_id {
            return Err(RuntimeError::ChallengeUnavailable);
        }
        let state = self
            .challenges
            .remove(&challenge_id)
            .ok_or(RuntimeError::ChallengeUnavailable)?;
        let verified = state.proof.verify(&proof, now)?;
        let candidate = if let Some(previous) = &entitlement.candidate {
            let expected_approver = if entitlement.independent_root {
                None
            } else {
                Some(entitlement.approver.clone())
            };
            let signer = snapshot
                .members
                .iter()
                .find(|member| member.device_id == self.config.server_id && member.wg_verified)
                .ok_or(RuntimeError::Invalid("activation journal"))?;
            if previous.request != entitlement.grant.request
                || previous.kind != entitlement.grant.kind
                || previous.permissions != entitlement.grant.permissions
                || previous.approved_by != expected_approver
                || previous.independent_root != entitlement.independent_root
                || previous.expires_at != entitlement.grant.member_expires_at
                || previous.client != entitlement.grant.client
                || previous.signed_by != self.config.server_id
            {
                return Err(RuntimeError::Conflict("activation journal"));
            }
            previous.verify_signature(&signer.request)?;
            snapshot.confirm_retained_candidate(previous, now, entitlement.independent_root)?;
            previous.clone()
        } else {
            let approval = Approval {
                kind: entitlement.grant.kind.clone(),
                permissions: entitlement.grant.permissions.clone(),
                approved_by: if entitlement.independent_root {
                    None
                } else {
                    Some(entitlement.approver.clone())
                },
                independent_root: entitlement.independent_root,
                created_at: now,
                expires_at: entitlement.grant.member_expires_at,
                client: entitlement.grant.client.clone(),
            };
            if entitlement.independent_root {
                snapshot.approve_independent_root(
                    verified,
                    approval,
                    &self.keys,
                    self.config.server_id.clone(),
                )?
            } else {
                snapshot.approve(
                    verified,
                    approval,
                    &self.keys,
                    self.config.server_id.clone(),
                )?
            }
        };
        // The durable journal commit precedes the remote write. An uncertain
        // HTTP outcome can therefore only retry this exact immutable admission.
        entitlement.candidate = Some(candidate.clone());
        self.save_pending(&entitlement, None)?;
        self.with_registry(RegistryOperation::Mutation, |runtime| {
            runtime.store.append_member(&candidate)
        })?;
        let updated = self.snapshot()?;
        self.require_server(&updated, now)?;
        self.check_grant(&entitlement, &updated, now)?;
        let profile = self
            .active_profile(&entitlement, &updated, now)?
            .ok_or(RuntimeError::Invalid("admission absent after write"))?;
        Ok(RpcResponse::Active(profile))
    }

    /// Trusted local reconciliation only. Publish one exact durable denial without
    /// granting current authority or consuming an administrator's nonce. Reads
    /// only the local denial; store-specific write guards still apply. Never starts
    /// storage or clears a latched registry failure.
    /// Success confirms the store append only, never dissemination or enforcement.
    /// An error leaves the denial recorded and publication unconfirmed; retry the
    /// same ID after storage recovery. Unknown IDs cannot create revocations.
    pub fn republish_revocation(&mut self, id: &RevocationId) -> RuntimeResult<Revocation> {
        self.with_registry(RegistryOperation::Mutation, |runtime| {
            let payload = runtime
                .db
                .begin_read()?
                .open_table(OBSERVED_RECORDS)?
                .get(("revocation", id.to_string().as_str()))?
                .map(|row| row.value().to_owned())
                .ok_or(RuntimeError::Invalid("revocation is not recorded"))?;
            if payload.len() > MAX_REGISTRY_BYTES {
                return Err(RuntimeError::Capacity("observed registry"));
            }
            let revocation: Revocation = serde_json::from_str(&payload)?;
            if &revocation.id != id {
                return Err(RuntimeError::Conflict("recorded revocation ID"));
            }
            runtime.store.append_revocation(&revocation)?;
            Ok(revocation)
        })
    }

    /// On any error the parent must remove peers and SSH grants and withdraw readiness.
    pub fn desired_host_state(&mut self, now: u64) -> RuntimeResult<HostDesiredState> {
        self.advance_clock(now)?;
        let snapshot = self.snapshot()?;
        self.prune_tunnel_leases(&snapshot, now)?;
        let serving = self.require_server(&snapshot, now).is_ok();
        let mut peers = Vec::new();
        let mut ssh_authorizations = Vec::new();
        for (id, member) in snapshot.effective_members(now)? {
            if !serving || id == self.config.server_id {
                continue;
            }
            // Deploy clients manage over pinned HTTPS only: no peer, no shell.
            if !member.permissions.is_full() {
                continue;
            }
            let Some(tunnel_lease) = self.tunnel_leases.get(&id) else {
                continue;
            };
            if matches!(member.kind, MemberKind::Laptop)
                && let Some(user) = member.permissions.ssh_user()
            {
                ssh_authorizations.push(SshAuthorization {
                    device_id: id.clone(),
                    user,
                    public_key: member.request.ssh_public_key.clone(),
                });
            }
            peers.push(HostPeer {
                device_id: id,
                public_key: member.request.wg_public_key.clone(),
                allowed_ip: member.allowed_ip(),
                endpoint: match &member.kind {
                    MemberKind::Laptop => None,
                    MemberKind::Server(server) => Some(server.wireguard_endpoint),
                },
                permissions: member.permissions.clone(),
                tunnel_lease: tunnel_lease.clone(),
            });
        }
        Ok(HostDesiredState {
            private_key: self.keys.wireguard_private_key()?,
            address: self.config.network.id.address(&self.keys.wg_public_key()?),
            peers,
            ssh_authorizations,
            snapshot,
            tunnel_leases: self.tunnel_leases.clone(),
        })
    }

    fn prune_tunnel_leases(&mut self, snapshot: &RegistrySnapshot, now: u64) -> RuntimeResult<()> {
        let members = snapshot.effective_members(now)?;
        if self.require_server(snapshot, now).is_err() {
            self.tunnel_leases.clear();
        } else {
            self.tunnel_leases.retain(|id, lease| {
                lease.valid(now)
                    && members
                        .get(id)
                        .is_some_and(|member| member.permissions.is_full())
            });
        }
        Ok(())
    }

    /// Install a response obtained through the pinned PQ channel to a server.
    /// The caller must authenticate the response and bind its generation first.
    pub fn install_tunnel_lease(
        &mut self,
        peer: DeviceId,
        mut lease: crate::transport::Lease,
        now: u64,
    ) -> RuntimeResult<()> {
        lease.preserve_deadline(self.tunnel_leases.get(&peer));
        self.advance_clock(now)?;
        let snapshot = self.snapshot()?;
        self.require_server(&snapshot, now)?;
        self.prune_tunnel_leases(&snapshot, now)?;
        let members = snapshot.effective_members(now)?;
        let member = members.get(&peer).ok_or(RuntimeError::Denied)?;
        if !lease.valid(now)
            || !member.permissions.is_full()
            || !matches!(member.kind, MemberKind::Server(_))
            || self.config.server_id >= peer
        {
            return Err(RuntimeError::Denied);
        }
        if self.tunnel_leases.len() >= 256 && !self.tunnel_leases.contains_key(&peer) {
            return Err(RuntimeError::Capacity("tunnel leases"));
        }
        self.tunnel_leases.insert(peer, lease);
        Ok(())
    }

    /// Call only after successful enforcement of this exact snapshot. This does
    /// not assert readiness, freshness, or enforcement of subsequently seen rows.
    pub fn acknowledge_applied(&mut self, applied: &RegistrySnapshot) -> RuntimeResult<()> {
        validate_snapshot(applied, &self.config.network)?;
        let current = self.snapshot()?;
        for revocation in &applied.revocations {
            if !current.revocations.contains(revocation) {
                return Err(RuntimeError::Conflict("applied revocation"));
            }
        }
        let acknowledged: std::collections::BTreeSet<_> = current
            .acks
            .iter()
            .filter(|ack| ack.server == self.config.server_id && ack.boot == self.config.boot_id)
            .map(|ack| &ack.revocation)
            .collect();
        for revocation in &applied.revocations {
            if !acknowledged.contains(&revocation.id) {
                self.with_registry(RegistryOperation::Mutation, |runtime| {
                    runtime.store.append_ack(&Ack {
                        revocation: revocation.id.clone(),
                        server: runtime.config.server_id.clone(),
                        boot: runtime.config.boot_id.clone(),
                    })
                })?;
            }
        }
        Ok(())
    }
}

fn denial_members(snapshot: &RegistrySnapshot, revocations: &[Revocation]) -> Vec<Member> {
    let by_id: BTreeMap<DeviceId, &Member> = snapshot
        .members
        .iter()
        .map(|member| (member.device_id.clone(), member))
        .collect();
    let mut needed = std::collections::BTreeSet::new();
    let mut pending: Vec<&DeviceId> = revocations
        .iter()
        .flat_map(|revocation| [&revocation.signed_by, &revocation.by])
        .collect();
    while let Some(id) = pending.pop() {
        if !needed.insert(id.clone()) {
            continue;
        }
        let Some(member) = by_id.get(id) else {
            continue;
        };
        if &member.signed_by != id {
            pending.push(&member.signed_by);
        }
        if let Some(approver) = &member.approved_by {
            pending.push(approver);
        }
    }
    snapshot
        .members
        .iter()
        .filter(|member| needed.contains(&member.device_id))
        .cloned()
        .collect()
}

fn observe_records(
    txn: &redb::WriteTransaction,
    incoming: RegistrySnapshot,
    network: &NetworkDescriptor,
) -> RuntimeResult<(bool, RegistrySnapshot)> {
    if &incoming.network != network {
        return Err(RuntimeError::Conflict("network descriptor"));
    }
    let RegistrySnapshot {
        members: incoming_members,
        revocations: incoming_revocations,
        acks: incoming_acks,
        ..
    } = incoming;
    let mut observed = txn.open_table(OBSERVED_RECORDS)?;
    let mut members = Vec::new();
    let mut revocations = Vec::new();
    let mut bytes = 0usize;
    let mut count = 0usize;
    for row in observed.iter()? {
        let (key, payload) = row?;
        let (kind, _) = key.value();
        let payload = payload.value();
        let Some(next_bytes) = bytes.checked_add(payload.len()) else {
            continue;
        };
        if next_bytes > MAX_REGISTRY_BYTES || count >= MAX_REGISTRY_ROWS {
            continue;
        }
        match kind {
            "member" => {
                if let Ok(member) = serde_json::from_str(payload) {
                    bytes = next_bytes;
                    count += 1;
                    members.push(member);
                }
            }
            "revocation" => {
                if let Ok(revocation) = serde_json::from_str(payload) {
                    bytes = next_bytes;
                    count += 1;
                    revocations.push(revocation);
                }
            }
            _ => {}
        }
    }
    let mut accepted = RegistrySnapshot {
        network: network.clone(),
        members,
        revocations,
        acks: Vec::new(),
    };
    if validate_snapshot(&accepted, network).is_err() {
        let members = std::mem::take(&mut accepted.members);
        let revocations = std::mem::take(&mut accepted.revocations);
        extend_registry(&mut accepted, members, revocations)?;
    }

    // The first durable payload owns its ID, even if it had to be quarantined.
    let mut pending_members = Vec::new();
    for member in incoming_members {
        if observed
            .get(("member", member.device_id.to_string().as_str()))?
            .is_none()
        {
            pending_members.push(member);
        }
    }
    let mut pending_revocations = Vec::new();
    for revocation in incoming_revocations {
        if observed
            .get(("revocation", revocation.id.to_string().as_str()))?
            .is_none()
        {
            pending_revocations.push(revocation);
        }
    }
    let old_members = accepted.members.len();
    let old_revocations = accepted.revocations.len();
    extend_registry(&mut accepted, pending_members, pending_revocations)?;
    let changed =
        old_members != accepted.members.len() || old_revocations != accepted.revocations.len();
    for member in &accepted.members[old_members..] {
        let id = member.device_id.to_string();
        observed.insert(
            ("member", id.as_str()),
            serde_json::to_string(member)?.as_str(),
        )?;
    }
    for revocation in &accepted.revocations[old_revocations..] {
        let id = revocation.id.to_string();
        observed.insert(
            ("revocation", id.as_str()),
            serde_json::to_string(revocation)?.as_str(),
        )?;
    }
    accepted.acks = incoming_acks;
    normalize_registry_order(&mut accepted);
    Ok((changed, accepted))
}

/// Bound persisted times before comparing them with signed request deadlines.
fn journal_time(time: u64) -> RuntimeResult<u64> {
    if time > i64::MAX as u64 {
        return Err(RuntimeError::Invalid("timestamp exceeds journal range"));
    }
    Ok(time)
}

fn validate_snapshot(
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
    snapshot.validate()?;
    Ok(())
}

fn server_pins(
    snapshot: &RegistrySnapshot,
    now: u64,
) -> RuntimeResult<BTreeMap<DeviceId, ServerInfo>> {
    Ok(snapshot
        .effective_members(now)?
        .into_iter()
        .filter_map(|(id, member)| match &member.kind {
            MemberKind::Server(server) => Some((id, server.clone())),
            MemberKind::Laptop => None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetworkId;
    use std::{cell::RefCell, rc::Rc};

    include!("runtime/shared_tests.rs");
    include!("runtime/platform_tests.rs");
    include!("runtime/invitation_tests.rs");
    include!("runtime/journal_tests.rs");

    fn rows<K: redb::Key + 'static, V: redb::Value + 'static>(
        runtime: &ServerRuntime<MemoryStore>,
        table: redb::TableDefinition<K, V>,
    ) -> u64 {
        use redb::ReadableTableMetadata;
        runtime
            .db
            .begin_read()
            .unwrap()
            .open_table(table)
            .unwrap()
            .len()
            .unwrap()
    }

    /// Every payload of an expiring table, checking each row has its expiry
    /// index entry.
    fn payloads(runtime: &ServerRuntime<MemoryStore>, table: journal::Expiring) -> Vec<String> {
        let txn = runtime.db.begin_read().unwrap();
        let expiry = txn.open_table(table.1).unwrap();
        let mut payloads = Vec::new();
        for row in txn.open_table(table.0).unwrap().iter().unwrap() {
            let (id, value) = row.unwrap();
            let (expires, payload) = value.value();
            assert!(expiry.get((expires, id.value())).unwrap().is_some());
            payloads.push(payload.to_owned());
        }
        assert_eq!(rows(runtime, table.1), payloads.len() as u64);
        payloads
    }

    #[derive(Clone)]
    struct MemoryStore(Rc<RefCell<MemoryState>>);
    struct MemoryState {
        snapshot: RegistrySnapshot,
        shared: crate::shared::SharedSnapshot,
        fail_before_record: bool,
        fail_after_record: bool,
        fail_before_member: bool,
        fail_after_member: bool,
        fail_ack: bool,
    }
    impl RegistryStore for MemoryStore {
        fn shared_snapshot(&mut self) -> RuntimeResult<crate::shared::SharedSnapshot> {
            Ok(self.0.borrow().shared.clone())
        }
        fn append_record(&mut self, record: &crate::shared::SharedRecord) -> RuntimeResult<()> {
            let mut state = self.0.borrow_mut();
            if std::mem::take(&mut state.fail_before_record) {
                return Err(RuntimeError::Transport);
            }
            crate::shared::SharedStore::append_record(&mut state.shared, record)?;
            if std::mem::take(&mut state.fail_after_record) {
                return Err(RuntimeError::Transport);
            }
            Ok(())
        }
        fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
            Ok(self.0.borrow().snapshot.clone())
        }
        fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
            let mut state = self.0.borrow_mut();
            if std::mem::take(&mut state.fail_before_member) {
                return Err(RuntimeError::Transport);
            }
            if let Some(old) = state
                .snapshot
                .members
                .iter()
                .find(|m| m.device_id == member.device_id)
            {
                if old != member {
                    return Err(RuntimeError::Conflict("member"));
                }
            } else {
                state.snapshot.members.push(member.clone());
            }
            state.snapshot.validate()?;
            if std::mem::take(&mut state.fail_after_member) {
                return Err(RuntimeError::Transport);
            }
            Ok(())
        }
        fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
            let mut state = self.0.borrow_mut();
            if !state.snapshot.revocations.contains(revocation) {
                state.snapshot.revocations.push(revocation.clone());
            }
            Ok(())
        }
        fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
            let mut state = self.0.borrow_mut();
            if state.fail_ack {
                return Err(RuntimeError::Transport);
            }
            if !state.snapshot.acks.contains(ack) {
                state.snapshot.acks.push(ack.clone());
            }
            Ok(())
        }
    }

    fn admin() -> Permissions {
        Permissions::Full
    }
    fn verified(
        keys: &LocalDeviceKeys,
        network: &NetworkId,
        kind: DeviceKind,
    ) -> crate::VerifiedEnrollment {
        let request = keys
            .enrollment_request(None, kind, "fixture".parse().unwrap())
            .unwrap();
        let (challenge, pending) = WgChallenge::begin(&request, network.clone(), 1, 100).unwrap();
        pending
            .verify(&keys.answer_challenge(&challenge, &request, 1).unwrap(), 1)
            .unwrap()
    }
    fn certificate() -> String {
        use openssl::{
            asn1::{Asn1Integer, Asn1Time},
            bn::BigNum,
            hash::MessageDigest,
            pkey::PKey,
            x509::{X509, X509NameBuilder},
        };
        let key = PKey::generate_ed25519().unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "runtime fixture").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_serial_number(&Asn1Integer::from_bn(&BigNum::from_u32(1).unwrap()).unwrap())
            .unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        cert.sign(&key, MessageDigest::null()).unwrap();
        String::from_utf8(cert.build().to_pem().unwrap()).unwrap()
    }

    #[test]
    fn tunnel_keys_are_ephemeral_bound_rotated_and_removed_on_expiry_or_revocation() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let peer = fixture.config.network.initial_admin.clone();
        assert!(runtime.desired_host_state(10).unwrap().peers.is_empty());
        let generation = RequestId::random().unwrap();
        let request = RpcRequest::WireguardKey {
            generation: generation.clone(),
        };
        let RpcResponse::WireguardKey(sealed) = fixture
            .call(&mut runtime, &fixture.admin, request.clone(), 10)
            .unwrap()
        else {
            panic!()
        };
        let lease = sealed
            .open(
                &fixture.admin,
                &fixture.config.network.id,
                &fixture.config.server_id,
                &peer,
                &generation,
                10,
            )
            .unwrap();
        assert_eq!(
            runtime.desired_host_state(10).unwrap().peers[0]
                .tunnel_lease
                .key,
            lease.key
        );
        let RpcResponse::WireguardKey(retried) = fixture
            .call(&mut runtime, &fixture.admin, request, 11)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            retried
                .open(
                    &fixture.admin,
                    &fixture.config.network.id,
                    &fixture.config.server_id,
                    &peer,
                    &generation,
                    11
                )
                .unwrap()
                .key,
            lease.key
        );
        assert_eq!(retried.expires_at, sealed.expires_at);
        drop(runtime);
        let mut runtime = fixture.open();
        assert!(runtime.desired_host_state(20).unwrap().peers.is_empty());
        let RpcResponse::WireguardKey(recovered) = fixture
            .call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::WireguardKey {
                    generation: generation.clone(),
                },
                20,
            )
            .unwrap()
        else {
            panic!()
        };
        let recovered = recovered
            .open(
                &fixture.admin,
                &fixture.config.network.id,
                &fixture.config.server_id,
                &peer,
                &generation,
                20,
            )
            .unwrap();
        assert_ne!(recovered.key, lease.key);
        assert_eq!(
            runtime.desired_host_state(20).unwrap().peers[0]
                .tunnel_lease
                .key,
            recovered.key
        );
        let next = RequestId::random().unwrap();
        let RpcResponse::WireguardKey(rotated) = fixture
            .call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::WireguardKey {
                    generation: next.clone(),
                },
                70,
            )
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(
            rotated
                .open(
                    &fixture.admin,
                    &fixture.config.network.id,
                    &fixture.config.server_id,
                    &peer,
                    &next,
                    70
                )
                .unwrap()
                .key,
            lease.key
        );
        assert!(
            runtime
                .desired_host_state(rotated.expires_at)
                .unwrap()
                .peers
                .is_empty()
        );
        drop(runtime);
        let mut runtime = fixture.open();
        assert!(runtime.desired_host_state(250).unwrap().peers.is_empty());
        fixture
            .call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::WireguardKey {
                    generation: RequestId::random().unwrap(),
                },
                251,
            )
            .unwrap();
        fixture.deny(&peer, 252);
        assert!(runtime.desired_host_state(252).unwrap().peers.is_empty());
        assert!(
            fixture
                .call(
                    &mut runtime,
                    &fixture.admin,
                    RpcRequest::WireguardKey {
                        generation: RequestId::random().unwrap()
                    },
                    253
                )
                .is_err()
        );
    }

    #[test]
    fn management_authorization_binds_action_and_rejects_replay_and_revocation() {
        use crate::api::ManagementAction;
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let action = ManagementAction::Rpc {
            scope: Some("demo/production".parse().unwrap()),
            sha256: "ab".repeat(32),
        };
        let signed = fixture.signed(
            &fixture.admin,
            RpcRequest::Authorize {
                action: action.clone(),
            },
            10,
        );
        let path = signed.request.path();
        let mut wrong = signed.clone();
        wrong.server_id = wrong.signer.clone();
        assert!(runtime.handle(wrong, "POST", path, 10).is_err());
        let mut changed = signed.clone();
        changed.request = RpcRequest::Authorize {
            action: ManagementAction::Rpc {
                scope: Some("other/production".parse().unwrap()),
                sha256: "ab".repeat(32),
            },
        };
        assert!(runtime.handle(changed, "POST", path, 10).is_err());
        let response = runtime.handle(signed.clone(), "POST", path, 10).unwrap();
        assert_eq!(
            response,
            RpcResponse::Authorized {
                signer: signed.signer.clone(),
                permissions: admin(),
                action,
            }
        );
        assert!(matches!(
            runtime.handle(signed.clone(), "POST", path, 10),
            Err(RuntimeError::Replay)
        ));
        fixture.deny(&signed.signer, 11);
        let fresh = fixture.signed(&fixture.admin, signed.request, 12);
        assert!(runtime.handle(fresh, "POST", path, 12).is_err());
    }

    #[test]
    fn only_effective_servers_can_fetch_replica_state() {
        let fixture = Fixture::new();
        let keys = LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap();
        let mut runtime = fixture.open();
        let request = RpcRequest::Replicate { known: None };
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.admin, request.clone(), 10),
            Err(RuntimeError::Denied)
        ));

        let exchange = |runtime: &mut ServerRuntime<MemoryStore>, request: RpcRequest, now| {
            let path = request.path();
            let signed = SignedRequest::sign(
                &keys,
                fixture.config.network.id.clone(),
                fixture.config.server_id.clone(),
                DeviceKind::Server,
                now,
                request,
            )
            .unwrap();
            runtime.handle(signed, "POST", path, now)
        };
        let RpcResponse::Replica(ReplicaReply::State {
            digest,
            state: Some(_),
            ..
        }) = exchange(&mut runtime, request.clone(), 11).unwrap()
        else {
            panic!("expected a replica snapshot");
        };
        let RpcResponse::Replica(ReplicaReply::State {
            digest: unchanged,
            state: None,
            ..
        }) = exchange(
            &mut runtime,
            RpcRequest::Replicate {
                known: Some(digest),
            },
            12,
        )
        .unwrap()
        else {
            panic!("expected a replica digest");
        };
        assert_eq!(unchanged, digest);
        fixture.deny(&fixture.config.server_id, 13);
        assert!(matches!(
            exchange(&mut runtime, request, 13),
            Err(RuntimeError::Denied)
        ));
    }

    #[test]
    fn offline_server_can_fetch_and_persist_its_denial() {
        assert_offline_server_catches_up_on_denial(false);
    }

    #[test]
    fn offline_server_can_fetch_denial_of_its_stale_approver() {
        assert_offline_server_catches_up_on_denial(true);
    }

    fn assert_offline_server_catches_up_on_denial(delegated: bool) {
        let fixture = Fixture::new();
        let peer_keys = LocalDeviceKeys::generate().unwrap();
        let network = &fixture.config.network.id;
        let peer = peer_keys.device_id(network, DeviceKind::Server).unwrap();
        let mut bootstrap = fixture.store.clone().snapshot().unwrap();
        let mut member = bootstrap.members[1].clone();
        member.device_id = peer.clone();
        member.request = peer_keys
            .enrollment_request(
                Some(network.clone()),
                DeviceKind::Server,
                "returning-peer".parse().unwrap(),
            )
            .unwrap();
        if delegated {
            member.approved_by = Some(bootstrap.network.initial_admin.clone());
            member.independent_root = false;
            member.created_at = 3;
            member.sequence = bootstrap.next_sequence().unwrap();
        }
        let MemberKind::Server(info) = &mut member.kind else {
            unreachable!()
        };
        info.wireguard_endpoint = "203.0.113.10:51820".parse().unwrap();
        info.ssh_host_key = peer_keys.ssh_public_key().unwrap();
        member
            .sign(&fixture.admin, bootstrap.network.initial_admin.clone())
            .unwrap();
        bootstrap.members.push(member);
        fixture.store.0.borrow_mut().snapshot = bootstrap.clone();
        let mut source = fixture.open();
        let persisted = fixture.dir.path().join("peer.redb");
        let keys_path = fixture.dir.path().join("peer-keys");
        peer_keys.save_new(&keys_path).unwrap();
        let config = RuntimeConfig {
            server_id: peer.clone(),
            ..fixture.config.clone()
        };
        let open = |initialized| {
            ServerRuntime::open_replica(
                &bootstrap,
                initialized,
                LocalDeviceKeys::load(&keys_path).unwrap(),
                config.clone(),
                &persisted,
                |_, _| Ok(()),
            )
            .unwrap()
        };

        let mut returning = open(false);
        let mut denial = if delegated {
            fixture.deny(&bootstrap.network.initial_admin, 2)
        } else {
            fixture.deny(&peer, 13)
        };
        if delegated {
            // The denial record was created before the peer's approval.
            denial.sequence = 2;
            denial
                .sign(&fixture.admin, fixture.config.network.initial_admin.clone())
                .unwrap();
            *fixture
                .store
                .0
                .borrow_mut()
                .snapshot
                .revocations
                .last_mut()
                .unwrap() = denial.clone();
        }
        let request = RpcRequest::Replicate { known: None };
        let path = request.path();
        let signed = SignedRequest::sign(
            &peer_keys,
            network.clone(),
            fixture.config.server_id.clone(),
            DeviceKind::Server,
            14,
            request,
        )
        .unwrap();
        let RpcResponse::Replica(ReplicaReply::Denied {
            revocations,
            members,
        }) = source.handle(signed, "POST", path, 14).unwrap()
        else {
            panic!("expected only the returning server's denial");
        };
        assert_eq!(revocations, vec![denial]);
        returning
            .merge_replica_denials(revocations, members)
            .unwrap();
        drop(returning);
        let after = open(true).snapshot().unwrap();
        assert!(!after.effective_members(14).unwrap().contains_key(&peer));
    }

    struct Fixture {
        dir: tempfile::TempDir,
        store: MemoryStore,
        admin: LocalDeviceKeys,
        config: RuntimeConfig,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = crate::private_tempdir();
            let admin_keys = LocalDeviceKeys::generate().unwrap();
            let network = NetworkId::random().unwrap();
            let admin_id = admin_keys.device_id(&network, DeviceKind::Laptop).unwrap();
            let descriptor = NetworkDescriptor {
                name: "test".parse().unwrap(),
                id: network.clone(),
                initial_admin: admin_id,
            };
            let mut snapshot = RegistrySnapshot {
                network: descriptor.clone(),
                members: vec![],
                revocations: vec![],
                acks: vec![],
            };
            let root_id = admin_keys.device_id(&network, DeviceKind::Laptop).unwrap();
            let root = snapshot
                .approve(
                    verified(&admin_keys, &network, DeviceKind::Laptop),
                    Approval {
                        kind: MemberKind::Laptop,
                        permissions: admin(),
                        approved_by: None,
                        independent_root: false,
                        created_at: 1,
                        expires_at: None,
                        client: Some("admin".parse().unwrap()),
                    },
                    &admin_keys,
                    root_id.clone(),
                )
                .unwrap();
            snapshot.members.push(root);
            let server_keys = LocalDeviceKeys::generate().unwrap();
            server_keys.save_new(&dir.path().join("keys")).unwrap();
            let server_id = server_keys.device_id(&network, DeviceKind::Server).unwrap();
            let server = snapshot
                .approve_independent_root(
                    verified(&server_keys, &network, DeviceKind::Server),
                    Approval {
                        kind: MemberKind::Server(ServerInfo {
                            wireguard_endpoint: "203.0.113.9:51820".parse().unwrap(),
                            ssh_host_key: server_keys.ssh_public_key().unwrap(),
                            ssh_port: 22,
                            https_port: 443,
                            https_certificate_pem: Some(certificate()),
                            https_spki_sha256: None,
                        }),
                        permissions: admin(),
                        approved_by: None,
                        independent_root: true,
                        created_at: 1,
                        expires_at: None,
                        client: None,
                    },
                    &admin_keys,
                    root_id.clone(),
                )
                .unwrap();
            snapshot.members.push(server);
            Self {
                dir,
                store: MemoryStore(Rc::new(RefCell::new(MemoryState {
                    shared: crate::shared::SharedSnapshot::empty(snapshot.network.id.clone()),
                    fail_before_record: false,
                    fail_after_record: false,
                    snapshot,
                    fail_before_member: false,
                    fail_after_member: false,
                    fail_ack: false,
                }))),
                admin: admin_keys,
                config: RuntimeConfig {
                    network: descriptor,
                    server_id,
                    boot_id: BootId::random().unwrap(),
                    limits: RuntimeLimits::default(),
                },
            }
        }
        fn open(&self) -> ServerRuntime<MemoryStore> {
            ServerRuntime::open(
                self.store.clone(),
                LocalDeviceKeys::load(&self.dir.path().join("keys")).unwrap(),
                self.config.clone(),
                &self.journal(),
                |_, _| Ok(()),
            )
            .unwrap()
        }
        fn journal(&self) -> std::path::PathBuf {
            self.dir.path().join("runtime.redb")
        }
        fn signed(&self, keys: &LocalDeviceKeys, request: RpcRequest, now: u64) -> SignedRequest {
            SignedRequest::sign(
                keys,
                self.config.network.id.clone(),
                self.config.server_id.clone(),
                DeviceKind::Laptop,
                now,
                request,
            )
            .unwrap()
        }
        fn call(
            &self,
            runtime: &mut ServerRuntime<impl RegistryStore>,
            keys: &LocalDeviceKeys,
            request: RpcRequest,
            now: u64,
        ) -> RuntimeResult<RpcResponse> {
            let path = request.path();
            runtime.handle(self.signed(keys, request, now), "POST", path, now)
        }
        /// Record a revocation directly, bypassing `plan_revocation`'s refusal to
        /// revoke oneself or the last full client.
        fn deny(&self, target: &DeviceId, at: u64) -> Revocation {
            let mut state = self.store.0.borrow_mut();
            let member = state
                .snapshot
                .members
                .iter()
                .find(|member| &member.device_id == target)
                .unwrap()
                .clone();
            let sequence = state.snapshot.next_sequence().unwrap();
            let mut revocation = Revocation {
                id: RevocationId::random().unwrap(),
                target: target.clone(),
                wg_fingerprint: member.request.wg_public_key.fingerprint(),
                ssh_fingerprint: member.request.ssh_public_key.fingerprint().unwrap(),
                captured_servers: [self.config.server_id.clone()].into(),
                by: self.config.server_id.clone(),
                created_at: at,
                sequence,
                signed_by: self.config.network.initial_admin.clone(),
                signature: String::new(),
            };
            revocation
                .sign(&self.admin, self.config.network.initial_admin.clone())
                .unwrap();
            state.snapshot.revocations.push(revocation.clone());
            revocation
        }
        /// Admit another full laptop, approved by the initial client.
        fn add_full_laptop(&self) -> LocalDeviceKeys {
            static NEXT_LAPTOP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let name = format!(
                "laptop-{}",
                NEXT_LAPTOP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            self.add_full_laptop_named(&name)
        }

        fn add_full_laptop_named(&self, name: &str) -> LocalDeviceKeys {
            let keys = LocalDeviceKeys::generate().unwrap();
            let mut state = self.store.0.borrow_mut();
            let member = state
                .snapshot
                .approve(
                    verified(&keys, &self.config.network.id, DeviceKind::Laptop),
                    Approval {
                        kind: MemberKind::Laptop,
                        permissions: admin(),
                        approved_by: Some(self.config.network.initial_admin.clone()),
                        independent_root: false,
                        created_at: 2,
                        expires_at: None,
                        client: Some(name.parse().unwrap()),
                    },
                    &self.admin,
                    self.config.network.initial_admin.clone(),
                )
                .unwrap();
            state.snapshot.members.push(member);
            keys
        }
        fn grant(&self, keys: &LocalDeviceKeys) -> ApproveRequest {
            ApproveRequest {
                pending_id: RequestId::random().unwrap(),
                request: keys
                    .enrollment_request(None, DeviceKind::Laptop, "new-laptop".parse().unwrap())
                    .unwrap(),
                kind: MemberKind::Laptop,
                permissions: Permissions::Deploy(Default::default()),
                expires_at: 1000,
                member_expires_at: None,
                client: Some("test-laptop".parse().unwrap()),
            }
        }
        fn approve(&self, runtime: &mut ServerRuntime<impl RegistryStore>, grant: &ApproveRequest) {
            let RpcResponse::Pending(profile) = self
                .call(
                    runtime,
                    &self.admin,
                    RpcRequest::Approve(Box::new(grant.clone())),
                    10,
                )
                .unwrap()
            else {
                panic!("expected pending");
            };
            assert_eq!(profile.pending_id, grant.pending_id);
            assert!(
                !profile
                    .snapshot
                    .members
                    .iter()
                    .any(|m| m.request == grant.request)
            );
        }
        fn challenge(
            &self,
            runtime: &mut ServerRuntime<impl RegistryStore>,
            keys: &LocalDeviceKeys,
            grant: &ApproveRequest,
            now: u64,
        ) -> RpcRequest {
            let RpcResponse::Challenge {
                challenge_id,
                challenge,
            } = self
                .call(
                    runtime,
                    keys,
                    RpcRequest::Begin {
                        pending_id: grant.pending_id.clone(),
                    },
                    now,
                )
                .unwrap()
            else {
                panic!("expected challenge");
            };
            RpcRequest::Complete {
                pending_id: grant.pending_id.clone(),
                challenge_id,
                proof: keys
                    .answer_challenge(&challenge, &grant.request, now)
                    .unwrap(),
            }
        }
    }

    #[test]
    fn pending_has_no_authority_then_wg_proof_activates_and_nonce_survives_restart() {
        let fixture = Fixture::new();
        // Exercise the durable store's verification of an admission signed by
        // the issuing server, which is distinct from the initial administrator.
        let open = |initialized| {
            ServerRuntime::open_replica(
                &fixture.store.0.borrow().snapshot,
                initialized,
                LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
                fixture.config.clone(),
                &fixture.journal(),
                |_, _| Ok(()),
            )
            .unwrap()
        };
        let mut runtime = open(false);
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        fixture.approve(&mut runtime, &grant);
        assert!(
            fixture
                .call(&mut runtime, &keys, RpcRequest::Snapshot, 10)
                .is_err()
        );
        let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
        let signed = fixture.signed(&keys, command.clone(), 12);
        let RpcResponse::Active(profile) = runtime
            .handle(signed.clone(), "POST", command.path(), 12)
            .unwrap()
        else {
            panic!("expected active");
        };
        profile.validate_for(&keys, 12).unwrap();
        assert!(matches!(
            runtime.handle(signed.clone(), "POST", command.path(), 12),
            Err(RuntimeError::Replay)
        ));
        drop(runtime);
        let mut runtime = open(true);
        assert!(matches!(
            runtime.handle(signed, "POST", command.path(), 12),
            Err(RuntimeError::Replay)
        ));
        assert!(matches!(
            fixture
                .call(
                    &mut runtime,
                    &keys,
                    RpcRequest::Begin {
                        pending_id: grant.pending_id
                    },
                    13
                )
                .unwrap(),
            RpcResponse::Active(_)
        ));
        assert!(matches!(
            fixture
                .call(&mut runtime, &keys, RpcRequest::Snapshot, 13)
                .unwrap(),
            RpcResponse::Snapshot(_)
        ));
        assert!(
            fixture
                .call(
                    &mut runtime,
                    &keys,
                    RpcRequest::Approve(Box::new(fixture.grant(&keys))),
                    13
                )
                .is_err()
        );
    }

    #[test]
    fn pairing_attestation_requires_full_access_and_binds_current_registry_to_host() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let issuer = fixture.config.server_id.clone();
        let binding = crate::KeyFingerprint::of_bytes(b"first claim");
        let attest = |device: &DeviceId| RpcRequest::AttestPairing {
            device: device.clone(),
            binding: binding.clone(),
        };

        let scoped = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&scoped);
        fixture.approve(&mut runtime, &grant);
        let complete = fixture.challenge(&mut runtime, &scoped, &grant, 11);
        fixture.call(&mut runtime, &scoped, complete, 12).unwrap();
        assert!(matches!(
            fixture.call(&mut runtime, &scoped, attest(&issuer), 13),
            Err(RuntimeError::Denied)
        ));
        assert!(matches!(
            fixture.call(
                &mut runtime,
                &fixture.admin,
                attest(&fixture.config.network.initial_admin),
                13
            ),
            Err(RuntimeError::Denied)
        ));

        let RpcResponse::PairingAttested {
            snapshot,
            signature,
        } = fixture
            .call(&mut runtime, &fixture.admin, attest(&issuer), 14)
            .unwrap()
        else {
            panic!("expected issuer attestation")
        };
        assert_eq!(snapshot, runtime.snapshot().unwrap());
        signature
            .verify(&issuer, &issuer, &binding, &snapshot, 14)
            .unwrap();
        let different_binding = crate::KeyFingerprint::of_bytes(b"another claim");
        assert!(
            signature
                .verify(&issuer, &issuer, &different_binding, &snapshot, 14)
                .is_err()
        );
        assert!(
            signature
                .verify(&issuer, &issuer, &binding, &snapshot, 315)
                .is_err()
        );

        let mut changed = snapshot;
        changed.network.name = "changed".parse().unwrap();
        assert!(
            signature
                .verify(&issuer, &issuer, &binding, &changed, 14)
                .is_err()
        );
    }

    #[test]
    fn activation_journal_recovers_before_and_after_remote_commit() {
        for after_commit in [false, true] {
            let fixture = Fixture::new();
            let mut runtime = fixture.open();
            let keys = LocalDeviceKeys::generate().unwrap();
            let grant = fixture.grant(&keys);
            fixture.approve(&mut runtime, &grant);
            let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
            if after_commit {
                fixture.store.0.borrow_mut().fail_after_member = true;
            } else {
                fixture.store.0.borrow_mut().fail_before_member = true;
            }
            assert!(matches!(
                fixture.call(&mut runtime, &keys, command, 12),
                Err(RuntimeError::Transport)
            ));
            let journal = runtime
                .pending(&grant.pending_id, 12)
                .unwrap()
                .candidate
                .unwrap();
            drop(runtime);
            let mut runtime = fixture.open();
            let response = if after_commit {
                fixture
                    .call(
                        &mut runtime,
                        &keys,
                        RpcRequest::Begin {
                            pending_id: grant.pending_id.clone(),
                        },
                        13,
                    )
                    .unwrap()
            } else {
                let command = fixture.challenge(&mut runtime, &keys, &grant, 13);
                fixture.call(&mut runtime, &keys, command, 14).unwrap()
            };
            let RpcResponse::Active(profile) = response else {
                panic!("expected active");
            };
            assert_eq!(
                profile
                    .snapshot
                    .members
                    .iter()
                    .find(|m| m.device_id == journal.device_id)
                    .unwrap(),
                &journal
            );
            assert_eq!(journal.created_at, 12);
        }
    }

    #[test]
    fn activation_journal_retry_survives_unrelated_registry_changes() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        fixture.approve(&mut runtime, &grant);
        let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
        fixture.store.0.borrow_mut().fail_before_member = true;
        assert!(matches!(
            fixture.call(&mut runtime, &keys, command, 12),
            Err(RuntimeError::Transport)
        ));
        let saved = runtime
            .pending(&grant.pending_id, 12)
            .unwrap()
            .candidate
            .unwrap();
        let _ = fixture.add_full_laptop();
        let command = fixture.challenge(&mut runtime, &keys, &grant, 13);
        let RpcResponse::Active(profile) = fixture.call(&mut runtime, &keys, command, 14).unwrap()
        else {
            panic!("expected active");
        };
        assert_eq!(
            profile
                .snapshot
                .members
                .iter()
                .find(|member| member.device_id == saved.device_id)
                .unwrap(),
            &saved
        );
        assert_eq!(profile.snapshot.members.len(), 4);
    }

    #[test]
    fn activation_journal_retry_rejects_duplicate_client_name() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        fixture.approve(&mut runtime, &grant);
        let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
        fixture.store.0.borrow_mut().fail_before_member = true;
        assert!(matches!(
            fixture.call(&mut runtime, &keys, command, 12),
            Err(RuntimeError::Transport)
        ));
        let _ = fixture.add_full_laptop_named("test-laptop");
        let command = fixture.challenge(&mut runtime, &keys, &grant, 13);
        assert!(matches!(
            fixture.call(&mut runtime, &keys, command, 14),
            Err(RuntimeError::Domain(crate::Error::Conflict("client name")))
        ));
        assert_eq!(runtime.snapshot().unwrap().members.len(), 3);
    }

    #[test]
    fn expired_admission_recovers_only_committed_members_through_authenticated_snapshot() {
        for after_commit in [false, true] {
            let fixture = Fixture::new();
            let mut runtime = fixture.open();
            let keys = LocalDeviceKeys::generate().unwrap();
            let mut grant = fixture.grant(&keys);
            grant.expires_at = 13;
            grant.request = keys
                .enrollment_request_expiring(
                    None,
                    DeviceKind::Laptop,
                    "expiring-laptop".parse().unwrap(),
                    Some(13),
                )
                .unwrap();
            fixture.approve(&mut runtime, &grant);
            let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
            if after_commit {
                fixture.store.0.borrow_mut().fail_after_member = true;
            } else {
                fixture.store.0.borrow_mut().fail_before_member = true;
            }
            assert!(matches!(
                fixture.call(&mut runtime, &keys, command, 12),
                Err(RuntimeError::Transport)
            ));
            let candidate = runtime
                .pending(&grant.pending_id, 12)
                .unwrap()
                .candidate
                .unwrap();
            drop(runtime);
            let mut runtime = fixture.open();
            fixture
                .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 13)
                .unwrap();
            assert!(matches!(
                runtime.pending(&grant.pending_id, 13),
                Err(RuntimeError::PendingUnavailable)
            ));
            let response = fixture.call(&mut runtime, &keys, RpcRequest::Snapshot, 13);
            if after_commit {
                let RpcResponse::Snapshot(snapshot) = response.unwrap() else {
                    panic!()
                };
                assert!(
                    snapshot
                        .effective_members(13)
                        .unwrap()
                        .contains_key(&candidate.device_id)
                );
                assert_eq!(
                    snapshot
                        .members
                        .iter()
                        .find(|member| member.device_id == candidate.device_id),
                    Some(&candidate)
                );
                fixture
                    .call(
                        &mut runtime,
                        &fixture.admin,
                        RpcRequest::Revoke {
                            id: RevocationId::random().unwrap(),
                            target: candidate.device_id,
                        },
                        14,
                    )
                    .unwrap();
                assert!(
                    fixture
                        .call(&mut runtime, &keys, RpcRequest::Snapshot, 14)
                        .is_err()
                );
            } else {
                assert!(response.is_err());
                assert!(
                    fixture
                        .call(
                            &mut runtime,
                            &keys,
                            RpcRequest::Begin {
                                pending_id: grant.pending_id
                            },
                            13
                        )
                        .is_err()
                );
                assert!(!runtime.snapshot().unwrap().members.contains(&candidate));
            }
        }
    }

    #[test]
    fn revocation_between_begin_and_complete_denies_activation_and_acks_require_helper_success() {
        let fixture = Fixture::new();
        let other = fixture.add_full_laptop();
        let other_id = other
            .device_id(&fixture.config.network.id, DeviceKind::Laptop)
            .unwrap();
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        fixture.approve(&mut runtime, &grant);
        let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
        let target = fixture.config.network.initial_admin.clone();
        let id = RevocationId::random().unwrap();
        let RpcResponse::Revoked(revocation) = fixture
            .call(&mut runtime, &other, RpcRequest::Revoke { id, target }, 12)
            .unwrap()
        else {
            panic!("expected revocation");
        };
        assert!(fixture.call(&mut runtime, &keys, command, 13).is_err());
        assert!(runtime.desired_host_state(13).unwrap().peers.is_empty());
        fixture
            .call(
                &mut runtime,
                &other,
                RpcRequest::WireguardKey {
                    generation: RequestId::random().unwrap(),
                },
                13,
            )
            .unwrap();
        let desired = runtime.desired_host_state(13).unwrap();
        // Only the surviving full laptop remains a peer with a shell.
        assert_eq!(
            desired
                .peers
                .iter()
                .map(|peer| &peer.device_id)
                .collect::<Vec<_>>(),
            vec![&other_id]
        );
        assert_eq!(desired.ssh_authorizations.len(), 1);
        assert!(desired.snapshot.acks.is_empty());
        fixture.store.0.borrow_mut().fail_ack = true;
        assert!(runtime.acknowledge_applied(&desired.snapshot).is_err());
        assert!(runtime.snapshot().unwrap().acks.is_empty());
        fixture.store.0.borrow_mut().fail_ack = false;
        runtime.acknowledge_applied(&desired.snapshot).unwrap();
        let snapshot = runtime.snapshot().unwrap();
        assert_eq!(
            snapshot.acks,
            vec![Ack {
                revocation: revocation.id,
                server: fixture.config.server_id.clone(),
                boot: fixture.config.boot_id.clone()
            }]
        );
    }

    #[test]
    fn deploy_clients_cannot_invite() {
        let fixture = Fixture::new();
        fixture.store.0.borrow_mut().snapshot.members[0].permissions =
            Permissions::deploy(["app/prod".parse().unwrap()]);
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        for permissions in [
            Permissions::deploy(["app/prod".parse().unwrap()]),
            Permissions::Full,
        ] {
            let mut grant = fixture.grant(&keys);
            grant.permissions = permissions;
            assert!(
                fixture
                    .call(
                        &mut runtime,
                        &fixture.admin,
                        RpcRequest::Approve(Box::new(grant)),
                        10
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn current_access_bounds_pending_approval() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        fixture.approve(&mut runtime, &grant);
        let mut changed = grant.clone();
        changed.permissions = Permissions::Full;
        assert!(matches!(
            fixture.call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::Approve(Box::new(changed)),
                10
            ),
            Err(RuntimeError::Conflict(_))
        ));
        let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
        fixture.store.0.borrow_mut().snapshot.members[0].permissions =
            Permissions::Deploy(Default::default());
        // The conflicting replicated member is quarantined while the accepted
        // original record remains usable for unrelated reads.
        let snapshot = runtime.snapshot().unwrap();
        assert_eq!(snapshot.members[0].permissions, admin());
        assert!(
            snapshot
                .effective_members(11)
                .unwrap()
                .contains_key(&fixture.config.network.initial_admin)
        );
        fixture.store.0.borrow_mut().snapshot.members[0].permissions = admin();
        assert!(fixture.call(&mut runtime, &keys, command, 12).is_ok());
    }

    #[test]
    fn auth_window_audience_clock_and_capacity_fail_closed() {
        let mut fixture = Fixture::new();
        fixture.config.limits.max_replays = 32;
        let mut runtime = fixture.open();
        let signed = fixture.signed(&fixture.admin, RpcRequest::Snapshot, 10);
        for (method, path, now) in [
            ("GET", "/v0/network/snapshot", 10),
            ("POST", "/v0/network/approve", 10),
            ("POST", "/v0/network/snapshot", 131),
        ] {
            assert!(matches!(
                runtime.handle(signed.clone(), method, path, now),
                Err(RuntimeError::Authentication)
            ));
        }
        runtime
            .handle(signed, "POST", "/v0/network/snapshot", 10)
            .unwrap();
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 11)
            .unwrap();
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 12),
            Err(RuntimeError::Capacity("replays"))
        ));
        assert!(
            fixture
                .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 9)
                .is_err()
        );
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 132)
            .unwrap();
    }

    #[test]
    fn challenges_are_bounded_expire_and_refresh_without_new_approval() {
        let mut fixture = Fixture::new();
        fixture.config.limits.max_challenges = 1;
        fixture.config.limits.max_pending = 2;
        fixture.config.limits.challenge_seconds = 2;
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        let other_keys = LocalDeviceKeys::generate().unwrap();
        let other = fixture.grant(&other_keys);
        fixture.approve(&mut runtime, &grant);
        fixture.approve(&mut runtime, &other);
        assert!(matches!(
            fixture.call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::Approve(Box::new(fixture.grant(&keys))),
                10
            ),
            Err(RuntimeError::Capacity("pending entitlements"))
        ));
        let expired = fixture.challenge(&mut runtime, &keys, &grant, 11);
        assert!(matches!(
            fixture.call(
                &mut runtime,
                &other_keys,
                RpcRequest::Begin {
                    pending_id: other.pending_id.clone()
                },
                11
            ),
            Err(RuntimeError::Capacity("WG challenges"))
        ));
        assert!(fixture.call(&mut runtime, &keys, expired, 13).is_err());
        let command = fixture.challenge(&mut runtime, &keys, &grant, 14);
        drop(runtime);
        let mut runtime = fixture.open();
        assert!(fixture.call(&mut runtime, &keys, command, 15).is_err());
        let command = fixture.challenge(&mut runtime, &keys, &grant, 16);
        assert!(fixture.call(&mut runtime, &keys, command, 17).is_ok());
    }

    #[test]
    fn database_identity_and_exclusive_runtime_lock_are_persistent() {
        let fixture = Fixture::new();
        let runtime = fixture.open();
        let open = |config| {
            ServerRuntime::open(
                fixture.store.clone(),
                LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
                config,
                &fixture.journal(),
                |_, _| Ok(()),
            )
        };
        assert!(matches!(
            open(fixture.config.clone()),
            Err(RuntimeError::Invalid("runtime database already in use"))
        ));
        // redb's own file lock also refuses a writer that skips the runtime lock.
        assert!(matches!(
            Database::create(fixture.journal()),
            Err(redb::DatabaseError::DatabaseAlreadyOpen)
        ));
        drop(runtime);
        assert_eq!(
            verify_journal(&fixture.journal()).unwrap(),
            JournalSummary {
                consumed_nonces: 0,
                revocation_nonces: 0
            }
        );
        let mut wrong = fixture.config.clone();
        wrong.network.initial_admin = fixture.config.server_id.clone();
        fixture.store.0.borrow_mut().snapshot.network = wrong.network.clone();
        assert!(matches!(
            open(wrong),
            Err(RuntimeError::Conflict("local runtime identity"))
        ));
        // The refused open changed nothing: the original identity still opens.
        fixture.store.0.borrow_mut().snapshot.network = fixture.config.network.clone();
        open(fixture.config.clone()).unwrap();
    }

    #[test]
    fn unauthenticated_requests_fail_before_expensive_snapshot_validation() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        // Corrupt a stored member proof so full snapshot validation must fail.
        fixture.store.0.borrow_mut().snapshot.members[0]
            .request
            .proof
            .push_str("tampered");
        let mut signed = fixture.signed(&fixture.admin, RpcRequest::Snapshot, 10);
        signed.signature.push('\n');
        let path = signed.request.path();
        assert!(matches!(
            runtime.handle(signed, "POST", path, 10),
            Err(RuntimeError::Authentication)
        ));
        // A well-signed request succeeds from the accepted observed record;
        // the tampered store record is quarantined instead of blocking it.
        let signed = fixture.signed(&fixture.admin, RpcRequest::Snapshot, 10);
        let path = signed.request.path();
        let RpcResponse::Snapshot(snapshot) = runtime.handle(signed, "POST", path, 10).unwrap()
        else {
            panic!("expected snapshot");
        };
        assert!(!snapshot.members[0].request.proof.ends_with("tampered"));
        // Oversized wire payloads are rejected before deserialization.
        assert!(matches!(
            SignedRequest::from_slice(&vec![b'{'; crate::api::MAX_RPC_BYTES + 1]),
            Err(RuntimeError::Capacity("RPC bytes"))
        ));
    }

    #[test]
    fn invalid_proofs_and_cross_applicant_challenges_never_activate_members() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        let stranger = LocalDeviceKeys::generate().unwrap();
        let other = fixture.grant(&stranger);
        fixture.approve(&mut runtime, &grant);
        fixture.approve(&mut runtime, &other);
        assert!(
            fixture
                .call(
                    &mut runtime,
                    &stranger,
                    RpcRequest::Begin {
                        pending_id: grant.pending_id.clone()
                    },
                    11
                )
                .is_err()
        );
        let valid = fixture.challenge(&mut runtime, &keys, &grant, 11);
        let RpcRequest::Complete {
            challenge_id,
            proof,
            ..
        } = valid.clone()
        else {
            unreachable!()
        };
        let wrong_owner = RpcRequest::Complete {
            pending_id: other.pending_id.clone(),
            challenge_id,
            proof,
        };
        assert!(matches!(
            fixture.call(&mut runtime, &stranger, wrong_owner, 11),
            Err(RuntimeError::ChallengeUnavailable)
        ));
        let mut invalid = valid.clone();
        if let RpcRequest::Complete { proof, .. } = &mut invalid {
            proof.response = crate::KeyFingerprint::of_bytes(b"wrong WG secret");
        }
        assert!(fixture.call(&mut runtime, &keys, invalid, 12).is_err());
        assert!(matches!(
            fixture.call(&mut runtime, &keys, valid, 12),
            Err(RuntimeError::ChallengeUnavailable)
        ));
        assert_eq!(runtime.snapshot().unwrap().members.len(), 2);
        let fresh = fixture.challenge(&mut runtime, &keys, &grant, 13);
        assert!(matches!(
            fixture.call(&mut runtime, &keys, fresh, 14).unwrap(),
            RpcResponse::Active(_)
        ));
    }

    #[test]
    fn future_nonce_is_retained_through_its_last_valid_second() {
        let fixture = Fixture::new();
        let mut runtime = fixture.open();
        let signed = fixture.signed(&fixture.admin, RpcRequest::Snapshot, 130);
        let mut invalid = signed.clone();
        invalid.signature.push('\n');
        assert!(matches!(
            runtime.handle(invalid, "POST", signed.request.path(), 10),
            Err(RuntimeError::Authentication)
        ));
        runtime
            .handle(signed.clone(), "POST", signed.request.path(), 10)
            .unwrap();
        assert!(matches!(
            runtime.handle(signed.clone(), "POST", signed.request.path(), 250),
            Err(RuntimeError::Replay)
        ));
        assert!(matches!(
            runtime.handle(signed.clone(), "POST", signed.request.path(), 251),
            Err(RuntimeError::Authentication)
        ));
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 251)
            .unwrap();
        // The expired nonce left both the pool and its expiry index.
        assert_eq!(rows(&runtime, CONSUMED_NONCES.0), 1);
        assert_eq!(rows(&runtime, CONSUMED_NONCES.1), 1);
    }

    #[test]
    fn revoked_server_projects_empty_host_and_is_omitted_from_progress() {
        let mut fixture = Fixture::new();
        let mut runtime = fixture.open();
        let id = fixture.deny(&fixture.config.server_id, 10).id;
        assert!(
            fixture
                .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 11)
                .is_err()
        );
        let desired = runtime.desired_host_state(11).unwrap();
        assert!(desired.peers.is_empty());
        assert!(desired.ssh_authorizations.is_empty());
        runtime.acknowledge_applied(&desired.snapshot).unwrap();
        drop(runtime);
        fixture.config.boot_id = BootId::random().unwrap();
        let mut runtime = fixture.open();
        let boots = BTreeMap::from([(
            fixture.config.server_id.clone(),
            fixture.config.boot_id.clone(),
        )]);
        let progress = runtime
            .snapshot()
            .unwrap()
            .revocation_progress(&id, &boots, 12)
            .unwrap();
        assert!(!progress.pending_servers.contains(&fixture.config.server_id));
        assert!(!progress.applied_servers.contains(&fixture.config.server_id));
        assert!(progress.pending_servers.is_empty());
        assert!(progress.applied_servers.is_empty());
    }

    #[test]
    fn revoked_approver_cannot_resume_an_uncommitted_activation_journal() {
        let fixture = Fixture::new();
        let other = fixture.add_full_laptop();
        let mut runtime = fixture.open();
        let keys = LocalDeviceKeys::generate().unwrap();
        let grant = fixture.grant(&keys);
        fixture.approve(&mut runtime, &grant);
        let command = fixture.challenge(&mut runtime, &keys, &grant, 11);
        fixture.store.0.borrow_mut().fail_before_member = true;
        assert!(fixture.call(&mut runtime, &keys, command, 12).is_err());
        fixture
            .call(
                &mut runtime,
                &other,
                RpcRequest::Revoke {
                    id: RevocationId::random().unwrap(),
                    target: fixture.config.network.initial_admin.clone(),
                },
                13,
            )
            .unwrap();
        drop(runtime);
        let mut runtime = fixture.open();
        assert!(
            fixture
                .call(
                    &mut runtime,
                    &keys,
                    RpcRequest::Begin {
                        pending_id: grant.pending_id
                    },
                    14
                )
                .is_err()
        );
        assert_eq!(runtime.snapshot().unwrap().members.len(), 3);
    }

    #[test]
    fn observed_records_sanitize_dependents_and_preserve_acks() {
        let fixture = loop {
            let fixture = Fixture::new();
            if fixture.config.server_id < fixture.config.network.initial_admin {
                break fixture;
            }
        };
        let snapshot = fixture.store.0.borrow().snapshot.clone();
        let admin = snapshot
            .members
            .iter()
            .find(|member| member.device_id == fixture.config.network.initial_admin)
            .unwrap()
            .clone();
        let server = snapshot
            .members
            .iter()
            .find(|member| member.device_id == fixture.config.server_id)
            .unwrap()
            .clone();
        let mut bogus = admin.clone();
        bogus.device_id = "00".repeat(32).parse().unwrap();
        bogus.signature.clear();
        let dir = crate::private_tempdir();
        let db = Database::create(dir.path().join("observe.redb")).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut table = txn.open_table(OBSERVED_RECORDS).unwrap();
            for member in [&bogus, &server, &admin] {
                let id = member.device_id.to_string();
                let payload = serde_json::to_string(member).unwrap();
                table
                    .insert(("member", id.as_str()), payload.as_str())
                    .unwrap();
            }
        }
        let ack = Ack {
            revocation: RevocationId::random().unwrap(),
            server: fixture.config.server_id.clone(),
            boot: fixture.config.boot_id.clone(),
        };
        let incoming = RegistrySnapshot {
            network: fixture.config.network.clone(),
            members: Vec::new(),
            revocations: Vec::new(),
            acks: vec![ack.clone()],
        };
        let (changed, accepted) = observe_records(&txn, incoming, &fixture.config.network).unwrap();
        assert!(!changed);
        let mut expected = vec![admin.device_id, server.device_id];
        expected.sort();
        assert_eq!(
            accepted
                .members
                .iter()
                .map(|member| member.device_id.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(accepted.acks, vec![ack]);
    }

    #[test]
    fn observed_records_admit_dependents_delivered_before_their_signer() {
        let fixture = Fixture::new();
        let snapshot = fixture.store.0.borrow().snapshot.clone();
        let admin = snapshot
            .members
            .iter()
            .find(|member| member.device_id == fixture.config.network.initial_admin)
            .unwrap()
            .clone();
        let server = snapshot
            .members
            .iter()
            .find(|member| member.device_id == fixture.config.server_id)
            .unwrap()
            .clone();
        let dir = crate::private_tempdir();
        let db = Database::create(dir.path().join("order.redb")).unwrap();
        let txn = db.begin_write().unwrap();
        let ack = Ack {
            revocation: RevocationId::random().unwrap(),
            server: fixture.config.server_id.clone(),
            boot: fixture.config.boot_id.clone(),
        };
        let incoming = RegistrySnapshot {
            network: fixture.config.network.clone(),
            members: vec![server, admin],
            revocations: Vec::new(),
            acks: vec![ack.clone()],
        };
        let (changed, accepted) = observe_records(&txn, incoming, &fixture.config.network).unwrap();
        assert!(changed);
        assert_eq!(accepted.members.len(), 2);
        assert_eq!(accepted.acks, vec![ack]);
    }

    #[test]
    fn authentication_window_cannot_expand_after_nonce_garbage_collection() {
        let mut fixture = Fixture::new();
        fixture.config.limits.auth_window_seconds = 1;
        let mut runtime = fixture.open();
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 10)
            .unwrap();
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 12)
            .unwrap();
        drop(runtime);
        fixture.config.limits.auth_window_seconds = 120;
        let result = ServerRuntime::open(
            fixture.store.clone(),
            LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
            fixture.config.clone(),
            &fixture.journal(),
            |_, _| Ok(()),
        );
        assert!(matches!(
            result,
            Err(RuntimeError::Conflict("local runtime identity"))
        ));
    }
}
