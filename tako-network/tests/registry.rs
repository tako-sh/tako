mod support;
use std::collections::BTreeMap;
use support::*;
use tako_network::*;

#[test]
fn one_server_bootstrap_then_second_server_preserves_network_and_existing_address() {
    let (mut snapshot, _admin_keys, root) = bootstrap();
    let network = snapshot.network.id.clone();
    let first = add_server(&mut snapshot, &root, 2);
    let address = snapshot.effective_members(2).unwrap()[&first].allowed_ip();
    assert!(address.ends_with("/128"));
    assert_eq!(snapshot.effective_members(2).unwrap().len(), 2);
    let second = add_server(&mut snapshot, &root, 3);
    assert_eq!(snapshot.network.id, network);
    let effective = snapshot.effective_members(3).unwrap();
    assert_eq!(effective[&first].allowed_ip(), address);
    assert_ne!(effective[&second].allowed_ip(), address);
}

#[test]
fn deploy_clients_have_no_management_ssh_or_unlisted_deployment_authority() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, laptop) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(scopes(&["app/prod"])),
        false,
        2,
    );
    let permissions = snapshot.permissions(&laptop, 2).unwrap();
    assert!(!snapshot.is_full(&laptop, 2).unwrap());
    assert!(permissions.ssh_user().is_none());
    assert!(permissions.can_deploy(&"app/prod".parse().unwrap()));
    assert!(!permissions.can_deploy(&"app/dev".parse().unwrap()));
    let full = snapshot.permissions(&root, 2).unwrap();
    assert_eq!(full.ssh_user().unwrap().as_str(), "tako");
    assert!(full.can_deploy(&"app/dev".parse().unwrap()));
    let keys = LocalDeviceKeys::generate().unwrap();
    assert!(
        snapshot
            .approve(
                verified(&keys, &snapshot.network.id, DeviceKind::Laptop, 3),
                approval(
                    MemberKind::Laptop,
                    Permissions::Deploy(Default::default()),
                    Some(laptop.clone()),
                    3
                ),
                &admin_keys,
                root.clone(),
            )
            .is_err()
    );
    assert!(
        snapshot
            .plan_revocation(
                RevocationId::random().unwrap(),
                &laptop,
                &root,
                3,
                &admin_keys,
                root.clone()
            )
            .is_err()
    );
}

#[test]
fn only_full_clients_delegate_and_never_beyond_their_lifetime() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, deployer) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(scopes(&["app/dev"])),
        false,
        2,
    );
    let (_full_keys, full_id) = add_laptop(&mut snapshot, &root, admin(), false, 2);
    {
        let member = snapshot
            .members
            .iter_mut()
            .find(|m| m.device_id == full_id)
            .unwrap();
        member.expires_at = Some(20);
        member.sign(&admin_keys, root.clone()).unwrap();
    }
    let keys = LocalDeviceKeys::generate().unwrap();
    let evidence = verified(&keys, &snapshot.network.id, DeviceKind::Laptop, 3);
    for permissions in [admin(), Permissions::Deploy(scopes(&["app/dev"]))] {
        let command = approval(MemberKind::Laptop, permissions, Some(deployer.clone()), 3);
        assert!(
            snapshot
                .approve(evidence.clone(), command, &admin_keys, root.clone())
                .is_err()
        );
    }
    let mut command = approval(
        MemberKind::Laptop,
        Permissions::Deploy(scopes(&["app/prod"])),
        Some(full_id.clone()),
        3,
    );
    command.expires_at = Some(19);
    snapshot
        .approve(evidence.clone(), command.clone(), &admin_keys, root.clone())
        .unwrap();
    command.permissions = admin();
    snapshot
        .approve(evidence.clone(), command.clone(), &admin_keys, root.clone())
        .unwrap();
    command.expires_at = None;
    assert!(
        snapshot
            .approve(evidence.clone(), command.clone(), &admin_keys, root.clone())
            .is_err()
    );
    command.expires_at = Some(19);
    command.independent_root = true;
    assert!(
        snapshot
            .approve(evidence, command, &admin_keys, root.clone())
            .is_err()
    );
    assert!(!snapshot.is_full(&full_id, 20).unwrap());
    assert!(snapshot.is_full(&root, 20).unwrap());
}

