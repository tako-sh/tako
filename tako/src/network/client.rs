use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use tako_network::api::{RpcRequest, RpcResponse, SignedRequest};
use tako_network::{DeviceId, LocalDeviceKeys, NetworkPublicProfile, RegistrySnapshot, ServerInfo};

use super::{Profile, Result};
use crate::config::LocalNetwork;

pub(crate) fn hostname(network: &tako_network::NetworkId, server: &DeviceId) -> String {
    format!(
        "node-{}.{}.tako.internal",
        &server.to_string()[..32],
        network
    )
}

pub(crate) fn trusted_servers(profile: &Profile) -> Result<BTreeMap<DeviceId, ServerInfo>> {
    match profile {
        Profile::Created { .. } => {
            Err("Add the first server before using network management".into())
        }
        Profile::Pending { profile } => {
            super::current_server_pins(&profile.snapshot, &profile.trusted_servers, super::now()?)
        }
        Profile::Active { profile } => {
            super::current_server_pins(&profile.snapshot, &profile.trusted_servers, super::now()?)
        }
    }
}

pub(crate) fn call(
    profile: &Profile,
    server: &DeviceId,
    command: RpcRequest,
) -> Result<RpcResponse> {
    call_checked(profile, server, command, false)
}

fn call_checked(
    profile: &Profile,
    server: &DeviceId,
    command: RpcRequest,
    require_ready: bool,
) -> Result<RpcResponse> {
    let grant = crate::commands::auth::platform::for_profile(profile)?.map(|(grant, _)| grant);
    call_signed(profile, server, command, require_ready, grant)
}

fn call_signed(
    profile: &Profile,
    server: &DeviceId,
    command: RpcRequest,
    require_ready: bool,
    grant: Option<tako_network::platform::Grant>,
) -> Result<RpcResponse> {
    let keys = LocalDeviceKeys::load(&super::keys_path(&profile.request().request_id)?)?;
    profile.validate(&keys)?;
    let trusted = trusted_servers(profile)?;
    let info = trusted
        .get(server)
        .ok_or("Server is not trusted by this network profile")?;
    let request = SignedRequest::sign_with_grant(
        &keys,
        profile.snapshot().network.id.clone(),
        server.clone(),
        profile.request().kind,
        super::now()?,
        command,
        grant,
    )?;
    send_checked(info, &request, require_ready)
}

pub(crate) fn send(info: &ServerInfo, signed: &SignedRequest) -> Result<RpcResponse> {
    send_checked(info, signed, false)
}

fn send_checked(
    info: &ServerInfo,
    signed: &SignedRequest,
    require_ready: bool,
) -> Result<RpcResponse> {
    let (http, request) = prepare_request(info, signed)?;
    let response = http.execute(request)?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Network request was rejected by {} ({status})",
            signed.server_id
        )
        .into());
    }
    if require_ready
        && response
            .headers()
            .get("x-tako-network-ready")
            .is_none_or(|ready| ready != "true")
    {
        return Err("Native server has not applied its network state yet".into());
    }
    super::read_bounded_json(response)
}

/// Read a signed snapshot from this specific server after it has applied its state.
pub(crate) fn check_server_ready(profile: &Profile, server: &DeviceId) -> Result<()> {
    match call_checked(profile, server, RpcRequest::Snapshot, true)? {
        RpcResponse::Snapshot(snapshot)
            if snapshot.network == profile.snapshot().network
                && snapshot
                    .effective_members(super::now()?)?
                    .contains_key(server) =>
        {
            Ok(())
        }
        _ => Err("The server did not return its active network membership".into()),
    }
}

