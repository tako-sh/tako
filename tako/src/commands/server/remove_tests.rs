use super::*;
use crate::{
    config::{ServerEntry, ServerInventory},
    management_http::NativeTarget,
    network::{
        Profile,
        tests::{add_legacy_server, fixture},
    },
};
use std::cell::{Cell, RefCell};

fn control(voters: &[u64]) -> ControlView {
    ControlView {
        voters: voters.iter().copied().collect(),
        leader: voters.first().copied(),
        changing_voters: false,
        hosts: BTreeSet::new(),
        generation: 0,
        protected_source: None,
    }
}

#[test]
fn only_distinct_surviving_voters_count_even_without_a_broker() {
    let report = || control(&[1, 2, 3]);
    assert!(check_survivors(1, &[]).is_err());
    assert!(check_survivors(1, &[(2, control(&[1]))]).is_err());
    assert!(check_survivors(2, &[(1, control(&[1]))]).is_ok());
    let insufficient = [(1, report()), (2, report()), (2, report()), (4, report())];
    assert!(check_survivors(1, &insufficient).is_err());
    // Revoking an unreachable leader only needs the other two voters.
    assert!(check_survivors(1, &[(2, report()), (3, report())]).is_ok());
}

#[test]
fn voter_changes_or_divergent_reports_stop_revocation() {
    let report = || control(&[1, 2, 3]);
    let mut reports = [(2, report()), (3, control(&[1, 3, 4]))];
    assert!(check_survivors(1, &reports).is_err());
    reports[1].1 = report();
    reports[1].1.changing_voters = true;
    assert!(check_survivors(1, &reports).is_err());
    reports[1].1.changing_voters = false;
    reports[1].1.leader = None;
    assert!(check_survivors(1, &reports).is_err());
}

#[test]
fn broker_source_is_protected_until_expansion_finishes() {
    let view = |hosts, protected_source| ControlView {
        hosts,
        generation: 2,
        protected_source,
        ..control(&[1, 2, 3])
    };
    let single = || view([1].into(), None);
    assert!(check_survivors(1, &[(2, single()), (3, single())]).is_err());
    let expanding = || view([1, 2, 3].into(), Some(1));
    assert!(check_survivors(1, &[(2, expanding()), (3, expanding())]).is_err());
    assert!(check_survivors(2, &[(1, expanding()), (3, expanding())]).is_ok());
    let replicated = || view([1, 2, 3].into(), None);
    assert!(check_survivors(1, &[(2, replicated()), (3, replicated())]).is_ok());
}

fn native_server() -> ServerEntry {
    let fixture = fixture();
    ServerEntry {
        native: Some(NativeTarget {
            network: crate::config::LocalNetwork {
                alias: "fleet".into(),
                name: "fleet".into(),
                id: fixture.profile.snapshot().network.id.to_string(),
                device: fixture.profile.snapshot().network.initial_admin.to_string(),
            },
            server_id: fixture.server,
            server_name: "node".parse().unwrap(),
        }),
        ..Default::default()
    }
}

struct Connection<'a>(&'a Cell<bool>);

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[tokio::test]
async fn native_removal_requires_publication_with_ssh_still_connected() {
    // A lost/denied publication must leave the remote service and its keys intact.
    for publish_succeeds in [true, false] {
        let server = native_server();
        let events = RefCell::new(Vec::new());
        let connected = Cell::new(false);
        let result = remove_remote_with(
            enrolled_target(&server).unwrap(),
            async {
                events.borrow_mut().push("connect");
                connected.set(true);
                Ok(Connection(&connected))
            },
            |target| {
                assert_eq!(Some(target), server.native.as_ref());
                assert!(connected.get(), "revocation must retain the SSH session");
                events.borrow_mut().push("revoke");
                if publish_succeeds {
                    Ok(())
                } else {
                    Err("authority unreachable or response lost".into())
                }
            },
            |_| None,
            async |_connection| {
                assert!(connected.get(), "cleanup must reuse the live SSH session");
                events.borrow_mut().push("remove");
                Ok(())
            },
        )
        .await;
        if publish_succeeds {
            result.unwrap();
            assert_eq!(*events.borrow(), ["connect", "revoke", "remove"]);
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("Removal incomplete"), "{error}");
            assert!(
                error.contains("could not confirm network revocation"),
                "{error}"
            );
            assert!(
                error.contains("Nothing on the server was deleted"),
                "{error}"
            );
            assert_eq!(*events.borrow(), ["connect", "revoke"]);
        }
        assert!(!connected.get(), "release SSH after completion or failure");
    }
}