#[test]
fn revoking_an_approver_keeps_earlier_approvals_and_voids_later_ones() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, successor) = add_laptop(&mut snapshot, &root, admin(), true, 2);
    let (_, delegated) = add_laptop(&mut snapshot, &root, admin(), false, 3);
    let mut stale = snapshot.clone();
    revoke(
        &mut snapshot,
        &successor,
        &root,
        4,
        &admin_keys,
        root.clone(),
    );
    // A replica that has not seen the revocation keeps accepting the revoked
    // approver, and the approved device's own grants.
    let (_, late) = add_laptop(
        &mut stale,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        5,
    );
    let (_, grandchild) = add_laptop(
        &mut stale,
        &delegated,
        Permissions::Deploy(Default::default()),
        false,
        5,
    );
    for id in [&late, &grandchild] {
        let member = stale.members.iter().find(|m| &m.device_id == id).unwrap();
        snapshot.members.push(member.clone());
    }
    let effective = snapshot.effective_members(5).unwrap();
    assert!(effective.contains_key(&successor));
    assert!(!effective.contains_key(&root));
    assert!(
        !effective.contains_key(&late),
        "approved after its approver was revoked"
    );
    assert!(
        effective.contains_key(&delegated),
        "revocation does not cascade"
    );
    assert!(effective.contains_key(&grandchild));
    let (_, replacement) = add_laptop(
        &mut snapshot,
        &successor,
        Permissions::Deploy(Default::default()),
        false,
        6,
    );
    assert!(
        snapshot
            .effective_members(6)
            .unwrap()
            .contains_key(&replacement)
    );
}

#[test]
fn monotonic_sequence_orders_same_second_records_and_persists() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, child) = add_laptop(&mut snapshot, &root, Permissions::Full, false, 5);
    let child_sequence = snapshot
        .members
        .iter()
        .find(|member| member.device_id == child)
        .unwrap()
        .sequence;
    // The revocation and the child approval share wall-clock second 5, but the
    // persisted sequence records that the approval happened first.
    let denial = snapshot
        .plan_revocation(
            RevocationId::random().unwrap(),
            &child,
            &root,
            5,
            &admin_keys,
            root.clone(),
        )
        .unwrap();
    assert!(denial.sequence > child_sequence);
    snapshot.revocations.push(denial);
    let effective = snapshot.effective_members(6).unwrap();
    assert!(effective.contains_key(&child));
    assert!(!effective.contains_key(&root));
    let encoded = serde_json::to_vec(&snapshot).unwrap();
    let decoded: RegistrySnapshot = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded, snapshot);
    decoded.validate().unwrap();
    // Sequence order, not timestamp order, decides whether a revoked approver
    // invalidated a later admission.
    let mut earlier_revocation = snapshot.clone();
    earlier_revocation.revocations[0].sequence = child_sequence;
    earlier_revocation.revocations[0]
        .sign(&admin_keys, root.clone())
        .unwrap();
    assert!(
        !earlier_revocation
            .effective_members(6)
            .unwrap()
            .contains_key(&child)
    );
    let mut unsigned = decoded;
    unsigned.revocations[0].sequence = 0;
    assert!(unsigned.validate().is_err());
    let mut unsigned = snapshot;
    unsigned.members[0].sequence = 0;
    assert!(unsigned.validate().is_err());
}

#[test]
fn revocation_refuses_the_last_server_and_profile_needs_one() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let first = add_server(&mut snapshot, &root, 2);
    assert!(matches!(
        snapshot.plan_revocation(
            RevocationId::random().unwrap(),
            &root,
            &first,
            3,
            &admin_keys,
            root.clone()
        ),
        Err(Error::PermissionDenied(_))
    ));
    let second = add_server(&mut snapshot, &root, 3);
    revoke(&mut snapshot, &root, &first, 4, &admin_keys, root.clone());
    assert!(snapshot.effective_members(4).unwrap().contains_key(&second));
    assert!(
        snapshot
            .members
            .iter()
            .find(|m| m.device_id == first)
            .is_some()
    );
    // A profile without any effective server is unusable and rejected.
    let (keys, laptop) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        5,
    );
    let request = snapshot
        .members
        .iter()
        .find(|m| m.device_id == laptop)
        .unwrap()
        .request
        .clone();
    let profile = NetworkPublicProfile {
        request,
        trusted_servers: BTreeMap::new(),
        snapshot: {
            let mut empty = snapshot.clone();
            empty
                .members
                .retain(|m| !matches!(m.kind, MemberKind::Server(_)));
            empty
        },
    };
    // The malicious client cannot alter its own key in the embedded request.
    assert!(profile.validate_for(&keys, 5).is_err());
}

#[test]
fn revocation_refuses_self_and_the_last_full_client() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    assert!(matches!(
        snapshot.plan_revocation(
            RevocationId::random().unwrap(),
            &root,
            &root,
            2,
            &admin_keys,
            root.clone()
        ),
        Err(Error::PermissionDenied(_))
    ));
    let server = add_server(&mut snapshot, &root, 2);
    assert!(matches!(
        snapshot.plan_revocation(
            RevocationId::random().unwrap(),
            &server,
            &root,
            3,
            &admin_keys,
            root.clone()
        ),
        Err(Error::PermissionDenied(_))
    ));
    let (_, second) = add_laptop(&mut snapshot, &root, admin(), false, 3);
    revoke(&mut snapshot, &server, &root, 4, &admin_keys, root.clone());
    assert!(snapshot.is_full(&second, 4).unwrap());
}

