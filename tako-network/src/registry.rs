use crate::{
    BootId, DeviceId, DeviceKind, DeviceName, EnrollmentRequest, Error, KeyFingerprint, NetworkId,
    ProjectEnv, Result, RevocationId, SshPublicKey, SshUser, VerifiedEnrollment, error::invalid,
};
use openssl::x509::X509;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};

pub const MEMBER_RECORD_NAMESPACE: &str = "tako-network-member-record-v0";
pub const REVOCATION_RECORD_NAMESPACE: &str = "tako-network-revocation-record-v0";

#[cfg(test)]
thread_local! {
    pub(crate) static RECORD_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkDescriptor {
    pub id: NetworkId,
    pub name: crate::NetworkName,
    pub initial_admin: DeviceId,
}

/// What a member may do in its network.
///
/// `Full` members (every server, and clients added without a restriction) may do
/// everything: read and publish every secret, deploy any app, invite and revoke
/// members, add servers, open the `tako` shell and join the private network.
/// `Deploy` clients may only release code to the listed app environments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permissions {
    Full,
    Deploy(BTreeSet<ProjectEnv>),
    /// Membership alone grants nothing. Each request needs a live device grant.
    Platform {
        workspace: String,
        member: String,
    },
}

/// The account a full member's SSH key opens on servers.
pub const SSH_USER: &str = "tako";

impl Permissions {
    pub fn deploy(scopes: impl IntoIterator<Item = ProjectEnv>) -> Self {
        Self::Deploy(scopes.into_iter().collect())
    }

    pub fn validate(&self) -> Result<()> {
        if let Self::Deploy(scopes) = self
            && scopes.len() > 1024
        {
            return Err(invalid("deployment permissions", "too many scopes"));
        }
        Ok(())
    }

    pub fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    /// Whether this member may release code to `scope`.
    pub fn can_deploy(&self, scope: &ProjectEnv) -> bool {
        match self {
            Self::Full => true,
            Self::Deploy(scopes) => scopes.contains(scope),
            Self::Platform { .. } => false,
        }
    }

    /// Whether this member may deploy anything at all.
    pub fn deploys(&self) -> bool {
        match self {
            Self::Full => true,
            Self::Deploy(scopes) => !scopes.is_empty(),
            Self::Platform { .. } => false,
        }
    }

    /// The scopes of a deploy client; `None` for full members.
    pub fn deploy_scopes(&self) -> Option<&BTreeSet<ProjectEnv>> {
        match self {
            Self::Full => None,
            Self::Deploy(scopes) => Some(scopes),
            Self::Platform { .. } => {
                static EMPTY: BTreeSet<ProjectEnv> = BTreeSet::new();
                Some(&EMPTY)
            }
        }
    }

    /// The server account this member's SSH key opens, if any.
    pub fn ssh_user(&self) -> Option<SshUser> {
        self.is_full()
            .then(|| SSH_USER.parse().expect("valid SSH user"))
    }

