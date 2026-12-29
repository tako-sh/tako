use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tako_network::api::{ApproveRequest, RpcRequest, RpcResponse};
use tako_network::{
    Approval, BootstrapResponse, DeviceId, DeviceName, EnrollmentRequest, KeyFingerprint,
    MemberKind, NetworkDescriptor, Permissions, RegistrySnapshot, RequestId, ServerInfo,
    WgChallenge,
};

use crate::config::LocalNetwork;
use crate::context::Ui;
use crate::network::{self, Profile, Result};
use crate::output;
use tako_network::invitation::InvitationToken;
use tako_network::pairing::{self, PairingAction, PairingRequest, PairingToken};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    network: NetworkDescriptor,
    request: EnrollmentRequest,
    server: ServerInfo,
    stage: Stage,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
enum Stage {
    Approval {
        issuer: DeviceId,
        grant: Box<ApproveRequest>,
    },
    Admitted {
        #[serde(default)]
        issuer: Option<DeviceId>,
        snapshot: RegistrySnapshot,
    },
}

/// Written before the first request to the pairing host. Losing a claim response cannot
/// lose the capability needed to resume it. The installer secret is never saved.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    version: u8,
    token_hash: KeyFingerprint,
    endpoint: String,
    pin: KeyFingerprint,
    owner: DeviceId,
    name: DeviceName,
    device: Option<DeviceId>,
    resume: Option<InvitationToken>,
}

fn read_token(ui: Ui, from_stdin: bool) -> Result<PairingToken> {
    let encoded = if from_stdin {
        if std::io::stdin().is_terminal() {
            return Err("Pipe the pairing token to --token-stdin, or use the protected prompt without this flag".into());
        }
        let mut value = Zeroizing::new(String::new());
        std::io::stdin()
            .take(64 * 1024 + 1)
            .read_to_string(&mut value)?;
        value
    } else {
        if !ui.mode.interactive {
            return Err("Pipe the installer-issued pairing token to --token-stdin".into());
        }
        Zeroizing::new(output::password_field("One-time pairing token")?)
    };
    PairingToken::decode(&encoded).map_err(|_| {
        "Invalid server pairing token. Copy the complete token printed by the server installer."
            .into()
    })
}

pub(super) async fn add(
    ui: Ui,
    alias: &LocalNetwork,
    requested_name: Option<DeviceName>,
    token_stdin: bool,
    resume: bool,
) -> Result<()> {
    let token = if resume {
        None
    } else {
        Some(read_token(ui, token_stdin)?)
    };
    let name = match requested_name {
        Some(name) => name,
        None if ui.mode.interactive => {
            let history = crate::config::CliHistoryToml::load().unwrap_or_default();
            output::TextField::new("Server name")
                .with_placeholder("edge")
                .suggestions(&history.server_name_suggestions())
                .prompt()?
                .parse()?
        }
        None => return Err("Pass --name when pairing noninteractively".into()),
    };
    // All native network and pinned pairing transports in this procedure are blocking.
    tokio::task::block_in_place(|| enroll(ui, alias, name, token.as_ref()))
}