#[test]
fn accepted_denials_survive_revocation_of_their_actor_and_stale_actor_acceptance() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, second) = add_laptop(&mut snapshot, &root, admin(), true, 2);
    let (_, target) = add_laptop(
        &mut snapshot,
        &second,
        Permissions::Deploy(Default::default()),
        false,
        3,
    );
    let mut stale = snapshot.clone();
    revoke(&mut snapshot, &second, &root, 4, &admin_keys, root.clone());
    let denial = stale
        .plan_revocation(
            RevocationId::random().unwrap(),
            &root,
            &target,
            5,
            &admin_keys,
            root.clone(),
        )
        .unwrap();
    stale.revocations.push(denial.clone());
    snapshot.revocations.push(denial);
    assert!(!snapshot.effective_members(6).unwrap().contains_key(&target));
    assert!(snapshot.is_full(&second, 6).unwrap());
}

#[test]
fn revocation_bans_reused_keys_even_with_new_device_ids_and_fresh_approvals() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (victim_keys, victim) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        2,
    );
    revoke(&mut snapshot, &root, &victim, 3, &admin_keys, root.clone());
    let attacker = LocalDeviceKeys::generate().unwrap();
    let mut reused_wg = snapshot
        .members
        .iter()
        .find(|m| m.device_id == victim)
        .unwrap()
        .clone();
    reused_wg.request.ssh_public_key = attacker.ssh_public_key().unwrap();
    reused_wg.request.signing_public_key = attacker.signing_public_key().unwrap();
    reused_wg.request.device_id = None;
    reused_wg.request.proof = attacker
        .sign(
            ENROLLMENT_NAMESPACE,
            &reused_wg.request.canonical_bytes().unwrap(),
        )
        .unwrap();
    reused_wg.device_id = reused_wg
        .request
        .device_id_for(&snapshot.network.id)
        .unwrap();
    let wg_id = reused_wg.device_id.clone();
    reused_wg.sign(&admin_keys, root.clone()).unwrap();
    snapshot.members.push(reused_wg);
    let mut reused_ssh = snapshot
        .members
        .iter()
        .find(|m| m.device_id == victim)
        .unwrap()
        .clone();
    reused_ssh.request.wg_public_key = attacker.wg_public_key().unwrap();
    reused_ssh.request.proof = victim_keys
        .sign(
            ENROLLMENT_NAMESPACE,
            &reused_ssh.request.canonical_bytes().unwrap(),
        )
        .unwrap();
    reused_ssh.device_id = reused_ssh
        .request
        .device_id_for(&snapshot.network.id)
        .unwrap();
    let ssh_id = reused_ssh.device_id.clone();
    reused_ssh.sign(&admin_keys, root.clone()).unwrap();
    snapshot.members.push(reused_ssh);
    let effective = snapshot.effective_members(4).unwrap();
    assert!(!effective.contains_key(&victim));
    assert!(!effective.contains_key(&wg_id));
    assert!(!effective.contains_key(&ssh_id));
    assert!(effective.contains_key(&root));
}

#[test]
fn unverified_copied_key_claim_does_not_quarantine_existing_peer() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, victim) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        2,
    );
    let attacker = LocalDeviceKeys::generate().unwrap();
    let mut claim = snapshot
        .members
        .iter()
        .find(|m| m.device_id == victim)
        .unwrap()
        .clone();
    claim.wg_verified = false;
    claim.request.ssh_public_key = attacker.ssh_public_key().unwrap();
    claim.request.signing_public_key = attacker.signing_public_key().unwrap();
    claim.request.proof = attacker
        .sign(
            ENROLLMENT_NAMESPACE,
            &claim.request.canonical_bytes().unwrap(),
        )
        .unwrap();
    claim.device_id = claim.request.device_id_for(&snapshot.network.id).unwrap();
    let attacker_id = claim.device_id.clone();
    claim.sign(&admin_keys, root.clone()).unwrap();
    snapshot.members.push(claim);
    let effective = snapshot.effective_members(3).unwrap();
    assert!(effective.contains_key(&victim));
    assert!(!effective.contains_key(&attacker_id));
}

#[test]
fn missing_ancestry_cycles_and_unauthorized_roots_grant_nothing() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_a_keys, a) = add_laptop(&mut snapshot, &root, admin(), false, 2);
    let (_, b) = add_laptop(&mut snapshot, &a, admin(), false, 3);
    {
        let member = snapshot
            .members
            .iter_mut()
            .find(|m| m.device_id == a)
            .unwrap();
        member.approved_by = Some(b.clone());
        member.sign(&admin_keys, root.clone()).unwrap();
    }
    let effective = snapshot.effective_members(4).unwrap();
    assert_eq!(effective.len(), 1);
    assert!(effective.contains_key(&root));
    snapshot.members.retain(|m| m.device_id != b);
    assert!(!snapshot.is_full(&a, 4).unwrap());
    {
        let member = snapshot
            .members
            .iter_mut()
            .find(|m| m.device_id == a)
            .unwrap();
        member.approved_by = None;
        member.sign(&admin_keys, root.clone()).unwrap();
    }
    assert!(!snapshot.is_full(&a, 4).unwrap());
}

