use super::*;

fn attempt(byte: u8) -> Attempt {
    Attempt {
        release: Release {
            version: [1, 2, 3],
            manifest: [1; 32],
        },
        archive: [byte; 32],
        nonce: [byte; 16],
    }
}

fn peers(n: u64) -> PeerMap {
    (1..=n)
        .map(|i| (i, format!("127.73.34.{i}").parse().unwrap()))
        .collect()
}

#[test]
fn no_stale_votes_or_cross_owner_release() {
    let members = peers(2);
    let mut votes = Votes::default();
    let mut state = State::default();
    let now = Instant::now();
    let a = attempt(1);
    let v = state.view(1, 10, &members, true);
    let request = v.report(Action::Request(a));
    assert!(votes.transition(v, &members, 9, request, now).is_none());
    assert!(
        votes
            .transition(
                state.view(1, 10, &members, false),
                &members,
                1,
                request,
                now
            )
            .is_none()
    );
    let proposal = votes.transition(v, &members, 1, request, now).unwrap();
    assert!(state.active.is_none());
    state.commit(proposal, 4);
    let v = state.view(1, 10, &members, true);
    let health = v.report(Action::Healthy);
    assert!(votes.transition(v, &members, 1, health, now).is_none());
    let later = now + HEALTH_VOTE_AGE;
    assert!(votes.transition(v, &members, 2, health, later).is_none());
    let new = state.view(2, 11, &members, true);
    assert!(votes.transition(new, &members, 1, health, later).is_none());
    let ready = new.report(Action::Healthy);
    assert!(votes.transition(new, &members, 1, ready, later).is_none());
    let changed = state.view(2, 11, &peers(3), true);
    assert!(
        votes
            .transition(
                changed,
                &peers(3),
                2,
                changed.report(Action::Healthy),
                later
            )
            .is_none()
    );
    let grant = votes.transition(new, &members, 2, ready, later).unwrap();
    let stale = new.report(Action::Finish(Outcome::Cancelled));
    state.commit(grant, 5);
    let granted = state.view(1, 11, &members, true);
    assert!(granted.turn().unwrap().granted);
    assert!(
        votes
            .transition(granted, &members, 1, stale, later)
            .is_none()
    );
    let failed = granted.report(Action::Finish(Outcome::Failed));
    assert!(
        votes
            .transition(granted, &members, 2, failed, later)
            .is_none()
    );
    let done = votes
        .transition(granted, &members, 1, failed, later)
        .unwrap();
    state.commit(done, 6);
    state.commit(proposal, 7);
    let idle = state.view(2, 11, &members, true);
    assert_eq!(idle.turn(), None);
    assert!(!idle.permits(attempt(2).release));
    assert!(!idle.permits(Release {
        manifest: [3; 32],
        ..a.release
    }));
    assert!(idle.permits(Release {
        version: [1, 2, 4],
        ..a.release
    }));
}

#[test]
fn healthy_votes_can_overlap_when_a_peer_needs_its_full_probe_budget() {
    let peers = peers(2);
    let mut votes = Votes::default();
    let mut state = State::default();
    let view = state.view(1, 1, &peers, true);
    let now = Instant::now();
    let reserved = votes
        .transition(
            view,
            &peers,
            1,
            view.report(Action::Request(attempt(1))),
            now,
        )
        .unwrap();
    state.commit(reserved, 1);
    let view = state.view(1, 1, &peers, true);
    let health = view.report(Action::Healthy);
    assert!(votes.transition(view, &peers, 1, health, now).is_none());
    let later = now + HEALTH_CHECK_TIMEOUT + Duration::from_secs(1);
    let granted = votes.transition(view, &peers, 2, health, later).unwrap();
    assert!(granted.active.unwrap().granted);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_updating_leader_keeps_its_turn_through_quorum_loss_and_restart() {
    use crate::Brokers;
    let root = tempfile::tempdir().unwrap();
    let start = |id: u64| {
        let node = Brokers::default();
        let members = peers(3);
        node.start(
            root.path().join(id.to_string()),
            "rollout".into(),
            id,
            members[&id],
            id == 1,
            Arc::new(move || members.clone().into()),
        )
        .unwrap();
        node
    };
    let mut nodes = [start(1), start(2), start(3)];
    let views = |nodes: &[Brokers]| {
        nodes
            .iter()
            .map(|n| *n.rollouts.subscribe().borrow())
            .collect::<Option<Vec<_>>>()
    };
    let wait = |nodes: &[Brokers], condition: fn(&[View]) -> bool| {
        let nodes = nodes.to_vec();
        async move {
            tokio::time::timeout(Duration::from_secs(25), async {
                loop {
                    if let Some(v) = views(&nodes)
                        && condition(&v)
                    {
                        return v;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("waiting for rollout: {:?}", views(&nodes)))
        }
    };
    let v = wait(&nodes, |v| v.iter().all(|v| v.stable)).await;
    let leader = nodes[0].primary().status().leader.unwrap();
    let owner = leader as usize - 1;
    let offer = attempt(1);
    nodes[owner]
        .rollouts
        .report(&v[owner], Action::Request(offer));
    let v = wait(&nodes, |v| v.iter().all(|v| v.turn().is_some())).await;
    for (node, view) in nodes.iter().zip(&v).take(2) {
        node.rollouts.report(view, Action::Healthy);
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(
        views(&nodes)
            .unwrap()
            .iter()
            .all(|v| !v.turn().unwrap().granted)
    );
    for (node, view) in nodes.iter().zip(&v) {
        node.rollouts.report(view, Action::Healthy);
    }
    let granted = wait(&nodes, |v| {
        v.iter().all(|v| v.turn().is_some_and(|t| t.granted))
    })
    .await;
    let other = (owner + 1) % 3;
    let survivor = (owner + 2) % 3;
    nodes[owner].stop();
    nodes[other].stop();
    let last = std::slice::from_ref(&nodes[survivor]);
    wait(last, |v| !v[0].stable).await;
    nodes[survivor]
        .rollouts
        .report(&granted[survivor], Action::Request(attempt(2)));
    nodes[other] = start(other as u64 + 1);
    let majority = [nodes[other].clone(), nodes[survivor].clone()];
    let elected = wait(&majority, |v| v.iter().all(|v| v.stable)).await;
    for (node, view) in majority.iter().zip(&elected) {
        assert_eq!(view.turn(), granted[owner].turn());
        node.rollouts
            .report(view, Action::Finish(Outcome::Installed));
    }
    nodes[owner] = start(leader);
    let v = wait(&nodes, |v| v.iter().all(|v| v.stable)).await;
    assert!(v.iter().all(|v| v.turn() == granted[owner].turn()));
    nodes[owner]
        .rollouts
        .report(&v[owner], Action::Finish(Outcome::Failed));
    let v = wait(&nodes, |v| v.iter().all(|v| v.turn().is_none())).await;
    assert!(v.iter().all(|v| !v.permits(offer.release)));
    assert!(
        nodes
            .iter()
            .all(|n| n.primary().status().phase == crate::Phase::Absent)
    );
    for n in nodes {
        n.stop();
    }
}