/// A Created profile has no online authority to serialize independent roots.
/// Retain this reservation across process exits until the profile becomes Active.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FirstServer {
    name: DeviceName,
    token_hash: KeyFingerprint,
}
fn load_claim(
    directory: &Path,
    name: DeviceName,
    profile: &Profile,
    token: Option<&PairingToken>,
    first: Option<&FirstServer>,
) -> Result<(PathBuf, Claim, bool)> {
    let owner = profile
        .request()
        .device_id_for(&profile.snapshot().network.id)?;
    let prefix = format!(
        "claim-{}-",
        KeyFingerprint::of_bytes(name.as_str().as_bytes())
    );
    let token_hash: Option<KeyFingerprint> = token
        .map(|token| token.token.hash())
        .transpose()?
        .map(|hash| hash.parse())
        .transpose()?;
    if let Some(first) = first
        && (first.name != name
            || token_hash
                .as_ref()
                .is_some_and(|hash| hash != &first.token_hash))
    {
        return Err(format!("The first server {} already has a pending admission. Finish it on this workstation with `tako network server add --name {} --resume`.", first.name, first.name).into());
    }
    let mut created = false;
    let (path, claim): (_, Claim) = if let (Some(token), Some(token_hash)) = (token, token_hash) {
        let path = directory.join(format!("{prefix}{token_hash}.json"));
        let claim: Claim = if path.try_exists()? {
            network::read_json(&path)?
        } else {
            let claim = Claim {
                version: 0,
                token_hash,
                endpoint: token.endpoint.clone(),
                pin: token.pin.clone(),
                owner: owner.clone(),
                name: name.clone(),
                device: None,
                resume: Some(InvitationToken::random()?),
            };
            created = true;
            claim
        };
        if claim.pin != token.pin || claim.endpoint != token.endpoint {
            return Err(
                "Saved enrollment does not match the address and host pin in this token".into(),
            );
        }
        (path, claim)
    } else if let Some(first) = first {
        let path = directory.join(format!("{prefix}{}.json", first.token_hash));
        let claim = network::read_json(&path)?;
        (path, claim)
    } else {
        let mut pending = Vec::new();
        let mut finished = Vec::new();
        let mut prepared_pins = std::collections::BTreeSet::new();
        for entry in directory.read_dir()? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().starts_with(&prefix) {
                continue;
            }
            let claim: Claim = network::read_json(&entry.path())?;
            if claim.device.is_some() {
                prepared_pins.insert(claim.pin.clone());
            }
            if claim.resume.is_some() {
                pending.push((entry.path(), claim));
            } else {
                finished.push((entry.path(), claim));
            }
        }
        // One host accepts exactly one claim. An unconfirmed attempt for the
        // same host cannot be the winner after its prepared identity was saved.
        pending.retain(|(_, c)| c.device.is_some() || !prepared_pins.contains(&c.pin));
        let mut matching = if pending.is_empty() {
            if finished.len() > 1 {
                // A revoked server can be replaced by a new host with the same name.
                let members = profile.snapshot().effective_members(network::now()?)?;
                finished.retain(|(_, claim)| {
                    claim
                        .device
                        .as_ref()
                        .is_some_and(|id| members.contains_key(id))
                });
                if finished.len() != 1 {
                    return Err(format!("Several completed pairings for {name} exist, and the saved network membership does not identify a single active host. Run server add with the original token to select one.").into());
                }
            }
            finished
        } else {
            pending
        };
        match matching.len() {
            1 => matching.pop().unwrap(),
            0 => return Err(format!("No saved pairing for {name}. Run server add with the installer-issued token.").into()),
            _ => return Err(format!("Several pairing attempts for {name} exist. Run server add with the original token to select one.").into()),
        }
    };
    if claim.version != 0 || claim.owner != owner || claim.name != name {
        return Err("Saved pairing does not match this workstation or server name".into());
    }
    Ok((path, claim, created))
}

fn check_server_name(snapshot: &RegistrySnapshot, claim: &Claim, fresh: bool) -> Result<()> {
    let taken = snapshot
        .effective_members(network::now()?)?
        .values()
        .any(|member| {
            matches!(member.kind, MemberKind::Server(_))
                && Some(&member.device_id) != claim.device.as_ref()
                && member
                    .request
                    .name
                    .as_str()
                    .eq_ignore_ascii_case(claim.name.as_str())
        });
    if taken {
        let recovery = if fresh {
            "Choose another --name and pair again with the same token."
        } else {
            "The host may already be bound to this name. Once the name is available, run server add with --resume on this workstation."
        };
        return Err(format!(
            "Server name '{}' is already in use in this network. {recovery}",
            claim.name
        )
        .into());
    }
    Ok(())
}