#[test]
fn immutable_conflicts_fail_closed_but_identical_duplicate_delivery_is_safe() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    snapshot.members.push(snapshot.members[0].clone());
    assert!(snapshot.is_full(&root, 2).unwrap());
    snapshot.members[1].permissions = Permissions::Deploy(Default::default());
    snapshot.members[1].sign(&admin_keys, root.clone()).unwrap();
    assert!(matches!(
        snapshot.effective_members(2),
        Err(Error::Conflict("member"))
    ));
}

#[test]
fn offline_restarted_removed_and_new_servers_remain_pending_without_current_ack() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let a = add_server(&mut snapshot, &root, 2);
    let b = add_server(&mut snapshot, &root, 3);
    let (_, target) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        4,
    );
    let denial = revoke(&mut snapshot, &root, &target, 5, &admin_keys, root.clone());
    let boot_a = BootId::random().unwrap();
    let boot_b = BootId::random().unwrap();
    snapshot.acks.push(Ack {
        revocation: denial.clone(),
        server: a.clone(),
        boot: boot_a.clone(),
    });
    snapshot.acks.push(Ack {
        revocation: denial.clone(),
        server: b.clone(),
        boot: boot_b.clone(),
    });
    let mut reachable = BTreeMap::from([(a.clone(), boot_a)]);
    let status = snapshot
        .revocation_progress(&denial, &reachable, 6)
        .unwrap();
    assert!(status.applied_servers.contains(&a));
    assert!(status.pending_servers.contains(&b));
    reachable.insert(b.clone(), BootId::random().unwrap());
    assert!(
        snapshot
            .revocation_progress(&denial, &reachable, 6)
            .unwrap()
            .pending_servers
            .contains(&b)
    );
    reachable.insert(b.clone(), boot_b);
    assert!(
        snapshot
            .revocation_progress(&denial, &reachable, 6)
            .unwrap()
            .pending_servers
            .is_empty()
    );
    snapshot.members.retain(|m| m.device_id != b);
    reachable.remove(&b);
    // A removed server is omitted instead of wedging progress forever.
    assert!(
        !snapshot
            .revocation_progress(&denial, &reachable, 6)
            .unwrap()
            .pending_servers
            .contains(&b)
    );
    let c = add_server(&mut snapshot, &root, 6);
    assert!(
        snapshot
            .revocation_progress(&denial, &reachable, 6)
            .unwrap()
            .pending_servers
            .contains(&c)
    );
    // An offline server times out and is also omitted from the quorum.
    assert!(
        !snapshot
            .revocation_progress(&denial, &reachable, 5 + REVOCATION_ACK_TIMEOUT_SECONDS)
            .unwrap()
            .pending_servers
            .contains(&c)
    );
    assert!(
        !snapshot
            .revocation_progress(&denial, &reachable, 5 + REVOCATION_ACK_TIMEOUT_SECONDS)
            .unwrap()
            .pending_servers
            .contains(&a)
    );
}

#[test]
fn revoked_servers_are_not_required_for_revocation_progress() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let first = add_server(&mut snapshot, &root, 2);
    let second = add_server(&mut snapshot, &root, 3);
    let (_, target) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        4,
    );
    let denial = revoke(&mut snapshot, &root, &target, 5, &admin_keys, root.clone());
    assert!(snapshot.revocations.iter().any(|r| r.id == denial));
    let revocation = snapshot
        .revocations
        .iter()
        .find(|r| r.id == denial)
        .unwrap()
        .clone();
    assert!(revocation.captured_servers.contains(&first));
    // Retiring one server removes it from the required quorum without losing
    // the revocation or requiring an ACK from a revoked member.
    revoke(&mut snapshot, &root, &first, 6, &admin_keys, root.clone());
    let progress = snapshot
        .revocation_progress(&denial, &BTreeMap::new(), 7)
        .unwrap();
    assert!(!progress.pending_servers.contains(&first));
    assert!(!progress.applied_servers.contains(&first));
    assert!(progress.pending_servers.contains(&second));
}

#[test]
fn server_retirement_does_not_invalidate_admissions_accepted_on_that_server() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let server = add_server(&mut snapshot, &root, 2);
    add_server(&mut snapshot, &root, 2);
    let (_, laptop) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        3,
    );
    revoke(&mut snapshot, &root, &server, 4, &admin_keys, root.clone());
    let effective = snapshot.effective_members(4).unwrap();
    assert!(!effective.contains_key(&server));
    assert!(effective.contains_key(&laptop));
    assert!(effective.contains_key(&root));
}