#[tokio::test]
async fn unavailable_ssh_does_not_revoke_or_delete_the_server() {
    let error = remove_remote_with(
        enrolled_target(&native_server()).unwrap(),
        async { Err::<(), _>("SSH unavailable".into()) },
        |_| panic!("must establish SSH before revoking"),
        |_| panic!("must not check before revoking"),
        async |()| panic!("must not remove the server"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "SSH unavailable");
}

#[tokio::test]
async fn remote_cleanup_failure_reports_revoked_membership_and_how_to_finish() {
    let revoked = Cell::new(false);
    let error = remove_remote_with(
        enrolled_target(&native_server()).unwrap(),
        async { Ok(()) },
        |_| {
            revoked.set(true);
            Ok(())
        },
        |_| None,
        async |()| {
            assert!(revoked.get());
            Err("remote helper failed".into())
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("Removal incomplete"), "{error}");
    assert!(error.contains("network membership is revoked"), "{error}");
    assert!(
        error.contains("sudo /usr/local/bin/tako-server-service implode"),
        "{error}"
    );
    assert!(error.contains("remote helper failed"), "{error}");
}

#[tokio::test]
async fn becoming_the_last_server_after_revocation_keeps_its_data() {
    // Another operator removed the other server meanwhile: stop before wiping.
    let revoked = Cell::new(false);
    let error = remove_remote_with(
        enrolled_target(&native_server()).unwrap(),
        async { Ok(()) },
        |_| {
            revoked.set(true);
            Ok(())
        },
        |target| {
            assert!(revoked.get(), "check after revocation");
            Some(format!(
                "is the last server in network {}",
                target.network.name
            ))
        },
        async |()| panic!("must not delete the last server's data without --yes"),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("Removal stopped"), "{error}");
    assert!(error.contains("node is revoked"), "{error}");
    assert!(error.contains("apps and data were kept"), "{error}");
    assert!(error.contains("last server in network fleet"), "{error}");
    assert!(
        error.contains("sudo /usr/local/bin/tako-server-service implode"),
        "{error}"
    );
}

#[test]
fn unenrolled_server_cannot_be_selected_for_removal() {
    assert!(enrolled_target(&ServerEntry::default()).is_err());
}

#[test]
fn the_last_server_of_a_network_is_detected() {
    let server = native_server();
    let mut servers = ServerInventory::default();
    servers.servers.insert("fleet/node".into(), server.clone());
    assert!(is_last_server(&servers, enrolled_target(&server).unwrap()));

    let mut other = server.clone();
    if let Some(target) = &mut other.native {
        target.server_id = target.network.device.parse().unwrap();
        target.server_name = "edge".parse().unwrap();
    }
    servers.servers.insert("fleet/edge".into(), other);
    assert!(!is_last_server(&servers, enrolled_target(&server).unwrap()));
}

#[tokio::test]
async fn forced_removal_never_connects_and_keeps_preflight_for_new_revocations() {
    let called = Cell::new(false);
    let result = prepare_removal::<()>(
        true,
        false,
        async || panic!("forced removal must not open SSH"),
        async || {
            called.set(true);
            Err("the remaining servers cannot confirm quorum".into())
        },
    )
    .await;
    assert!(called.get());
    assert!(result.unwrap_err().to_string().contains("confirm quorum"));

    let result = prepare_removal::<()>(
        true,
        true,
        async || panic!("forced removal must not open SSH"),
        async || panic!("a signed revocation needs no new control decision"),
    )
    .await
    .unwrap();
    assert!(result.is_none());
}

#[test]
fn revoked_identity_is_selectable_and_reusing_its_name_requires_a_full_selector() {
    let mut fixture = fixture();
    let old = fixture.server.clone();
    let replacement = add_legacy_server(&mut fixture, "server");
    let Profile::Active { profile } = &mut fixture.profile else {
        panic!()
    };
    let now = crate::network::now().unwrap() + 1;
    let owner = &profile.snapshot.network.initial_admin;
    let revoked = profile
        .snapshot
        .plan_revocation(
            tako_network::RevocationId::random().unwrap(),
            owner,
            &old,
            now,
            &fixture.keys,
            owner.clone(),
        )
        .unwrap();
    profile.snapshot.revocations.push(revoked);
    assert!(
        !profile
            .snapshot
            .effective_members(now)
            .unwrap()
            .contains_key(&old)
    );
    let error = select_removal_member(&profile.snapshot, "fleet", "server", now)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&format!("fleet/server/{old}")));
    assert!(error.contains(&format!("fleet/server/{replacement}")));
    let (member, revoked) =
        select_removal_member(&profile.snapshot, "fleet", &old.to_string(), now).unwrap();
    assert_eq!(member.device_id, old);
    assert!(revoked);
    let (member, revoked) = select_removal_member(
        &profile.snapshot,
        "fleet",
        &format!("server/{replacement}"),
        now,
    )
    .unwrap();
    assert_eq!(member.device_id, replacement);
    assert!(!revoked);
    assert!(
        select_removal_member(&profile.snapshot, "fleet", &format!("edge/{old}"), now).is_err()
    );
}