fn enroll(
    ui: Ui,
    alias: &LocalNetwork,
    name: DeviceName,
    token: Option<&PairingToken>,
) -> Result<()> {
    let directory = alias.profile_path()?.with_file_name("server-enrollments");
    network::private_directory(&directory)?;
    // Serialize the decision to use the offline creator or an online issuer.
    let lock = network::private_file(&directory.join("enroll.lock"), true)?;
    lock.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => {
            "Another server pairing is in progress on this workstation".to_string()
        }
        std::fs::TryLockError::Error(error) => error.to_string(),
    })?;
    let profile = network::load_profile(alias)?;
    let network_id = profile.snapshot().network.id.clone();
    let first_path = directory.join("first-server.json");
    let first = if matches!(profile, Profile::Created { .. }) && first_path.try_exists()? {
        Some(network::read_json::<FirstServer>(&first_path)?)
    } else {
        None
    };
    let (claim_path, mut claim, fresh_claim) =
        load_claim(&directory, name, &profile, token, first.as_ref())?;
    let own = claim.owner.clone();
    if claim.resume.is_none() {
        let device = claim.device.as_ref().ok_or("Invalid pairing receipt")?;
        output::hint(&format!(
            "This token was already used to pair {} with {}",
            claim.name, alias.alias
        ));
        return report_ready(ui, alias, &profile, device, &claim.name);
    }
    // A lost install response may leave the new server as the only reachable
    // authority. Its pinned management endpoint can certify the committed result
    // even when the profile on disk still describes a creator without servers.
    if let Some(device) = &claim.device {
        let path = directory.join(format!("{device}.json"));
        if path.try_exists()? {
            let saved: Enrollment = network::read_json(&path)?;
            if let Stage::Admitted { snapshot, .. } = &saved.stage {
                let active = active_profile(&profile, &saved, device, snapshot)?;
                if network::client::check_server_ready(&active, device).is_ok() {
                    network::save_profile(&active)?;
                    claim.resume = None;
                    network::write_json(&claim_path, &claim, true)?;
                    return report_ready(ui, alias, &active, device, &claim.name);
                }
            }
        }
    }
    let profile = if matches!(profile, Profile::Created { .. }) {
        profile
    } else {
        network::client::refresh(alias)?
    };
    if !profile.snapshot().is_full(&own, network::now()?)? {
        return Err("Full access is required to add a server".into());
    }
    check_server_name(profile.snapshot(), &claim, fresh_claim)?;
    if fresh_claim {
        // Persist the recovery capability immediately before the first host request.
        network::write_json(&claim_path, &claim, false)?;
    }
    let resume = claim.resume.clone().ok_or("Missing pairing capability")?;
    let exchange = |action| {
        pairing::exchange(
            &claim.endpoint,
            &claim.pin,
            &PairingRequest {
                resume: resume.clone(),
                action,
            },
        )
    };
    let previous = claim
        .device
        .as_ref()
        .map(|device| directory.join(format!("{device}.json")));
    let (device, mut enrollment) = if let Some(path) = previous.filter(|path| path.is_file()) {
        let enrollment: Enrollment = network::read_json(&path)?;
        let device = enrollment.request.device_id_for(&network_id)?;
        if Some(&device) != claim.device.as_ref()
            || enrollment.network != profile.snapshot().network
            || enrollment.request.name != claim.name
        {
            return Err("Saved enrollment does not match the claimed server".into());
        }
        (device, enrollment)
    } else {
        let action = match token {
            Some(token) => PairingAction::Claim {
                token: token.token.clone(),
                network: network_id.clone(),
                name: claim.name.clone(),
                owner: own.clone(),
            },
            None => PairingAction::Resume,
        };
        let prepared = match exchange(action) {
            Ok(prepared) => prepared,
            Err(error) => {
                // A failed connection or an explicit refusal before this first Claim
                // was applied leaves no binding. Keep every uncertain receipt.
                if fresh_claim
                    && matches!(
                        error,
                        tako_network::api::RuntimeError::PairingRequestNotApplied(_)
                    )
                {
                    std::fs::remove_file(&claim_path)?;
                }
                return Err(format!("Could not claim server: {error}. Check the pairing address and retry with the original token. If the token expired before it was claimed, run the server installer again.").into());
            }
        };
        let BootstrapResponse::Prepared { request, server } = prepared else {
            return Err("Unexpected server preparation response".into());
        };
        request.verify()?;
        server.validate()?;
        let device = request.device_id_for(&network_id)?;
        if request.kind != tako_network::DeviceKind::Server
            || request.name != claim.name
            || request.network_id.as_ref() != Some(&network_id)
            || server.https_certificate_pem.is_none()
        {
            return Err(
                "Prepared server identity does not match the claimed name or network".into(),
            );
        }
        claim.device = Some(device.clone());
        network::write_json(&claim_path, &claim, true)?;
        let now = network::now()?;
        let stage = if let Some(existing) = profile.snapshot().effective_members(now)?.get(&device)
        {
            if existing.request != request || existing.kind != MemberKind::Server(server.clone()) {
                return Err("This server identity has a conflicting network membership".into());
            }
            if !existing.independent_root || profile.snapshot().network.initial_admin != own {
                return Err("This host has already been admitted. Resume pairing on the workstation that obtained its approval.".into());
            }
            Stage::Admitted {
                issuer: None,
                snapshot: profile.snapshot().clone(),
            }
        } else if matches!(profile, Profile::Created { .. }) {
            // Answer commits this host to the first-server path. Reserve the
            // same host locally before the response can be lost.
            if first.is_none() {
                network::write_json(
                    &first_path,
                    &FirstServer {
                        name: claim.name.clone(),
                        token_hash: claim.token_hash.clone(),
                    },
                    false,
                )?;
            }
            let (challenge, pending) =
                WgChallenge::begin(&request, network_id.clone(), now, now + 60)?;
            let BootstrapResponse::Proof { proof } = exchange(PairingAction::Answer { challenge })?
            else {
                return Err("Unexpected server key proof response".into());
            };
            let verified = pending.verify(&proof, network::now()?)?;
            let keys = tako_network::LocalDeviceKeys::load(&network::keys_path(
                &profile.request().request_id,
            )?)?;
            let mut snapshot = profile.snapshot().clone();
            let member = snapshot.approve_independent_root(
                verified,
                Approval {
                    kind: MemberKind::Server(server.clone()),
                    permissions: server_permissions(),
                    approved_by: None,
                    independent_root: true,
                    created_at: now,
                    expires_at: None,
                    client: None,
                },
                &keys,
                own.clone(),
            )?;
            snapshot.members.push(member);
            Stage::Admitted {
                issuer: None,
                snapshot,
            }
        } else {
            Stage::Approval {
                issuer: network::client::available_server(&profile)?,
                grant: Box::new(ApproveRequest {
                    pending_id: RequestId::random()?,
                    request: request.clone(),
                    kind: MemberKind::Server(server.clone()),
                    permissions: server_permissions(),
                    expires_at: now + 86400,
                    member_expires_at: None,
                    client: None,
                }),
            }
        };
        let enrollment = Enrollment {
            network: profile.snapshot().network.clone(),
            request,
            server,
            stage,
        };
        let journal_path = directory.join(format!("{device}.json"));
        if journal_path.try_exists()? {
            let saved: Enrollment = network::read_json(&journal_path)?;
            if saved.network != enrollment.network
                || saved.request != enrollment.request
                || saved.server != enrollment.server
            {
                return Err("Saved enrollment does not match the prepared server identity".into());
            }
            (device, saved)
        } else {
            network::write_json(&journal_path, &enrollment, false)?;
            (device, enrollment)
        }
    };
    let journal_path = directory.join(format!("{device}.json"));
    if let Stage::Approval { issuer, grant } = &enrollment.stage {
        let effective = profile.snapshot().effective_members(network::now()?)?;
        if let Some(member) = effective.get(&device) {
            if member.request != enrollment.request
                || member.kind != MemberKind::Server(enrollment.server.clone())
            {
                return Err("Activated server does not match its saved enrollment".into());
            }
            enrollment.stage = Stage::Admitted {
                issuer: Some(issuer.clone()),
                snapshot: profile.snapshot().clone(),
            };
            network::write_json(&journal_path, &enrollment, true)?;
        } else if grant.expires_at <= network::now()? {
            let mut grant = grant.clone();
            grant.pending_id = RequestId::random()?;
            grant.expires_at = network::now()? + 86400;
            enrollment.stage = Stage::Approval {
                issuer: issuer.clone(),
                grant,
            };
            network::write_json(&journal_path, &enrollment, true)?;
        }
    }
    if let Stage::Approval { issuer, grant } = &enrollment.stage {
        let response = network::client::call(&profile, issuer, RpcRequest::Approve(grant.clone()))?;
        let RpcResponse::Pending(pending) = response else {
            return Err("Unexpected server approval response".into());
        };
        crate::commands::network::validate_pending_approval(&profile, issuer, grant, &pending)?;
        // A concurrent admission may have taken this DNS name since our local refresh.
        check_server_name(&pending.snapshot, &claim, false)?;
        let relay = |action, expected_challenge: Option<&RequestId>| -> Result<RpcResponse> {
            let BootstrapResponse::Signed { request } = exchange(action)? else {
                return Err("Unexpected signed enrollment response".into());
            };
            let expected_command = match (&request.request, expected_challenge) {
                (RpcRequest::Begin { pending_id }, None) => pending_id == &grant.pending_id,
                (
                    RpcRequest::Complete {
                        pending_id,
                        challenge_id,
                        ..
                    },
                    Some(expected),
                ) => pending_id == &grant.pending_id && challenge_id == expected,
                _ => false,
            };
            if !expected_command
                || request.network_id != network_id
                || request.server_id != *issuer
                || request.signer != device
            {
                return Err("Signed enrollment response changed its issuer or server".into());
            }
            let peers = network::server_members(&profile)?;
            let member = peers
                .get(issuer)
                .ok_or("Enrollment issuer is no longer a server")?;
            let MemberKind::Server(info) = &member.kind else {
                unreachable!()
            };
            network::client::send(info, &request).map_err(|error| format!(
                "The issuing server could not confirm enrollment ({error}). Retry with `tako network server add --network {} --name {} --resume` to check its current membership.",
                alias.alias, claim.name
            ).into())
        };
        let response = relay(
            PairingAction::Begin {
                issuer: issuer.clone(),
                pending_id: pending.pending_id.clone(),
            },
            None,
        )?;
        let active = match response {
            RpcResponse::Active(active) => active,
            RpcResponse::Challenge {
                challenge_id,
                challenge,
            } => {
                match relay(
                    PairingAction::Complete {
                        issuer: issuer.clone(),
                        pending_id: pending.pending_id,
                        challenge_id: challenge_id.clone(),
                        challenge,
                    },
                    Some(&challenge_id),
                )? {
                    RpcResponse::Active(active) => active,
                    _ => return Err("Unexpected server activation response".into()),
                }
            }
            _ => return Err("Unexpected server challenge response".into()),
        };
        if active.request != enrollment.request || active.snapshot.network != enrollment.network {
            return Err("Server activation response changed the enrollment identity".into());
        }
        enrollment.stage = Stage::Admitted {
            issuer: Some(issuer.clone()),
            snapshot: active.snapshot,
        };
        network::write_json(&journal_path, &enrollment, true)?;
    }
    let Stage::Admitted {
        issuer,
        snapshot: admitted,
    } = &enrollment.stage
    else {
        unreachable!()
    };
    let (snapshot, attestation) = match issuer {
        Some(issuer) => {
            let binding = pairing::binding(&resume)?;
            let command = RpcRequest::AttestPairing {
                device: device.clone(),
                binding: binding.clone(),
            };
            let response = network::client::call(&profile, issuer, command).map_err(|error| {
                format!("{} was admitted. Check that its issuing server is online and upgraded to support pairing attestations, then run `tako network server add --network {} --name {} --resume`: {error}", claim.name, alias.alias, claim.name)
            })?;
            let RpcResponse::PairingAttested {
                snapshot,
                signature,
            } = response
            else {
                return Err("Unexpected pairing attestation response".into());
            };
            for known in [profile.snapshot(), admitted] {
                if snapshot.network != known.network
                    || !known
                        .members
                        .iter()
                        .all(|member| snapshot.members.contains(member))
                    || !known
                        .revocations
                        .iter()
                        .all(|revocation| snapshot.revocations.contains(revocation))
                {
                    return Err("The issuing server has not synchronized this network's membership and revocations. Retry pairing with --resume after synchronization.".into());
                }
            }
            signature.verify(issuer, &device, &binding, &snapshot, network::now()?)?;
            (snapshot, Some(signature))
        }
        None => (admitted.clone(), None),
    };
    let member_matches = snapshot
        .effective_members(network::now()?)?
        .get(&device)
        .is_some_and(|member| {
            member.request == enrollment.request
                && member.kind == MemberKind::Server(enrollment.server.clone())
                && member.permissions.is_full()
        });
    if !member_matches {
        return Err("The issuing authority did not admit the prepared server".into());
    }
    let active = active_profile(&profile, &enrollment, &device, &snapshot)?;
    let keys =
        tako_network::LocalDeviceKeys::load(&network::keys_path(&profile.request().request_id)?)?;
    let signature = pairing::sign_install(&keys, &resume, &snapshot)?;
    match exchange(PairingAction::Install {
        snapshot,
        signature,
        attestation,
    }) {
        Ok(BootstrapResponse::Installed {
            network,
            device: installed,
        }) if network == network_id && installed == device => (),
        Ok(_) => return Err("Installed server identity does not match the approved server".into()),
        Err(error) => {
            // A committed install hands the port to the normal network service.
            // Ask that exact server with our new profile before reporting failure.
            if wait_ready(&active, &device).is_err() {
                return Err(format!("{} is admitted to {}. Could not confirm installation ({error}). Check the server services and HTTPS endpoint, then run `tako network server add --network {} --name {} --resume` on this workstation.", claim.name, alias.alias, alias.alias, claim.name).into());
            }
        }
    }
    network::save_profile(&active)?;
    // The membership and its endpoint are durable before retiring the resume secret.
    claim.resume = None;
    network::write_json(&claim_path, &claim, true)?;
    report_ready(ui, alias, &active, &device, &claim.name)
}