#[test]
fn public_profile_binds_device_request_and_server_pins_but_contains_no_private_key() {
    let (mut snapshot, _admin_keys, root) = bootstrap();
    add_server(&mut snapshot, &root, 2);
    let (keys, id) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        3,
    );
    let request = snapshot
        .members
        .iter()
        .find(|m| m.device_id == id)
        .unwrap()
        .request
        .clone();
    let trusted_servers = snapshot
        .members
        .iter()
        .filter_map(|m| match &m.kind {
            MemberKind::Server(s) => Some((m.device_id.clone(), s.clone())),
            _ => None,
        })
        .collect();
    let mut profile = NetworkPublicProfile {
        request,
        trusted_servers,
        snapshot,
    };
    profile.validate_for(&keys, 3).unwrap();
    assert!(
        profile
            .validate_for(&LocalDeviceKeys::generate().unwrap(), 3)
            .is_err()
    );
    let json = serde_json::to_string(&profile).unwrap();
    assert!(!json.contains(keys.wireguard_private_key().unwrap().as_str()));
    assert!(!json.contains("PRIVATE KEY"));
    profile
        .trusted_servers
        .values_mut()
        .next()
        .unwrap()
        .https_spki_sha256 = Some(KeyFingerprint::of_bytes(b"substituted pin"));
    assert!(profile.validate_for(&keys, 3).is_err());
}

#[test]
fn even_full_device_admin_cannot_mint_an_independent_root_on_a_stale_replica() {
    let (snapshot, admin_keys, root) = bootstrap();
    let keys = LocalDeviceKeys::generate().unwrap();
    let mut command = approval(MemberKind::Laptop, admin(), Some(root.clone()), 2);
    command.independent_root = true;
    let evidence = verified(&keys, &snapshot.network.id, DeviceKind::Laptop, 2);
    assert!(
        snapshot
            .approve(evidence.clone(), command.clone(), &admin_keys, root.clone())
            .is_err()
    );
    command.approved_by = None;
    assert!(
        snapshot
            .approve(evidence.clone(), command.clone(), &admin_keys, root.clone())
            .is_err()
    );
    snapshot
        .approve_independent_root(evidence, command, &admin_keys, root.clone())
        .unwrap();
}

#[test]
fn endpoint_validation_rejects_loopback_broadcast_mapped_loopback_and_zero_ports() {
    let keys = LocalDeviceKeys::generate().unwrap();
    for endpoint in [
        "127.0.0.1:51820",
        "255.255.255.255:51820",
        "[::ffff:127.0.0.1]:51820",
        "[::]:51820",
        "224.0.0.1:51820",
        "203.0.113.1:0",
    ] {
        let server = ServerInfo {
            wireguard_endpoint: endpoint.parse().unwrap(),
            ssh_host_key: keys.ssh_public_key().unwrap(),
            ssh_port: 22,
            https_port: 443,
            https_certificate_pem: None,
            https_spki_sha256: None,
        };
        assert!(server.validate().is_err(), "{endpoint}");
    }
}

#[test]
fn independent_operator_recovery_works_after_every_full_client_is_revoked() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    deny(&mut snapshot, &root, 2, &admin_keys, root.clone());
    assert!(snapshot.effective_members(3).unwrap().is_empty());
    let keys = LocalDeviceKeys::generate().unwrap();
    let mut command = approval(MemberKind::Laptop, admin(), None, 3);
    command.independent_root = true;
    let member = snapshot
        .approve_independent_root(
            verified(&keys, &snapshot.network.id, DeviceKind::Laptop, 3),
            command,
            &admin_keys,
            root.clone(),
        )
        .unwrap();
    let id = member.device_id.clone();
    snapshot.members.push(member);
    assert!(snapshot.is_full(&id, 3).unwrap());
    assert!(!snapshot.is_full(&root, 3).unwrap());
}

#[test]
fn conflicting_revocation_and_unknown_nested_permissions_fail_closed() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let (_, target) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        2,
    );
    revoke(&mut snapshot, &root, &target, 3, &admin_keys, root.clone());
    let mut conflicting = snapshot.revocations[0].clone();
    conflicting.target = root.clone();
    conflicting.sign(&admin_keys, root.clone()).unwrap();
    snapshot.revocations.push(conflicting);
    assert!(matches!(
        snapshot.effective_members(4),
        Err(Error::Conflict("revocation"))
    ));
    let mut encoded = serde_json::to_value(&snapshot.members[0]).unwrap();
    encoded["permissions"] = serde_json::json!({
        "network_admin": true,
        "server_admin": true,
        "ssh_user": null,
        "deployments": [],
        "sql_writer": true
    });
    assert!(serde_json::from_value::<Member>(encoded).is_err());
}