    /// Only full members invite, and they may invite anyone.
    pub(crate) fn can_delegate(&self, _child: &Self) -> bool {
        self.is_full()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerInfo {
    pub wireguard_endpoint: SocketAddr,
    pub ssh_host_key: SshPublicKey,
    pub ssh_port: u16,
    pub https_certificate_pem: Option<String>,
    pub https_spki_sha256: Option<KeyFingerprint>,
    pub https_port: u16,
}

impl ServerInfo {
    pub fn https_spki_fingerprint(&self) -> Result<Option<KeyFingerprint>> {
        self.https_certificate_pem
            .as_deref()
            .map(|pem| {
                let certificate = parse_certificate(pem, "HTTPS certificate")?;
                Ok(KeyFingerprint::of_bytes(
                    &certificate.public_key()?.public_key_to_der()?,
                ))
            })
            .transpose()
    }

    pub fn validate(&self) -> Result<()> {
        Self::validate_endpoint(self.wireguard_endpoint, self.ssh_port, self.https_port)?;
        let derived_spki = self.https_spki_fingerprint()?;
        if self
            .https_spki_sha256
            .as_ref()
            .is_some_and(|pin| Some(pin) != derived_spki.as_ref())
        {
            return Err(invalid("HTTPS SPKI", "must match the supplied certificate"));
        }
        Ok(())
    }
    pub fn validate_endpoint(endpoint: SocketAddr, ssh_port: u16, https_port: u16) -> Result<()> {
        let ip = endpoint.ip().to_canonical();
        if ip.is_unspecified()
            || ip.is_loopback()
            || ip.is_multicast()
            || matches!(ip, std::net::IpAddr::V4(ip) if ip.is_broadcast())
            || matches!(endpoint, SocketAddr::V6(address) if address.scope_id() != 0 || address.flowinfo() != 0)
            || endpoint.port() == 0
            || ssh_port == 0
            || https_port == 0
        {
            return Err(invalid(
                "server endpoint",
                "expected a unicast endpoint and nonzero ports",
            ));
        }
        Ok(())
    }
}

pub const MAX_CERTIFICATE_PEM_BYTES: usize = 16 * 1024;

fn parse_certificate(pem: &str, field: &'static str) -> Result<X509> {
    if pem.is_empty() || pem.len() > MAX_CERTIFICATE_PEM_BYTES {
        return Err(invalid(field, "expected at most 16 KiB of certificate PEM"));
    }
    let certificate = X509::from_pem(pem.as_bytes())
        .map_err(|_| invalid(field, "invalid X.509 certificate PEM"))?;
    let canonical = certificate.to_pem()?;
    let canonical = std::str::from_utf8(&canonical)
        .map_err(|_| invalid(field, "invalid certificate encoding"))?;
    if pem.replace("\r\n", "\n").trim() != canonical.trim() {
        return Err(invalid(
            field,
            "expected one certificate with no extra PEM blocks or data",
        ));
    }
    Ok(certificate)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum MemberKind {
    Laptop,
    Server(ServerInfo),
}
impl MemberKind {
    pub fn device_kind(&self) -> DeviceKind {
        match self {
            Self::Laptop => DeviceKind::Laptop,
            Self::Server(_) => DeviceKind::Server,
        }
    }
}

/// An immutable admission asserted by a trusted server agent, not client input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub network_id: NetworkId,
    pub device_id: DeviceId,
    pub request: EnrollmentRequest,
    pub kind: MemberKind,
    pub permissions: Permissions,
    pub approved_by: Option<DeviceId>,
    /// A root of authority with no approver, admitted by a host operator.
    pub independent_root: bool,
    pub wg_verified: bool,
    pub created_at: u64,
    /// Monotonic record order within the journal, independent of clock seconds.
    pub sequence: u64,
    pub expires_at: Option<u64>,
    /// The client this laptop is a key of, asserted by the admitting server.
    /// Each `client add` admits a new member under the same name. Every laptop
    /// has one; servers have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<DeviceName>,
    /// The cluster/server or self identity that signed this immutable record.
    pub signed_by: DeviceId,
    pub signature: String,
}

fn member_signing_bytes(member: &Member) -> Result<Vec<u8>> {
    let mut copy = member.clone();
    copy.signature.clear();
    Ok(serde_json::to_vec(&copy)?)
}

impl Member {
    pub fn sign(&mut self, keys: &crate::LocalDeviceKeys, signer: DeviceId) -> Result<()> {
        self.signed_by = signer;
        self.signature.clear();
        self.signature = keys.sign(MEMBER_RECORD_NAMESPACE, &member_signing_bytes(self)?)?;
        Ok(())
    }

    pub fn verify_signature(&self, signer: &EnrollmentRequest) -> Result<()> {
        if self.signature.is_empty() {
            return Err(invalid("member signature", "missing"));
        }
        signer.verify_signature(
            MEMBER_RECORD_NAMESPACE,
            &member_signing_bytes(self)?,
            &self.signature,
        )
    }

    pub(crate) fn validate_record(
        &self,
        network: &NetworkDescriptor,
        signer: &EnrollmentRequest,
    ) -> Result<()> {
        #[cfg(test)]
        RECORD_CHECKS.set(RECORD_CHECKS.get() + 1);
        if self.network_id != network.id {
            return Err(invalid("member network", "different network"));
        }
        if self.sequence == 0 {
            return Err(invalid("member", "missing monotonic sequence"));
        }
        if self.signed_by == self.device_id
            && !(self.device_id == network.initial_admin
                && self.approved_by.is_none()
                && !self.independent_root)
        {
            return Err(invalid(
                "member signature",
                "non-root records require another admitted signer",
            ));
        }
        self.validate_fields()?;
        self.verify_signature(signer)
    }

    pub fn allowed_ip(&self) -> String {
        format!(
            "{}/128",
            self.network_id.address(&self.request.wg_public_key)
        )
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_fields()?;
        if self.signed_by == self.device_id {
            self.verify_signature(&self.request)?;
        }
        Ok(())
    }

    pub fn validate_fields(&self) -> Result<()> {
        self.permissions.validate()?;
        self.request.verify()?;
        if self.device_id != self.request.device_id_for(&self.network_id)?
            || self.kind.device_kind() != self.request.kind
        {
            return Err(invalid(
                "member",
                "network, kind, or ID does not match enrollment",
            ));
        }
        if matches!(self.kind, MemberKind::Laptop) != self.client.is_some() {
            return Err(invalid(
                "member client",
                "laptops are admitted under a client name; servers have none",
            ));
        }
        if self
            .expires_at
            .is_some_and(|expiry| expiry <= self.created_at)
            || self
                .request
                .expires_at
                .is_some_and(|expiry| expiry <= self.created_at)
        {
            return Err(invalid(
                "member expiry",
                "approval must precede request and membership expiry",
            ));
        }
        if self.independent_root && !self.permissions.is_full() {
            return Err(invalid("independent root", "requires full access"));
        }
        if self.client.is_some() && !matches!(self.kind, MemberKind::Laptop) {
            return Err(invalid("client name", "only clients have one"));
        }
        if self.approved_by.as_ref() == Some(&self.device_id)
            || (self.independent_root && self.approved_by.is_some())
        {
            return Err(invalid(
                "approval authority",
                "independent roots require local-operator admission; devices cannot approve themselves",
            ));
        }
        if let MemberKind::Server(server) = &self.kind {
            server.validate()?;
        }
        Ok(())
    }

    fn live(&self, now: u64) -> bool {
        self.created_at <= now && self.expires_at.is_none_or(|expiry| now < expiry)
    }

    fn delegated_by(&self, parent: &Member) -> bool {
        parent.sequence < self.sequence
            && parent.permissions.can_delegate(&self.permissions)
            && match (parent.expires_at, self.expires_at) {
                (Some(parent), Some(child)) => child <= parent,
                (Some(_), None) => false,
                (None, _) => true,
            }
    }
}

/// Where a member stands in a local view of the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberStatus {
    Active,
    /// Revoked, and a later key of the same client exists.
    Replaced,
    Revoked,
    Expired,
    /// Approved by a device that was not valid at the time.
    Invalid,
    /// Admitted concurrently with an earlier key of the same client name.
    Conflict,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub kind: MemberKind,
    pub permissions: Permissions,
    pub approved_by: Option<DeviceId>,
    /// Requires the separate independently authenticated local-operator entry point.
    pub independent_root: bool,
    pub created_at: u64,
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<DeviceName>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revocation {
    pub id: RevocationId,
    pub target: DeviceId,
    pub wg_fingerprint: KeyFingerprint,
    pub ssh_fingerprint: KeyFingerprint,
    pub captured_servers: BTreeSet<DeviceId>,
    pub by: DeviceId,
    pub created_at: u64,
    /// Monotonic record order, independent of clock seconds.
    pub sequence: u64,
    pub signed_by: DeviceId,
    pub signature: String,
}

fn revocation_signing_bytes(revocation: &Revocation) -> Result<Vec<u8>> {
    let mut copy = revocation.clone();
    copy.signature.clear();
    Ok(serde_json::to_vec(&copy)?)
}

impl Revocation {
    /// The denial of `member`'s device and keys. This checks no authority; use
    /// [`RegistrySnapshot::plan_revocation`] for that.
    pub fn of(
        id: RevocationId,
        member: &Member,
        by: DeviceId,
        captured_servers: BTreeSet<DeviceId>,
        created_at: u64,
        sequence: u64,
        keys: &crate::LocalDeviceKeys,
        signer: DeviceId,
    ) -> Result<Self> {
        let mut revocation = Self {
            id,
            target: member.device_id.clone(),
            wg_fingerprint: member.request.wg_public_key.fingerprint(),
            ssh_fingerprint: member.request.ssh_public_key.fingerprint()?,
            captured_servers,
            by,
            created_at,
            sequence,
            signed_by: signer,
            signature: String::new(),
        };
        revocation.signature = keys.sign(
            REVOCATION_RECORD_NAMESPACE,
            &revocation_signing_bytes(&revocation)?,
        )?;
        Ok(revocation)
    }

    pub fn sign(&mut self, keys: &crate::LocalDeviceKeys, signer: DeviceId) -> Result<()> {
        self.signed_by = signer;
        self.signature.clear();
        self.signature = keys.sign(
            REVOCATION_RECORD_NAMESPACE,
            &revocation_signing_bytes(self)?,
        )?;
        Ok(())
    }

    pub(crate) fn validate_record(&self, signer: &EnrollmentRequest) -> Result<()> {
        #[cfg(test)]
        RECORD_CHECKS.set(RECORD_CHECKS.get() + 1);
        if self.sequence == 0 {
            return Err(invalid("revocation", "missing monotonic sequence"));
        }
        self.verify_signature(signer)
    }

    pub fn verify_signature(&self, signer: &EnrollmentRequest) -> Result<()> {
        if self.signature.is_empty() {
            return Err(invalid("revocation signature", "missing"));
        }
        signer.verify_signature(
            REVOCATION_RECORD_NAMESPACE,
            &revocation_signing_bytes(self)?,
            &self.signature,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ack {
    pub revocation: RevocationId,
    pub server: DeviceId,
    pub boot: BootId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySnapshot {
    pub network: NetworkDescriptor,
    pub members: Vec<Member>,
    pub revocations: Vec<Revocation>,
    pub acks: Vec<Ack>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationProgress {
    pub applied_servers: BTreeSet<DeviceId>,
    pub pending_servers: BTreeSet<DeviceId>,
}

/// Bindings of verified, non-revoked members. A rejected record must leave
/// all three indexes unchanged so it cannot block a later valid record.
#[derive(Default)]
pub(crate) struct MemberBindings {
    wg_keys: BTreeMap<crate::WgPublicKey, DeviceId>,
    ssh_keys: BTreeMap<SshPublicKey, DeviceId>,
    addresses: BTreeMap<std::net::Ipv6Addr, DeviceId>,
}

impl MemberBindings {
    pub(crate) fn from_registry(registry: &RegistrySnapshot) -> Result<Self> {
        let mut bindings = Self::default();
        for member in &registry.members {
            bindings.insert(registry, member)?;
        }
        Ok(bindings)
    }

    pub(crate) fn insert(&mut self, registry: &RegistrySnapshot, member: &Member) -> Result<()> {
        if !member.wg_verified || registry.denied(member)? {
            return Ok(());
        }
        let id = &member.device_id;
        let wg = &member.request.wg_public_key;
        let ssh = &member.request.ssh_public_key;
        if self.wg_keys.get(wg).is_some_and(|bound| bound != id)
            || self.ssh_keys.get(ssh).is_some_and(|bound| bound != id)
        {
            return Err(Error::Conflict("public key binding"));
        }
        let address = registry.network.id.address(wg);
        if self
            .addresses
            .get(&address)
            .is_some_and(|bound| bound != id)
        {
            return Err(Error::Conflict("IPv6 address"));
        }
        self.wg_keys.insert(wg.clone(), id.clone());
        self.ssh_keys.insert(ssh.clone(), id.clone());
        self.addresses.insert(address, id.clone());
        Ok(())
    }
}

impl RegistrySnapshot {
    /// Next persisted logical record order. Same-second wall timestamps never
    /// decide approval/revocation ordering.
    pub fn next_sequence(&self) -> Result<u64> {
        let max = self
            .members
            .iter()
            .map(|member| member.sequence)
            .chain(
                self.revocations
                    .iter()
                    .map(|revocation| revocation.sequence),
            )
            .max()
            .unwrap_or(0);
        max.checked_add(1)
            .ok_or_else(|| invalid("registry sequence", "counter overflow"))
    }

    pub fn validate(&self) -> Result<()> {
        // Bound row counts and per-record sizes before expensive proof checks.
        if self.members.len() + self.revocations.len() + self.acks.len() + 1
            > crate::registry_store::MAX_REGISTRY_ROWS
        {
            return Err(invalid("registry snapshot", "too many rows"));
        }
        for member in &self.members {
            if serde_json::to_vec(member)?.len() > crate::registry_store::MAX_RECORD_BYTES {
                return Err(invalid("member", "record too large"));
            }
        }
        for revocation in &self.revocations {
            if serde_json::to_vec(revocation)?.len() > crate::registry_store::MAX_REVOCATION_BYTES {
                return Err(invalid("revocation", "record too large"));
            }
        }
        let mut all_members = BTreeMap::new();
        for member in &self.members {
            if all_members
                .insert(&member.device_id, member)
                .is_some_and(|previous| previous != member)
            {
                return Err(Error::Conflict("member"));
            }
        }
        for member in &self.members {
            let signer = all_members
                .get(&member.signed_by)
                .ok_or_else(|| invalid("member signature", "unknown signer"))?;
            member.validate_record(&self.network, &signer.request)?;
        }
        let mut revocations = BTreeMap::new();
        for revocation in &self.revocations {
            let signer = all_members
                .get(&revocation.signed_by)
                .ok_or_else(|| invalid("revocation signature", "unknown signer"))?;
            revocation.validate_record(&signer.request)?;
            if revocations
                .insert(&revocation.id, revocation)
                .is_some_and(|previous| previous != revocation)
            {
                return Err(Error::Conflict("revocation"));
            }
        }
        MemberBindings::from_registry(self)?;
        Ok(())
    }

    fn denied(&self, member: &Member) -> Result<bool> {
        self.denied_by(member, u64::MAX)
    }

    /// Whether a revocation recorded at or before `at_sequence` denies `member`.
    fn denied_by(&self, member: &Member, at_sequence: u64) -> Result<bool> {
        Ok(self.denials_for(member, at_sequence)?.next().is_some())
    }

    pub(crate) fn denials_for<'a>(
        &'a self,
        member: &'a Member,
        at_sequence: u64,
    ) -> Result<impl Iterator<Item = &'a Revocation>> {
        let wg = member.request.wg_public_key.fingerprint();
        let ssh = member.request.ssh_public_key.fingerprint()?;
        Ok(self.revocations.iter().filter(move |denial| {
            denial.sequence <= at_sequence
                && (denial.target == member.device_id
                    || denial.wg_fingerprint == wg
                    || denial.ssh_fingerprint == ssh)
        }))
    }

    /// Evidence that denies this server directly or invalidates its admission.
    /// A denial of an approver matters only if it predates that approval.
    pub(crate) fn approval_denials<'a>(
        &'a self,
        mut member: &'a Member,
        now: u64,
    ) -> Result<Vec<Revocation>> {
        let _ = now;
        let members: BTreeMap<_, _> = self
            .members
            .iter()
            .filter(|member| member.wg_verified)
            .map(|member| (&member.device_id, member))
            .collect();
        let mut seen = BTreeSet::new();
        let mut evidence = BTreeMap::new();
        let mut at = u64::MAX;
        while seen.insert(member.device_id.clone()) {
            for denial in self.denials_for(member, at)? {
                evidence.insert(&denial.id, denial);
            }
            let Some(approver) = member
                .approved_by
                .as_ref()
                .and_then(|parent| members.get(parent))
            else {
                break;
            };
            at = member.sequence;
            member = approver;
        }
        Ok(evidence.into_values().cloned().collect())
    }

    /// Whether `member` was validly approved. An approval stays valid once made:
    /// the approver must have been live, unrevoked and itself validly approved
    /// when it approved `member`. Revoking an approver later does not affect the
    /// members it approved.
    fn approval_valid<'a>(
        &'a self,
        member: &'a Member,
        verified: &BTreeMap<&'a DeviceId, &'a Member>,
        memo: &mut BTreeMap<&'a DeviceId, Option<bool>>,
    ) -> Result<bool> {
        match memo.get(&member.device_id) {
            Some(Some(valid)) => return Ok(*valid),
            // An approval cycle never reaches a root.
            Some(None) => return Ok(false),
            None => {}
        }
        memo.insert(&member.device_id, None);
        let valid = match &member.approved_by {
            None if member.independent_root => true,
            None => member.device_id == self.network.initial_admin && member.permissions.is_full(),
            Some(parent) => match verified.get(parent) {
                Some(parent) => {
                    member.delegated_by(parent)
                        && parent.live(member.created_at)
                        && !self.denied_by(parent, member.sequence)?
                        && self.approval_valid(parent, verified, memo)?
                }
                None => false,
            },
        };
        memo.insert(&member.device_id, Some(valid));
        Ok(valid)
    }

    /// Evaluate a local view. This is not a global-freshness or enforcement guarantee.
    pub fn effective_members(&self, now: u64) -> Result<BTreeMap<DeviceId, &Member>> {
        Ok(self
            .member_statuses(now)?
            .into_iter()
            .filter(|(_, (_, status))| *status == MemberStatus::Active)
            .map(|(id, (member, _))| (id, member))
            .collect())
    }

    /// Every admitted member's status in this local view.
    pub fn member_statuses(&self, now: u64) -> Result<BTreeMap<DeviceId, (&Member, MemberStatus)>> {
        self.validate()?;
        let verified: BTreeMap<&DeviceId, &Member> = self
            .members
            .iter()
            .filter(|member| member.wg_verified)
            .map(|member| (&member.device_id, member))
            .collect();
        let names = self.client_names();
        let mut memo = BTreeMap::new();
        let mut statuses = BTreeMap::new();
        for member in verified.values().copied() {
            let status = if self.denied(member)? {
                let replaced = matches!(member.kind, MemberKind::Laptop)
                    && verified.values().any(|other| {
                        other.device_id != member.device_id
                            && (other.sequence, &other.device_id)
                                > (member.sequence, &member.device_id)
                            && names.get(&other.device_id) == names.get(&member.device_id)
                    });
                if replaced {
                    MemberStatus::Replaced
                } else {
                    MemberStatus::Revoked
                }
            } else if !member.live(now) {
                MemberStatus::Expired
            } else if !self.approval_valid(member, &verified, &mut memo)? {
                MemberStatus::Invalid
            } else {
                MemberStatus::Active
            };
            statuses.insert(member.device_id.clone(), (member, status));
        }
        // Two servers can each admit a key for one name before they replicate.
        // Every node keeps the earliest admission and sets the others aside.
        let mut holders: BTreeMap<String, (u64, DeviceId)> = BTreeMap::new();
        for (id, (member, status)) in &statuses {
            if *status != MemberStatus::Active || !matches!(member.kind, MemberKind::Laptop) {
                continue;
            }
            let Some(name) = names.get(id) else { continue };
            let key = (member.sequence, id.clone());
            holders
                .entry(name.to_ascii_lowercase())
                .and_modify(|holder| {
                    if key < *holder {
                        *holder = key.clone();
                    }
                })
                .or_insert(key);
        }
        for (id, (member, status)) in statuses.iter_mut() {
            if *status == MemberStatus::Active
                && matches!(member.kind, MemberKind::Laptop)
                && names.get(id).is_some_and(|name| {
                    holders
                        .get(&name.to_ascii_lowercase())
                        .is_some_and(|(_, holder)| holder != id)
                })
            {
                *status = MemberStatus::Conflict;
            }
        }
        Ok(statuses)
    }

    /// The client name of every admitted laptop.
    pub fn client_names(&self) -> BTreeMap<DeviceId, String> {
        self.members
            .iter()
            .filter(|member| member.wg_verified && matches!(member.kind, MemberKind::Laptop))
            .filter_map(|member| {
                let client = member.client.as_ref()?;
                Some((member.device_id.clone(), client.to_string()))
            })
            .collect()
    }

    pub fn permissions(&self, device: &DeviceId, now: u64) -> Result<&Permissions> {
        self.effective_members(now)?
            .get(device)
            .map(|member| &member.permissions)
            .ok_or_else(|| Error::NotEffective(device.clone()))
    }

    pub fn is_full(&self, device: &DeviceId, now: u64) -> Result<bool> {
        Ok(self
            .effective_members(now)?
            .get(device)
            .is_some_and(|member| member.permissions.is_full()))
    }

    pub fn approve(
        &self,
        verified: VerifiedEnrollment,
        approval: Approval,
        keys: &crate::LocalDeviceKeys,
        signer: DeviceId,
    ) -> Result<Member> {
        self.approve_with_authority(verified, approval, false, keys, signer)
    }

    /// Only call after authenticating a local operator independently of network
    /// device grants, such as a protected root console. A device's full access
    /// is insufficient. This also supports recovery without live full clients.
    pub fn approve_independent_root(
        &self,
        verified: VerifiedEnrollment,
        approval: Approval,
        keys: &crate::LocalDeviceKeys,
        signer: DeviceId,
    ) -> Result<Member> {
        if !approval.independent_root || approval.approved_by.is_some() {
            return Err(Error::PermissionDenied(
                "independent approval requires explicit local-operator authority",
            ));
        }
        self.approve_with_authority(verified, approval, true, keys, signer)
    }

    fn approve_with_authority(
        &self,
        verified: VerifiedEnrollment,
        approval: Approval,
        local_operator: bool,
        keys: &crate::LocalDeviceKeys,
        signer: DeviceId,
    ) -> Result<Member> {
        let effective = self.effective_members(approval.created_at)?;
        let sequence = self.next_sequence()?.max(approval.created_at);
        let mut member = Member {
            network_id: verified.network_id,
            device_id: verified.device_id,
            request: verified.request,
            kind: approval.kind,
            permissions: approval.permissions,
            approved_by: approval.approved_by,
            independent_root: approval.independent_root,
            wg_verified: true,
            created_at: approval.created_at,
            sequence,
            expires_at: approval.expires_at,
            client: approval.client,
            signed_by: signer.clone(),
            signature: String::new(),
        };
        member.sign(keys, signer)?;
        member.validate_fields()?;
        if let Some(existing) =
            self.validate_approval_record(&member, &effective, local_operator)?
        {
            return Ok(existing);
        }
        Ok(member)
    }

    fn validate_approval_record(
        &self,
        member: &Member,
        effective: &BTreeMap<DeviceId, &Member>,
        local_operator: bool,
    ) -> Result<Option<Member>> {
        if member.network_id != self.network.id {
            return Err(invalid("approval network", "different network"));
        }
        if self.denied(member)? {
            return Err(Error::PermissionDenied("revocation overrides approval"));
        }
        if member.independent_root && !local_operator {
            return Err(Error::PermissionDenied(
                "device grants cannot create independent roots",
            ));
        }
        match &member.approved_by {
            None if local_operator && member.independent_root => {}
            None => {
                if member.device_id != self.network.initial_admin
                    || !member.permissions.is_full()
                    || !self.members.is_empty()
                {
                    return Err(Error::PermissionDenied(
                        "only the network's first device can bootstrap an empty registry",
                    ));
                }
            }
            Some(by) => {
                let parent = effective
                    .get(by)
                    .ok_or_else(|| Error::NotEffective(by.clone()))?;
                if !member.delegated_by(parent) {
                    return Err(Error::PermissionDenied(
                        "approval exceeds delegated authority or expiry",
                    ));
                }
            }
        }
        // A client name holds one active key. Replacing a key revokes the old one
        // before the new one is admitted.
        if let Some(client) = &member.client {
            let names = self.client_names();
            if effective.values().any(|existing| {
                existing.device_id != member.device_id
                    && names
                        .get(&existing.device_id)
                        .is_some_and(|name| name.eq_ignore_ascii_case(client.as_str()))
            }) {
                return Err(Error::Conflict("client name"));
            }
        }
        // Server names are private DNS names, so active servers must not share one.
        if matches!(member.kind, MemberKind::Server(_))
            && effective.values().any(|existing| {
                existing.device_id != member.device_id
                    && matches!(existing.kind, MemberKind::Server(_))
                    && existing
                        .request
                        .name
                        .as_str()
                        .eq_ignore_ascii_case(member.request.name.as_str())
            })
        {
            return Err(Error::Conflict("server name"));
        }
        for existing in self.members.iter().filter(|member| member.wg_verified) {
            if existing.device_id == member.device_id {
                let mut comparable = existing.clone();
                comparable.sequence = member.sequence;
                comparable.signature = member.signature.clone();
                return if comparable == *member {
                    Ok(Some(existing.clone()))
                } else {
                    Err(Error::Conflict("member"))
                };
            }
            if existing.request.wg_public_key == member.request.wg_public_key
                || existing.request.ssh_public_key == member.request.ssh_public_key
            {
                return Err(Error::Conflict("public key binding"));
            }
            if existing.network_id.address(&existing.request.wg_public_key)
                == member.network_id.address(&member.request.wg_public_key)
            {
                return Err(Error::Conflict("IPv6 address"));
            }
        }
        Ok(None)
    }

    /// Revalidate a retained activation candidate against the current snapshot
    /// without generating a new sequence number or signature.
    pub(crate) fn confirm_retained_candidate(
        &self,
        member: &Member,
        now: u64,
        local_operator: bool,
    ) -> Result<()> {
        member.validate_fields()?;
        let effective = self.effective_members(now)?;
        self.validate_approval_record(member, &effective, local_operator)?;
        Ok(())
    }

    /// Revalidates an already signed revocation plan against the current view.
    pub(crate) fn confirm_revocation(
        &self,
        revocation: &Revocation,
        by: &DeviceId,
        now: u64,
    ) -> Result<()> {
        if &revocation.by != by {
            return Err(Error::Conflict("revocation"));
        }
        if !self.permissions(by, now)?.is_full() {
            return Err(Error::PermissionDenied("revocation requires full access"));
        }
        if by == &revocation.target {
            return Err(Error::PermissionDenied("a device cannot revoke itself"));
        }
        let member = self
            .members
            .iter()
            .find(|member| member.wg_verified && member.device_id == revocation.target)
            .ok_or_else(|| Error::NotEffective(revocation.target.clone()))?;
        if member.request.wg_public_key.fingerprint() != revocation.wg_fingerprint
            || member.request.ssh_public_key.fingerprint()? != revocation.ssh_fingerprint
        {
            return Err(Error::Conflict("revocation"));
        }
        let effective = self.effective_members(now)?;
        if effective.contains_key(&revocation.target)
            && matches!(member.kind, MemberKind::Laptop)
            && member.permissions.is_full()
            && !effective.values().any(|other| {
                &other.device_id != &revocation.target
                    && matches!(other.kind, MemberKind::Laptop)
                    && other.permissions.is_full()
            })
        {
            return Err(Error::PermissionDenied(
                "revoking the last full client would leave the network without one",
            ));
        }
        if effective.contains_key(&revocation.target)
            && matches!(member.kind, MemberKind::Server(_))
            && member.permissions.is_full()
            && !effective.values().any(|other| {
                &other.device_id != &revocation.target
                    && matches!(other.kind, MemberKind::Server(_))
                    && other.permissions.is_full()
            })
        {
            return Err(Error::PermissionDenied(
                "revoking the last full server would leave the network without one",
            ));
        }
        if let Some(previous) = self
            .revocations
            .iter()
            .find(|previous| previous.id == revocation.id)
        {
            let mut comparable = previous.clone();
            comparable.sequence = revocation.sequence;
            comparable.signature = revocation.signature.clone();
            if comparable != *revocation {
                return Err(Error::Conflict("revocation"));
            }
        }
        Ok(())
    }

    pub fn plan_revocation(
        &self,
        id: RevocationId,
        by: &DeviceId,
        target: &DeviceId,
        now: u64,
        keys: &crate::LocalDeviceKeys,
        signer: DeviceId,
    ) -> Result<Revocation> {
        if !self.permissions(by, now)?.is_full() {
            return Err(Error::PermissionDenied("revocation requires full access"));
        }
        if by == target {
            return Err(Error::PermissionDenied("a device cannot revoke itself"));
        }
        let member = self
            .members
            .iter()
            .find(|member| member.wg_verified && &member.device_id == target)
            .ok_or_else(|| Error::NotEffective(target.clone()))?;
        // Revocation does not cascade, but the network must keep someone who can
        // manage it. Host recovery remains for a network that lost every client.
        let effective = self.effective_members(now)?;
        if effective.contains_key(target)
            && matches!(member.kind, MemberKind::Laptop)
            && member.permissions.is_full()
            && !effective.values().any(|other| {
                &other.device_id != target
                    && matches!(other.kind, MemberKind::Laptop)
                    && other.permissions.is_full()
            })
        {
            return Err(Error::PermissionDenied(
                "revoking the last full client would leave the network without one",
            ));
        }
        // A network profile needs at least one effective server pin. Host
        // recovery can enroll a replacement only through a protected console.
        if effective.contains_key(target)
            && matches!(member.kind, MemberKind::Server(_))
            && member.permissions.is_full()
            && !effective.values().any(|other| {
                &other.device_id != target
                    && matches!(other.kind, MemberKind::Server(_))
                    && other.permissions.is_full()
            })
        {
            return Err(Error::PermissionDenied(
                "revoking the last full server would leave the network without one",
            ));
        }
        let sequence = self.next_sequence()?.max(now);
        let revocation = Revocation::of(
            id,
            member,
            by.clone(),
            self.server_ids(),
            now,
            sequence,
            keys,
            signer,
        )?;
        if let Some(previous) = self
            .revocations
            .iter()
            .find(|previous| previous.id == revocation.id)
        {
            let mut comparable = previous.clone();
            comparable.sequence = revocation.sequence;
            comparable.signature = revocation.signature.clone();
            if comparable != revocation {
                return Err(Error::Conflict("revocation"));
            }
            return Ok(previous.clone());
        }
        Ok(revocation)
    }

    fn server_ids(&self) -> BTreeSet<DeviceId> {
        self.members
            .iter()
            .filter(|member| member.wg_verified && matches!(member.kind, MemberKind::Server(_)))
            .map(|member| member.device_id.clone())
            .collect()
    }

    /// `current_boots` contains fresh authenticated readiness reports from reachable
    /// agents with successful reconciliation. Remove entries after enforcement failure.
    /// Historical ACKs alone never establish present enforcement or retirement.
    ///
    /// Revoked, expired, or removed servers are not required to acknowledge.
    /// Servers that stay offline past `REVOCATION_ACK_TIMEOUT_SECONDS` are omitted
    /// so one lost host cannot wedge progress for the whole network.
    pub fn revocation_progress(
        &self,
        id: &RevocationId,
        current_boots: &BTreeMap<DeviceId, BootId>,
        now: u64,
    ) -> Result<RevocationProgress> {
        self.validate()?;
        let revocation = self
            .revocations
            .iter()
            .find(|revocation| &revocation.id == id)
            .ok_or(Error::UnknownRevocation)?;
        let effective = self.effective_members(now)?;
        let servers: BTreeSet<DeviceId> = effective
            .values()
            .filter(|member| matches!(member.kind, MemberKind::Server(_)))
            .map(|member| member.device_id.clone())
            .collect();
        let mut required = BTreeSet::new();
        for server in revocation.captured_servers.iter().chain(servers.iter()) {
            if !servers.contains(server) {
                continue;
            }
            if !current_boots.contains_key(server)
                && now.saturating_sub(revocation.created_at) >= REVOCATION_ACK_TIMEOUT_SECONDS
            {
                continue;
            }
            required.insert(server.clone());
        }
        let (applied_servers, pending_servers) = required.into_iter().partition(|server| {
            current_boots.get(server).is_some_and(|boot| {
                self.acks
                    .iter()
                    .any(|ack| &ack.revocation == id && &ack.server == server && &ack.boot == boot)
            })
        });
        Ok(RevocationProgress {
            applied_servers,
            pending_servers,
        })
    }
}

/// How long an unreachable server remains in revocation progress before it is
/// omitted from the quorum. It can never wedge progress indefinitely.
pub const REVOCATION_ACK_TIMEOUT_SECONDS: u64 = 3600;