fn wait_ready(profile: &Profile, device: &DeviceId) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        match network::client::check_server_ready(profile, device) {
            Ok(()) => return Ok(()),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    }
}

fn report_ready(
    ui: Ui,
    alias: &LocalNetwork,
    profile: &Profile,
    device: &DeviceId,
    name: &DeviceName,
) -> Result<()> {
    if !profile
        .snapshot()
        .effective_members(network::now()?)?
        .contains_key(device)
    {
        return Err(format!("{name} was paired with {}, but its membership is no longer active. Check the network's revocations with `tako network status --network {}`.", alias.alias, alias.alias).into());
    }
    output::hint(&format!("Checking readiness of {name} on {}", alias.alias));
    wait_ready(profile, device).map_err(|error| format!(
        "{name} is paired with {} but is not ready ({error}). Check tako-network-agent, tako-agent and tako-proxy on the host and its advertised HTTPS port, then run `tako network server add --network {} --name {name} --resume`.",
        alias.alias, alias.alias
    ))?;
    if let Err(error) = network::state::pull(alias, None) {
        output::hint(&format!(
            "Refresh network state with `tako network sync --network {}`: {error}",
            alias.alias
        ));
    }
    output::success(&format!(
        "Paired {name} with {}. Server is ready.",
        alias.alias
    ));
    if ui.mode.json {
        ui.json_result(
            serde_json::json!({"network": alias.alias, "id": profile.snapshot().network.id, "server": device, "name": name, "ready": true}),
        )?;
    }
    Ok(())
}

