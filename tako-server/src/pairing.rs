//! Host-console issuance and the pre-admission state machine. The server data
//! owner controls these files. Neither the service nor its errors log requests.
use std::{
    error::Error,
    io::Write,
    net::SocketAddr,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use clap::Subcommand;
use serde::{Deserialize, Serialize};
use tako_network::{
    BootstrapRequest, BootstrapResponse, DeviceId, DeviceName, KeyFingerprint, NetworkId,
    NodeConfig, RequestId,
    api::RpcRequest,
    invitation::InvitationToken,
    node_config::{NODE_CONFIG_FILE, protected::Directory},
    pairing::{PairingAction, PairingRequest, PairingToken, TOKEN_LIFETIME, check_listener},
};
use zeroize::Zeroizing;

mod listener;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const IDENTITY: &str = "pairing-identity.json";
const STATE: &str = "pairing-state.json";
const LOCK: &str = "pairing.lock";

#[derive(Subcommand)]
pub enum PairingCommand {
    /// Listen only for pinned host pairing requests until enrollment commits
    Serve {
        #[arg(long, default_value_t = 443)]
        listen_port: u16,
    },
    /// Issue a one-time capability on the host console
    Issue {
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        wireguard_endpoint: SocketAddr,
        #[arg(long, default_value_t = 443)]
        https_port: u16,
        #[arg(long, default_value_t = 443)]
        listen_port: u16,
        #[arg(long, default_value_t = 22)]
        ssh_port: u16,
        /// Emit only the token to a protected installer-controlled descriptor
        #[arg(long)]
        token_only: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    version: u8,
    certificate: Vec<u8>,
    key: Zeroizing<Vec<u8>>,
}

impl Identity {
    fn load_or_create(directory: &Directory) -> Result<Self> {
        let _lock = directory.lock(LOCK)?;
        if directory.exists(IDENTITY)? {
            let identity: Self = serde_json::from_slice(&directory.read(IDENTITY, 128 * 1024)?)?;
            if identity.version != 0 {
                return Err("unsupported host pairing identity".into());
            }
            return Ok(identity);
        }
        let (certificate, key) = tako_network::pairing_certificate()?;
        let identity = Self {
            version: 0,
            certificate,
            key,
        };
        directory.write(IDENTITY, &Zeroizing::new(serde_json::to_vec(&identity)?))?;
        Ok(identity)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostPorts {
    wireguard_endpoint: SocketAddr,
    https_port: u16,
    ssh_port: u16,
}

impl HostPorts {
    fn prepare(&self, network: NetworkId, name: DeviceName) -> BootstrapRequest {
        BootstrapRequest::Prepare {
            network,
            name,
            wireguard_endpoint: self.wireguard_endpoint,
            ssh_port: self.ssh_port,
            https_port: self.https_port,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    version: u8,
    token_hash: KeyFingerprint,
    expires_at: u64,
    host: HostPorts,
    claim: Option<Claim>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    network: NetworkId,
    name: DeviceName,
    owner: DeviceId,
    resume_hash: KeyFingerprint,
    expires_at: u64,
    admission: Admission,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum Admission {
    Undecided,
    First,
    Online {
        issuer: DeviceId,
        pending_id: RequestId,
    },
}

fn grant(directory: &Directory) -> Result<Grant> {
    let grant: Grant = serde_json::from_slice(&directory.read(STATE, 4096)?)?;
    if grant.version != 0 {
        return Err("unsupported pairing state".into());
    }
    Ok(grant)
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub fn run(command: &PairingCommand, path: &Path) -> Result<()> {
    let directory = Directory::open(path, false)?;
    if directory.exists(NODE_CONFIG_FILE)? {
        let config = NodeConfig::load(path)?;
        eprintln!(
            "Already enrolled in network {} as {}.",
            config.network.name, config.server_id
        );
        return Ok(());
    }
    match command {
        PairingCommand::Serve { listen_port } => {
            let identity = Identity::load_or_create(&directory)?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(listener::serve(path, identity, *listen_port))
        }
        PairingCommand::Issue {
            endpoint,
            wireguard_endpoint,
            ssh_port,
            https_port,
            listen_port,
            token_only,
        } => {
            // Type=exec acknowledges the executable before it opens its socket.
            crate::network_bootstrap::preflight(path)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !directory.exists(IDENTITY)? && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            let identity: Identity =
                serde_json::from_slice(&directory.read(IDENTITY, 128 * 1024)?)?;
            if identity.version != 0 {
                return Err("unsupported pairing identity".into());
            }
            let pin = KeyFingerprint::of_bytes(&identity.certificate);
            let token = InvitationToken::random()?;
            let encoded = PairingToken {
                endpoint: endpoint.clone(),
                pin: pin.clone(),
                token: token.clone(),
            }
            .encode()?;
            let host = HostPorts {
                wireguard_endpoint: *wireguard_endpoint,
                ssh_port: *ssh_port,
                https_port: *https_port,
            };
            tako_network::ServerInfo::validate_endpoint(
                *wireguard_endpoint,
                *ssh_port,
                *https_port,
            )?;
            if wireguard_endpoint.port() < 1024 && wireguard_endpoint.port() != 443 {
                return Err("invalid advertised SSH, HTTPS or WireGuard port".into());
            }
            let local = format!("127.0.0.1:{listen_port}");
            loop {
                match check_listener(&local, &pin) {
                    Ok(()) => break,
                    Err(error) if Instant::now() >= deadline => return Err(error.into()),
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
            let expires_at = issue_grant(&directory, &token, host, now()?)?;
            let mut output = std::io::stdout().lock();
            if *token_only {
                writeln!(output, "{}", encoded.as_str())?;
            } else {
                writeln!(
                    output,
                    "\nONE-TIME SERVER PAIRING TOKEN\n\n{}\n",
                    encoded.as_str()
                )?;
                writeln!(
                    output,
                    "Expires in 10 minutes (Unix time {expires_at}).\nOn your workstation run:\n  tako network server add --network production --name edge\nPaste the token at the prompt."
                )?;
            }
            Ok(())
        }
    }
}

fn issue_grant(
    directory: &Directory,
    token: &InvitationToken,
    host: HostPorts,
    clock: u64,
) -> Result<u64> {
    let _lock = directory.lock(LOCK)?;
    if directory.exists(NODE_CONFIG_FILE)? {
        return Err("pairing has already completed".into());
    }
    if directory.exists(STATE)? {
        let current = grant(directory)?;
        if current
            .claim
            .as_ref()
            .is_some_and(|claim| clock < claim.expires_at)
        {
            return Err("Pairing is in progress. On the original workstation, run tako network server add with the same --name and --network and add --resume.".into());
        }
    }
    let expires_at = clock + TOKEN_LIFETIME;
    directory.write(
        STATE,
        &serde_json::to_vec(&Grant {
            version: 0,
            token_hash: tako_network::pairing::binding(token)?,
            expires_at,
            host,
            claim: None,
        })?,
    )?;
    Ok(expires_at)
}

#[cfg(test)]
mod tests;

// This endpoint has no general signing or management operation. Only Begin and
// Complete for the current claim can be signed, and only while the host is unpaired.
pub(super) fn handle(
    path: &Path,
    request: PairingRequest,
    clock: u64,
    bootstrap: impl Fn(BootstrapRequest, &dyn Fn() -> Result<()>) -> Result<BootstrapResponse>,
) -> std::result::Result<BootstrapResponse, hyper::StatusCode> {
    use hyper::StatusCode as Status;
    let directory = Directory::open(path, false).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    let _lock = directory.lock(LOCK).map_err(|_| Status::CONFLICT)?;
    if directory
        .exists(NODE_CONFIG_FILE)
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?
    {
        return Err(Status::GONE);
    }
    let mut grant = grant(&directory).map_err(|_| Status::FORBIDDEN)?;
    let resume_hash =
        tako_network::pairing::binding(&request.resume).map_err(|_| Status::FORBIDDEN)?;
    if let Some(claim) = &grant.claim {
        if !openssl::memcmp::eq(claim.resume_hash.as_bytes(), resume_hash.as_bytes())
            || clock >= claim.expires_at
        {
            return Err(Status::FORBIDDEN);
        }
    } else if !matches!(&request.action, PairingAction::Claim { .. }) {
        return Err(Status::FORBIDDEN);
    }

    let action = match request.action {
        PairingAction::Claim {
            token,
            network,
            name,
            owner,
        } => {
            let digest = tako_network::pairing::binding(&token).map_err(|_| Status::FORBIDDEN)?;
            if !openssl::memcmp::eq(digest.as_bytes(), grant.token_hash.as_bytes()) {
                return Err(Status::FORBIDDEN);
            }
            if let Some(claim) = &grant.claim {
                if claim.network != network || claim.name != name || claim.owner != owner {
                    return Err(Status::CONFLICT);
                }
            } else if clock >= grant.expires_at {
                return Err(Status::FORBIDDEN);
            }
            let prepare = grant.host.prepare(network.clone(), name.clone());
            let new_claim = grant.claim.is_none();
            if new_claim {
                grant.claim = Some(Claim {
                    network,
                    name,
                    owner,
                    resume_hash,
                    expires_at: clock.saturating_add(TOKEN_LIFETIME),
                    admission: Admission::Undecided,
                });
            }
            // Validate and stage the host identity first. Reserve the claim
            // before publishing that identity so a retry needs only its resume secret.
            let failure_status = std::cell::Cell::new(Status::UNPROCESSABLE_ENTITY);
            return bootstrap(prepare, &|| {
                // From here on, failures are host storage or publication errors.
                failure_status.set(Status::INTERNAL_SERVER_ERROR);
                if new_claim {
                    persist(&directory, &grant)?;
                }
                Ok(())
            })
            .map_err(|_| failure_status.get());
        }
        action => {
            let claim = grant.claim.as_mut().ok_or(Status::FORBIDDEN)?;
            let network = claim.network.clone();
            match action {
                PairingAction::Resume => grant.host.prepare(network, claim.name.clone()),
                PairingAction::Answer { challenge }
                    if challenge.network_id == network
                        && !matches!(claim.admission, Admission::Online { .. }) =>
                {
                    claim.admission = Admission::First;
                    persist(&directory, &grant).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
                    BootstrapRequest::Answer { network, challenge }
                }
                PairingAction::Begin { issuer, pending_id } => {
                    match &claim.admission {
                        Admission::Undecided => (),
                        Admission::Online {
                            issuer: previous, ..
                        } if previous == &issuer => (),
                        _ => return Err(Status::CONFLICT),
                    }
                    claim.admission = Admission::Online {
                        issuer: issuer.clone(),
                        pending_id: pending_id.clone(),
                    };
                    persist(&directory, &grant).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
                    BootstrapRequest::Sign {
                        network,
                        server: issuer,
                        request: RpcRequest::Begin { pending_id },
                    }
                }
                PairingAction::Complete {
                    issuer,
                    pending_id,
                    challenge_id,
                    challenge,
                } if challenge.network_id == network
                    && matches!(&claim.admission, Admission::Online { issuer: i, pending_id: p } if i == &issuer && p == &pending_id) =>
                {
                    let BootstrapResponse::Proof { proof } = bootstrap(
                        BootstrapRequest::Answer {
                            network: network.clone(),
                            challenge,
                        },
                        &|| Ok(()),
                    )
                    .map_err(|_| Status::BAD_REQUEST)?
                    else {
                        return Err(Status::INTERNAL_SERVER_ERROR);
                    };
                    BootstrapRequest::Sign {
                        network,
                        server: issuer,
                        request: RpcRequest::Complete {
                            pending_id,
                            challenge_id,
                            proof,
                        },
                    }
                }
                PairingAction::Install {
                    snapshot,
                    signature,
                    attestation,
                } if snapshot.network.id == network => {
                    tako_network::pairing::verify_install(
                        &claim.owner,
                        &request.resume,
                        &snapshot,
                        &signature,
                        clock,
                    )
                    .map_err(|_| Status::FORBIDDEN)?;
                    let identity = tako_network::ServerIdentity::renew(
                        path.join("networks").join(network.to_string()),
                    )
                    .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
                    let device = identity
                        .request()
                        .device_id_for(&network)
                        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
                    match (&claim.admission, &attestation) {
                        (Admission::First, None)
                            if first_snapshot(&snapshot, &claim.owner, &device) => {}
                        (Admission::Online { issuer, .. }, Some(proof)) => {
                            let binding = tako_network::pairing::binding(&request.resume)
                                .map_err(|_| Status::FORBIDDEN)?;
                            proof
                                .verify(issuer, &device, &binding, &snapshot, clock)
                                .map_err(|_| Status::FORBIDDEN)?;
                        }
                        _ => return Err(Status::FORBIDDEN),
                    }
                    BootstrapRequest::Install { snapshot }
                }
                _ => return Err(Status::FORBIDDEN),
            }
        }
    };
    bootstrap(action, &|| Ok(())).map_err(|_| Status::UNPROCESSABLE_ENTITY)
}

fn first_snapshot(
    snapshot: &tako_network::RegistrySnapshot,
    owner: &DeviceId,
    device: &DeviceId,
) -> bool {
    use tako_network::MemberKind;
    snapshot.network.initial_admin == *owner
        && snapshot.revocations.is_empty()
        && snapshot.acks.is_empty()
        && snapshot.members.len() == 2
        && snapshot.members.iter().all(|member| {
            (member.device_id == *owner
                && matches!(member.kind, MemberKind::Laptop)
                && member.approved_by.is_none())
                || (member.device_id == *device
                    && matches!(member.kind, MemberKind::Server(_))
                    && member.independent_root
                    && member.approved_by.is_none())
        })
}

fn persist(directory: &Directory, grant: &Grant) -> Result<()> {
    directory.write(STATE, &serde_json::to_vec(grant)?)?;
    Ok(())
}