pub(crate) fn available_server(profile: &Profile) -> Result<DeviceId> {
    let mut last_error = None;
    for server in trusted_servers(profile)?.keys() {
        match call_checked(profile, server, RpcRequest::Snapshot, true) {
            Ok(RpcResponse::Snapshot(_)) => return Ok(server.clone()),
            Ok(_) => return Err("Unexpected network snapshot response".into()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "No network server is ready".into()))
}

fn prepare_request(
    info: &ServerInfo,
    signed: &SignedRequest,
) -> Result<(reqwest::blocking::Client, reqwest::blocking::Request)> {
    info.validate()?;
    let tls = tako_network::tls::client_config(
        info.https_certificate_pem
            .as_ref()
            .ok_or("Server has no pinned HTTPS certificate")?
            .as_bytes(),
    )?;
    let host = hostname(&signed.network_id, &signed.server_id);
    let http = reqwest::blocking::Client::builder()
        .use_preconfigured_tls(tls)
        .resolve(
            &host,
            SocketAddr::new(info.wireguard_endpoint.ip(), info.https_port),
        )
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()?;
    let path = signed.request.path();
    let request = http
        .post(format!("https://{host}:{}{path}", info.https_port))
        .json(signed)
        .build()?;
    Ok((http, request))
}

pub(crate) fn refresh(alias: &LocalNetwork) -> Result<Profile> {
    refresh_with(alias, call)
}

/// Verify the identity returned by the enrollment server before persisting
/// activation. Only replace the current Console session after a signed round trip.
pub(crate) fn activate_platform(
    alias: &LocalNetwork,
    claims: &tako_network::platform::Claims,
    grant: &tako_network::platform::Grant,
) -> Result<Profile> {
    let expected = tako_network::Permissions::Platform {
        workspace: claims.workspace.clone(),
        member: claims.member.clone(),
    };
    refresh_with(alias, |profile, server, request| {
        let pending = matches!(
            request,
            RpcRequest::Begin { .. } | RpcRequest::Complete { .. }
        );
        let response = call_signed(
            profile,
            server,
            request,
            false,
            (!pending).then(|| grant.clone()),
        )?;
        let snapshot = match &response {
            RpcResponse::Active(active) => Some(&active.snapshot),
            RpcResponse::Snapshot(snapshot) => Some(snapshot),
            _ => None,
        };
        if let Some(snapshot) = snapshot
            && (snapshot.network.id != claims.network
                || snapshot.permissions(&claims.device, super::now()?)? != &expected)
        {
            return Err("The network did not admit this Platform identity.".into());
        }
        Ok(response)
    })
}

fn refresh_with(
    alias: &LocalNetwork,
    mut send: impl FnMut(&Profile, &DeviceId, RpcRequest) -> Result<RpcResponse>,
) -> Result<Profile> {
    let mut profile = super::load_profile(alias)?;
    if let Profile::Pending { profile: pending } = &profile {
        let issuer = pending.issuer.clone();
        let pending_id = pending.pending_id.clone();
        let now = super::now()?;
        let recovering = pending.expires_at <= now
            || pending
                .request
                .expires_at
                .is_some_and(|expires| expires <= now);
        let response = send(
            &profile,
            &issuer,
            if recovering {
                RpcRequest::Snapshot
            } else {
                RpcRequest::Begin {
                    pending_id: pending_id.clone(),
                }
            },
        )?;
        let active = match response {
            RpcResponse::Snapshot(snapshot) if recovering => {
                let Profile::Active { profile: active } = active_from_snapshot(&profile, snapshot)?
                else {
                    unreachable!()
                };
                active
            }
            RpcResponse::Active(active) if !recovering => active,
            RpcResponse::Challenge {
                challenge_id,
                challenge,
            } if !recovering => {
                let keys = LocalDeviceKeys::load(&super::keys_path(&pending.request.request_id)?)?;
                let proof = keys.answer_challenge(&challenge, &pending.request, super::now()?)?;
                match send(
                    &profile,
                    &issuer,
                    RpcRequest::Complete {
                        pending_id,
                        challenge_id,
                        proof,
                    },
                )? {
                    RpcResponse::Active(active) => active,
                    _ => return Err("Unexpected network activation response".into()),
                }
            }
            _ => return Err("Unexpected network enrollment challenge response".into()),
        };
        let keys = LocalDeviceKeys::load(&super::keys_path(&profile.request().request_id)?)?;
        profile = accept_activation(&profile, active, &keys)?;
        super::save_profile(&profile)?;
        profile = super::load_profile(alias)?;
    }
    let servers = trusted_servers(&profile)?;
    let mut last_error = None;
    for server in servers.keys() {
        match send(&profile, server, RpcRequest::Snapshot) {
            Ok(RpcResponse::Snapshot(snapshot)) => {
                let refreshed = active_from_snapshot(&profile, snapshot)?;
                super::save_profile(&refreshed)?;
                return super::load_profile(alias);
            }
            Ok(_) => return Err("Unexpected network snapshot response".into()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "No network server is reachable".into()))
}

fn accept_activation(
    profile: &Profile,
    active: NetworkPublicProfile,
    keys: &LocalDeviceKeys,
) -> Result<Profile> {
    if active.request != *profile.request() || active.snapshot.network != profile.snapshot().network
    {
        return Err("Activation response does not match the pending enrollment".into());
    }
    let active = Profile::Active { profile: active };
    active.validate_for_storage(keys)?;
    active_from_snapshot(profile, active.snapshot().clone())
}

pub(crate) fn active_from_snapshot(
    profile: &Profile,
    mut snapshot: RegistrySnapshot,
) -> Result<Profile> {
    super::merge_snapshot(&mut snapshot, profile.snapshot())?;
    let servers = super::server_members_from_snapshot(&snapshot)?;
    Ok(Profile::Active {
        profile: NetworkPublicProfile {
            request: profile.request().clone(),
            trusted_servers: servers,
            snapshot,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{Profile, now, tests::fixture};

    #[test]
    fn expired_pending_refresh_recovers_through_current_membership_without_readmitting() {
        let _home = crate::network::tests::TestHome::new();
        for denied in [true, false] {
            let fixture = fixture();
            let Profile::Active { profile: active } = &fixture.profile else {
                panic!()
            };
            let pending = Profile::Pending {
                profile: tako_network::PendingApprovalProfile {
                    request: active.request.clone(),
                    pending_id: tako_network::RequestId::random().unwrap(),
                    issuer: fixture.server.clone(),
                    expires_at: now().unwrap() - 1,
                    trusted_servers: active.trusted_servers.clone(),
                    snapshot: active.snapshot.clone(),
                },
            };
            crate::network::store_keys(&pending.request().request_id, &fixture.keys).unwrap();
            let alias = crate::network::save_profile(&pending).unwrap();
            let mut requests = 0;
            let result = refresh_with(&alias, |_, server, request| {
                requests += 1;
                assert_eq!(server, &fixture.server);
                assert_eq!(request, RpcRequest::Snapshot);
                if denied {
                    Err("Native server denied membership".into())
                } else {
                    Ok(RpcResponse::Snapshot(active.snapshot.clone()))
                }
            });
            if denied {
                assert!(result.is_err());
                assert_eq!(requests, 1);
                assert!(matches!(
                    crate::network::load_profile(&alias).unwrap(),
                    Profile::Pending { .. }
                ));
            } else {
                let recovered = result.unwrap();
                recovered.validate(&fixture.keys).unwrap();
                assert_eq!(requests, 2);
                assert_eq!(recovered.snapshot(), &active.snapshot);
                assert!(matches!(
                    crate::network::load_profile(&alias).unwrap(),
                    Profile::Active { .. }
                ));
            }
        }
    }

    #[test]
    fn refresh_merges_revocations_before_rebuilding_trust() {
        let fixture = fixture();
        let stale = fixture.profile.snapshot().clone();
        let mut previous = fixture.profile.clone();
        let Profile::Active { profile } = &mut previous else {
            panic!()
        };
        let member = profile
            .snapshot
            .members
            .iter()
            .find(|member| member.device_id == fixture.server)
            .unwrap()
            .clone();
        let sequence = profile.snapshot.next_sequence().unwrap();
        let revocation = tako_network::Revocation::of(
            tako_network::RevocationId::random().unwrap(),
            &member,
            profile.snapshot.network.initial_admin.clone(),
            Default::default(),
            now().unwrap(),
            sequence,
            &fixture.keys,
            profile.snapshot.network.initial_admin.clone(),
        )
        .unwrap();
        profile.snapshot.revocations.push(revocation.clone());
        profile.trusted_servers.clear();
        let refreshed = active_from_snapshot(&previous, stale).unwrap();
        assert_eq!(refreshed.snapshot().revocations, vec![revocation]);
        assert!(trusted_servers(&refreshed).unwrap().is_empty());
        assert!(refreshed.validate(&fixture.keys).is_err());
        let merged = active_from_snapshot(&refreshed, refreshed.snapshot().clone()).unwrap();
        assert_eq!(merged.snapshot(), refreshed.snapshot());
    }

    #[test]
    fn snapshots_reject_conflicting_records_and_network_identity() {
        let fixture = fixture();
        let mut snapshot = fixture.profile.snapshot().clone();
        snapshot.members[0].request.name = "tampered".parse().unwrap();
        assert!(active_from_snapshot(&fixture.profile, snapshot).is_err());
        let mut snapshot = fixture.profile.snapshot().clone();
        snapshot.network.initial_admin = fixture.server;
        assert!(active_from_snapshot(&fixture.profile, snapshot).is_err());
    }

    #[test]
    fn activation_binds_the_exact_request_and_keeps_known_denials() {
        let fixture = fixture();
        let Profile::Active {
            profile: mut active,
        } = fixture.profile.clone()
        else {
            panic!()
        };
        let mut pending = Profile::Pending {
            profile: tako_network::PendingApprovalProfile {
                request: active.request.clone(),
                pending_id: tako_network::RequestId::random().unwrap(),
                issuer: fixture.server.clone(),
                expires_at: now().unwrap() + 60,
                trusted_servers: active.trusted_servers.clone(),
                snapshot: active.snapshot.clone(),
            },
        };
        accept_activation(&pending, active.clone(), &fixture.keys).unwrap();
        active.request = fixture
            .keys
            .enrollment_request(
                Some(active.snapshot.network.id.clone()),
                tako_network::DeviceKind::Laptop,
                "changed".parse().unwrap(),
            )
            .unwrap();
        assert!(accept_activation(&pending, active, &fixture.keys).is_err());
        let Profile::Active { profile: active } = fixture.profile.clone() else {
            panic!()
        };
        let Profile::Pending { profile } = &mut pending else {
            panic!()
        };
        let member = profile
            .snapshot
            .members
            .iter()
            .find(|member| member.device_id == fixture.server)
            .unwrap()
            .clone();
        let sequence = profile.snapshot.next_sequence().unwrap();
        let revocation = tako_network::Revocation::of(
            tako_network::RevocationId::random().unwrap(),
            &member,
            profile.snapshot.network.initial_admin.clone(),
            Default::default(),
            now().unwrap(),
            sequence,
            &fixture.keys,
            profile.snapshot.network.initial_admin.clone(),
        )
        .unwrap();
        profile.snapshot.revocations.push(revocation.clone());
        let merged = accept_activation(&pending, active, &fixture.keys).unwrap();
        assert_eq!(merged.snapshot().revocations, vec![revocation]);
        assert!(merged.validate(&fixture.keys).is_err());
    }

    #[test]
    fn transport_uses_the_signed_network_server_and_command_audience() {
        let fixture = fixture();
        let info = trusted_servers(&fixture.profile)
            .unwrap()
            .remove(&fixture.server)
            .unwrap();
        for command in [
            RpcRequest::Snapshot,
            RpcRequest::Begin {
                pending_id: tako_network::RequestId::random().unwrap(),
            },
        ] {
            let signed = SignedRequest::sign(
                &fixture.keys,
                fixture.profile.snapshot().network.id.clone(),
                fixture.server.clone(),
                fixture.profile.request().kind,
                now().unwrap(),
                command,
            )
            .unwrap();
            let (_, request) = prepare_request(&info, &signed).unwrap();
            assert_eq!(request.method(), reqwest::Method::POST);
            assert_eq!(request.url().scheme(), "https");
            assert_eq!(
                request.url().host_str(),
                Some(hostname(&signed.network_id, &signed.server_id).as_str())
            );
            assert_eq!(request.url().port(), Some(info.https_port));
            assert_eq!(request.url().path(), signed.request.path());
            let body: SignedRequest =
                serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(body, signed);
        }
    }

    #[test]
    fn transport_rejects_missing_and_mismatched_pins_before_connecting() {
        let fixture = fixture();
        let mut info = trusted_servers(&fixture.profile)
            .unwrap()
            .remove(&fixture.server)
            .unwrap();
        let signed = SignedRequest::sign(
            &fixture.keys,
            fixture.profile.snapshot().network.id.clone(),
            fixture.server,
            fixture.profile.request().kind,
            now().unwrap(),
            RpcRequest::Snapshot,
        )
        .unwrap();
        info.https_spki_sha256 = Some(tako_network::KeyFingerprint::of_bytes(b"wrong"));
        assert!(
            send(&info, &signed)
                .unwrap_err()
                .to_string()
                .contains("SPKI")
        );
        info.https_spki_sha256 = None;
        info.https_certificate_pem = None;
        assert!(
            send(&info, &signed)
                .unwrap_err()
                .to_string()
                .contains("pinned HTTPS")
        );
        assert!(
            hostname(&signed.network_id, &signed.server_id)
                .contains(&signed.network_id.to_string())
        );
        assert!(
            hostname(&signed.network_id, &signed.server_id)
                .contains(&signed.server_id.to_string()[..32])
        );
    }
}