fn server_permissions() -> Permissions {
    Permissions::Full
}

fn active_profile(
    profile: &Profile,
    enrollment: &Enrollment,
    device: &DeviceId,
    snapshot: &RegistrySnapshot,
) -> Result<Profile> {
    let active = network::client::active_from_snapshot(profile, snapshot.clone())?;
    let members = active.snapshot().effective_members(network::now()?)?;
    if members.get(device).is_none_or(|member| {
        member.request != enrollment.request
            || member.kind != MemberKind::Server(enrollment.server.clone())
            || !member.permissions.is_full()
    }) {
        return Err(
            "This server was revoked or its enrollment authority is no longer active".into(),
        );
    }
    Ok(active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_selects_pending_claims_and_the_unique_active_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let fixture = network::tests::fixture();
        let device = fixture.server;
        let name: DeviceName = "server".parse().unwrap();
        let token = PairingToken {
            endpoint: "host.example:443".into(),
            pin: KeyFingerprint::of_bytes(b"host"),
            token: InvitationToken::random().unwrap(),
        };
        let load = |token: Option<&PairingToken>| {
            load_claim(&dir, name.clone(), &fixture.profile, token, None)
        };
        let (old_path, old_claim, _) = load(Some(&token)).unwrap();
        network::write_json(&old_path, &old_claim, false).unwrap();
        let rotated = PairingToken {
            token: InvitationToken::random().unwrap(),
            ..token.clone()
        };
        let (path, mut accepted, _) = load(Some(&rotated)).unwrap();
        accepted.device = Some(device.clone());
        network::write_json(&path, &accepted, false).unwrap();
        assert_eq!(load(None).unwrap().0, path);
        let resume = accepted.resume.take();
        network::write_json(&path, &accepted, true).unwrap();
        assert_eq!(load(None).unwrap().0, path);

        let other = PairingToken {
            pin: KeyFingerprint::of_bytes(b"other host"),
            token: InvitationToken::random().unwrap(),
            ..token
        };
        let (other_path, mut other_claim, _) = load(Some(&other)).unwrap();
        network::write_json(&other_path, &other_claim, false).unwrap();
        // A new host may have accepted its request without returning Prepared.
        assert_eq!(load(None).unwrap().0, other_path);
        // Membership cannot identify the correct host for two incomplete claims.
        accepted.resume = resume;
        network::write_json(&path, &accepted, true).unwrap();
        assert!(load(None).is_err());
        accepted.resume = None;
        network::write_json(&path, &accepted, true).unwrap();
        other_claim.device = Some("33".repeat(32).parse().unwrap());
        other_claim.resume = None;
        network::write_json(&other_path, &other_claim, true).unwrap();
        assert_eq!(load(None).unwrap().0, path); // Only the first device is active.
        assert!(check_server_name(fixture.profile.snapshot(), &accepted, false).is_ok());
        let collision =
            check_server_name(fixture.profile.snapshot(), &other_claim, false).unwrap_err();
        assert!(collision.to_string().contains("Once the name is available"));
        let mut profile = fixture.profile;
        let Profile::Active { profile: active } = &mut profile else {
            unreachable!()
        };
        let snapshot = &mut active.snapshot;
        let member = snapshot
            .members
            .iter()
            .find(|member| member.device_id == device)
            .unwrap()
            .clone();
        let sequence = snapshot.next_sequence().unwrap();
        let revocation = tako_network::Revocation::of(
            tako_network::RevocationId::random().unwrap(),
            &member,
            snapshot.network.initial_admin.clone(),
            Default::default(),
            network::now().unwrap(),
            sequence,
            &fixture.keys,
            snapshot.network.initial_admin.clone(),
        )
        .unwrap();
        snapshot.revocations.push(revocation);
        assert!(load_claim(&dir, name, &profile, None, None).is_err());
        assert!(check_server_name(profile.snapshot(), &other_claim, true).is_ok());
    }

    #[test]
    fn interrupted_first_admission_can_only_resume_its_original_host() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap();
        let profile = network::tests::fixture().profile;
        let token = PairingToken {
            endpoint: "server.example:443".into(),
            pin: KeyFingerprint::of_bytes(b"host"),
            token: InvitationToken::random().unwrap(),
        };
        let name: DeviceName = "edge".parse().unwrap();
        let (path, claim, _) =
            load_claim(&directory, name.clone(), &profile, Some(&token), None).unwrap();
        network::write_json(&path, &claim, false).unwrap();
        let first = FirstServer {
            name: name.clone(),
            token_hash: claim.token_hash.clone(),
        };
        let (_, resumed, _) =
            load_claim(&directory, name.clone(), &profile, None, Some(&first)).unwrap();
        assert!(resumed.resume == claim.resume);
        let another = PairingToken {
            token: InvitationToken::random().unwrap(),
            ..token
        };
        assert!(load_claim(&directory, name, &profile, Some(&another), Some(&first)).is_err());
        assert!(
            load_claim(
                &directory,
                "other".parse().unwrap(),
                &profile,
                None,
                Some(&first)
            )
            .is_err()
        );
    }
}