#[test]
fn request_approval_profile_and_online_import_activate_without_a_third_file() {
    let (mut server_state, old_laptop, admin_id) = bootstrap();
    let server_id = add_server(&mut server_state, &admin_id, 2);
    let new_laptop = LocalDeviceKeys::generate().unwrap();
    let request = new_laptop
        .enrollment_request(None, DeviceKind::Laptop, "new-laptop".parse().unwrap())
        .unwrap();
    let request_file = serde_json::to_vec(&request).unwrap();
    let received_request: EnrollmentRequest = serde_json::from_slice(&request_file).unwrap();
    received_request.verify().unwrap();
    assert!(server_state.is_full(&admin_id, 3).unwrap());
    let stored_entitlement = approval(
        MemberKind::Laptop,
        Permissions::Deploy(Default::default()),
        Some(admin_id.clone()),
        3,
    );
    let trusted_servers = server_state
        .members
        .iter()
        .filter_map(|member| match &member.kind {
            MemberKind::Server(server) => Some((member.device_id.clone(), server.clone())),
            MemberKind::Laptop => None,
        })
        .collect();
    let pending = PendingApprovalProfile {
        request: received_request,
        pending_id: RequestId::random().unwrap(),
        issuer: server_id,
        expires_at: 3600,
        trusted_servers,
        snapshot: server_state.clone(),
    };
    let approval_file = serde_json::to_vec(&pending).unwrap();
    let imported: PendingApprovalProfile = serde_json::from_slice(&approval_file).unwrap();
    imported.validate_for(&new_laptop, 1000).unwrap();
    let device_id = request.device_id_for(&server_state.network.id).unwrap();
    assert!(
        !server_state
            .effective_members(1000)
            .unwrap()
            .contains_key(&device_id)
    );
    let (challenge, pending_challenge) =
        WgChallenge::begin(&request, server_state.network.id.clone(), 1000, 1060).unwrap();
    assert!(
        old_laptop
            .answer_challenge(&challenge, &request, 1000)
            .is_err()
    );
    let response = new_laptop
        .answer_challenge(&challenge, &request, 1000)
        .unwrap();
    let verified = pending_challenge.verify(&response, 1001).unwrap();
    let mut activation = stored_entitlement;
    activation.created_at = 1001;
    let member = server_state
        .approve(verified, activation, &old_laptop, admin_id.clone())
        .unwrap();
    server_state.members.push(member);
    let active = NetworkPublicProfile {
        request,
        trusted_servers: imported.trusted_servers,
        snapshot: server_state,
    };
    active.validate_for(&new_laptop, 1001).unwrap();
    assert!(
        active
            .snapshot
            .effective_members(1001)
            .unwrap()
            .contains_key(&device_id)
    );
    let encoded = String::from_utf8(approval_file).unwrap();
    assert!(!encoded.contains(new_laptop.wireguard_private_key().unwrap().as_str()));
}

#[test]
fn pending_profile_requires_own_keys_live_deadlines_and_an_effective_pinned_issuer() {
    let (mut snapshot, _admin_keys, root) = bootstrap();
    let issuer = add_server(&mut snapshot, &root, 2);
    let keys = LocalDeviceKeys::generate().unwrap();
    let request = keys
        .enrollment_request_expiring(
            None,
            DeviceKind::Laptop,
            "pending".parse().unwrap(),
            Some(50),
        )
        .unwrap();
    let trusted_servers = snapshot
        .members
        .iter()
        .filter_map(|member| match &member.kind {
            MemberKind::Server(server) => Some((member.device_id.clone(), server.clone())),
            MemberKind::Laptop => None,
        })
        .collect();
    let mut profile = PendingApprovalProfile {
        request,
        pending_id: RequestId::random().unwrap(),
        issuer: issuer.clone(),
        expires_at: 40,
        trusted_servers,
        snapshot,
    };
    profile.validate_for(&keys, 3).unwrap();
    assert!(
        profile
            .validate_for(&LocalDeviceKeys::generate().unwrap(), 3)
            .is_err()
    );
    assert!(profile.validate_for(&keys, 40).is_err());
    profile.expires_at = 100;
    assert!(profile.validate_for(&keys, 50).is_err());
    profile.issuer = root;
    assert!(profile.validate_for(&keys, 3).is_err());
    profile.issuer = issuer.clone();
    profile
        .trusted_servers
        .get_mut(&issuer)
        .unwrap()
        .https_certificate_pem = None;
    if let MemberKind::Server(server) = &mut profile
        .snapshot
        .members
        .iter_mut()
        .find(|member| member.device_id == issuer)
        .unwrap()
        .kind
    {
        server.https_certificate_pem = None;
    }
    assert!(profile.validate_for(&keys, 3).is_err());
}

#[test]
fn online_wg_proof_does_not_activate_an_entitlement_whose_approver_was_revoked() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    add_server(&mut snapshot, &root, 2);
    let keys = LocalDeviceKeys::generate().unwrap();
    let request = keys
        .enrollment_request(None, DeviceKind::Laptop, "pending".parse().unwrap())
        .unwrap();
    let mut stored_entitlement = approval(
        MemberKind::Laptop,
        Permissions::Deploy(Default::default()),
        Some(root.clone()),
        3,
    );
    deny(&mut snapshot, &root, 4, &admin_keys, root.clone());
    let (challenge, pending) =
        WgChallenge::begin(&request, snapshot.network.id.clone(), 5, 65).unwrap();
    let response = keys.answer_challenge(&challenge, &request, 5).unwrap();
    let verified = pending.verify(&response, 5).unwrap();
    stored_entitlement.created_at = 5;
    assert!(
        snapshot
            .approve(verified, stored_entitlement, &admin_keys, root.clone())
            .is_err()
    );
    assert_eq!(snapshot.members.len(), 2);
}

#[test]
fn public_transport_certificates_are_parsed_and_spki_is_only_a_derived_check() {
    let (mut snapshot, _admin_keys, root) = bootstrap();
    let server_id = add_server(&mut snapshot, &root, 2);
    let MemberKind::Server(mut server) = snapshot
        .members
        .iter()
        .find(|member| member.device_id == server_id)
        .unwrap()
        .kind
        .clone()
    else {
        panic!("server expected")
    };
    server.validate().unwrap();
    let certificate =
        openssl::x509::X509::from_pem(server.https_certificate_pem.as_ref().unwrap().as_bytes())
            .unwrap();
    assert!(
        certificate
            .verify(&certificate.public_key().unwrap())
            .unwrap()
    );
    server.https_spki_sha256 = server.https_spki_fingerprint().unwrap();
    assert!(server.https_spki_sha256.is_some());
    server.validate().unwrap();
    server.https_spki_sha256 = Some(KeyFingerprint::of_bytes(b"different key"));
    assert!(server.validate().is_err());
    server.https_spki_sha256 = server.https_spki_fingerprint().unwrap();
    server.https_certificate_pem = None;
    assert!(server.validate().is_err());
}

#[test]
fn https_certificate_field_rejects_malformed_oversize_bundled_and_extra_data() {
    let (mut snapshot, _admin_keys, root) = bootstrap();
    let server_id = add_server(&mut snapshot, &root, 2);
    let MemberKind::Server(server) = snapshot
        .members
        .iter()
        .find(|member| member.device_id == server_id)
        .unwrap()
        .kind
        .clone()
    else {
        panic!("server expected")
    };
    let valid = server.https_certificate_pem.clone().unwrap();
    let invalid = [
        String::new(),
        "not PEM".into(),
        "x".repeat(MAX_CERTIFICATE_PEM_BYTES + 1),
        format!("{valid}{valid}"),
        format!("{valid}unexpected data"),
        format!("{valid}-----BEGIN PRIVATE KEY-----\nnot allowed\n-----END PRIVATE KEY-----\n"),
    ];
    for pem in invalid {
        let mut changed = server.clone();
        changed.https_certificate_pem = Some(pem);
        assert!(changed.validate().is_err());
    }
    let mut crlf = server;
    crlf.https_certificate_pem = Some(valid.replace('\n', "\r\n"));
    crlf.validate().unwrap();
}

#[test]
fn permissions_have_one_shape_and_earlier_rows_do_not_decode() {
    assert_eq!(
        serde_json::to_value(Permissions::Full).unwrap(),
        serde_json::json!("full")
    );
    assert_eq!(
        serde_json::to_value(Permissions::Deploy(scopes(&["app/prod"]))).unwrap(),
        serde_json::json!({"deploy": ["app/prod"]})
    );
    assert_eq!(
        serde_json::from_value::<Permissions>(serde_json::json!({"deploy": ["app/prod"]})).unwrap(),
        Permissions::Deploy(scopes(&["app/prod"]))
    );
    // The four-field shape written by earlier versions is not read.
    assert!(
        serde_json::from_value::<Permissions>(serde_json::json!(
            {"network_admin": true, "server_admin": true, "ssh_user": "tako", "deployments": []}
        ))
        .is_err()
    );
    let (snapshot, _, _) = bootstrap();
    let mut earlier = serde_json::to_value(&snapshot.members[0]).unwrap();
    let independent = earlier["independent_root"].take();
    earlier.as_object_mut().unwrap().remove("independent_root");
    earlier["independent_admin"] = independent;
    assert!(serde_json::from_value::<Member>(earlier).is_err());
    // A laptop is always a key of a named client.
    let mut unnamed = snapshot.members[0].clone();
    unnamed.client = None;
    assert!(unnamed.validate().is_err());
}

#[test]
fn active_servers_cannot_share_a_name_but_retired_names_can_be_reused() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let first = add_named_server(&mut snapshot, &root, "edge-a", 2).unwrap();
    assert!(matches!(
        add_named_server(&mut snapshot, &root, "EDGE-A", 3),
        Err(Error::Conflict("server name"))
    ));
    // A laptop may share a server's name; only servers are published as names.
    let keys = LocalDeviceKeys::generate().unwrap();
    snapshot
        .approve(
            verified_named(&keys, &snapshot.network.id, DeviceKind::Laptop, "edge-a", 3),
            approval(
                MemberKind::Laptop,
                Permissions::Deploy(Default::default()),
                Some(root.clone()),
                3,
            ),
            &admin_keys,
            root.clone(),
        )
        .unwrap();
    add_named_server(&mut snapshot, &root, "edge-b", 4).unwrap();
    revoke(&mut snapshot, &root, &first, 4, &admin_keys, root.clone());
    add_named_server(&mut snapshot, &root, "edge-a", 5).unwrap();
}

fn add_client(
    snapshot: &mut RegistrySnapshot,
    by: &DeviceId,
    name: &str,
    now: u64,
    signer_keys: &LocalDeviceKeys,
    signer: DeviceId,
) -> std::result::Result<DeviceId, Error> {
    let keys = LocalDeviceKeys::generate().unwrap();
    let mut command = approval(MemberKind::Laptop, admin(), Some(by.clone()), now);
    command.client = Some(name.parse().unwrap());
    let member = snapshot.approve(
        verified_named(&keys, &snapshot.network.id, DeviceKind::Laptop, name, now),
        command,
        signer_keys,
        signer,
    )?;
    let id = member.device_id.clone();
    snapshot.members.push(member);
    Ok(id)
}

#[test]
fn a_client_name_holds_one_active_key_and_replacing_it_keeps_the_name() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let first = add_client(
        &mut snapshot,
        &root,
        "github-ci",
        2,
        &admin_keys,
        root.clone(),
    )
    .unwrap();
    assert!(matches!(
        add_client(
            &mut snapshot,
            &root,
            "GitHub-CI",
            3,
            &admin_keys,
            root.clone()
        ),
        Err(Error::Conflict("client name"))
    ));
    revoke(&mut snapshot, &root, &first, 4, &admin_keys, root.clone());
    let second = add_client(
        &mut snapshot,
        &root,
        "github-ci",
        5,
        &admin_keys,
        root.clone(),
    )
    .unwrap();
    let statuses = snapshot.member_statuses(5).unwrap();
    assert_eq!(statuses[&first].1, MemberStatus::Replaced);
    assert_eq!(statuses[&second].1, MemberStatus::Active);
    let names = snapshot.client_names();
    assert_eq!(names[&first], names[&second]);
}

#[test]
fn concurrent_admissions_of_one_name_converge_on_the_earliest() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    let mut other = snapshot.clone();
    let late = add_client(&mut snapshot, &root, "alice", 3, &admin_keys, root.clone()).unwrap();
    let early = add_client(&mut other, &root, "alice", 2, &admin_keys, root.clone()).unwrap();
    let member = other.members.iter().find(|m| m.device_id == early).unwrap();
    snapshot.members.push(member.clone());
    let statuses = snapshot.member_statuses(4).unwrap();
    assert_eq!(statuses[&early].1, MemberStatus::Active);
    assert_eq!(statuses[&late].1, MemberStatus::Conflict);
    assert!(!snapshot.effective_members(4).unwrap().contains_key(&late));
}

#[test]
fn servers_cannot_carry_a_client_name() {
    let (snapshot, admin_keys, root) = bootstrap();
    let keys = LocalDeviceKeys::generate().unwrap();
    let mut command = approval(
        MemberKind::Server(server_info(&keys)),
        admin(),
        Some(root.clone()),
        2,
    );
    command.client = Some("edge".parse().unwrap());
    assert!(
        snapshot
            .approve(
                verified(&keys, &snapshot.network.id, DeviceKind::Server, 2),
                command,
                &admin_keys,
                root.clone(),
            )
            .is_err()
    );
}

#[test]
fn forged_unsigned_and_tampered_records_are_rejected() {
    let (mut snapshot, admin_keys, root) = bootstrap();
    snapshot.validate().unwrap();
    let (_, victim) = add_laptop(
        &mut snapshot,
        &root,
        Permissions::Deploy(Default::default()),
        false,
        2,
    );
    let mut tampered = snapshot.clone();
    tampered.members[0].permissions = Permissions::Deploy(Default::default());
    assert!(tampered.validate().is_err());
    let mut unsigned = snapshot.clone();
    unsigned.members[0].signature.clear();
    assert!(unsigned.validate().is_err());
    let mut missing = serde_json::to_value(&snapshot.members[0]).unwrap();
    missing.as_object_mut().unwrap().remove("signature");
    assert!(serde_json::from_value::<Member>(missing).is_err());
    let revocation = snapshot
        .plan_revocation(
            RevocationId::random().unwrap(),
            &root,
            &victim,
            3,
            &admin_keys,
            root.clone(),
        )
        .unwrap();
    let mut unsigned_snapshot = snapshot.clone();
    let mut unsigned_revocation = revocation.clone();
    unsigned_revocation.signature.clear();
    unsigned_snapshot.revocations.push(unsigned_revocation);
    assert!(unsigned_snapshot.validate().is_err());
    let mut wrong = snapshot;
    let mut changed = revocation;
    changed.target = root;
    wrong.revocations.push(changed);
    assert!(wrong.validate().is_err());
}
