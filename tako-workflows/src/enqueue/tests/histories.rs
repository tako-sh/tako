use super::*;

#[path = "../../../../test-support/history.rs"]
mod history;

/// Rebuild the executor between attempts as on a restarted server.
fn lifecycle_history(seed: u64, open: impl Fn() -> RunsDb) -> Vec<String> {
    let mut db = open();
    let mut random = history::Seed(seed);
    let mut trace = Vec::new();
    for turn in 0..12 {
        let id = format!("run-{turn}");
        let options = EnqueueOpts {
            id: Some(id.clone()),
            ..Default::default()
        };
        let payload = serde_json::json!({"turn": turn});
        assert!(!db.enqueue("work", &payload, &options).unwrap().deduplicated);
        // Retry an enqueue whose successful response was lost.
        assert!(db.enqueue("work", &payload, &options).unwrap().deduplicated);
        assert!(matches!(
            db.enqueue("other", &payload, &options),
            Err(RunsDbError::IdConflict { .. })
        ));
        let run = db.claim("old", &["work".into()], 60_000).unwrap().unwrap();
        assert_eq!(run.id, id);
        assert!(
            db.claim("competitor", &["work".into()], 60_000)
                .unwrap()
                .is_none()
        );
        db.save_step(&id, "old", "saved", &payload).unwrap();
        db.save_step(
            &id,
            "old",
            "saved",
            &serde_json::json!("duplicate response"),
        )
        .unwrap();

        let transition = random.choose(3);
        match transition {
            0 => {
                // Expiry is injected into persisted state; no wall-clock sleeps.
                db.test_execute(
                    "UPDATE {runs} SET lease_until=0 WHERE id=?1",
                    vec![id.as_str().into()],
                );
                assert_eq!(db.reclaim_expired().unwrap(), 1);
            }
            1 => db.fail(&id, "old", "retry", Some(0), false).unwrap(),
            _ => db.defer(&id, "old", Some(0)).unwrap(),
        }
        drop(db);
        db = open();
        let run = db.claim("new", &["work".into()], 60_000).unwrap().unwrap();
        assert_eq!(run.id, id);
        assert_eq!(run.step_state["saved"], payload);
        assert!(matches!(
            db.heartbeat(&id, "old", 60_000),
            Err(RunsDbError::StaleWorker)
        ));
        assert!(matches!(
            db.save_step(&id, "old", "late", &payload),
            Err(RunsDbError::StaleWorker)
        ));
        assert!(matches!(
            db.complete(&id, "old", &serde_json::Value::Null),
            Err(RunsDbError::StaleWorker)
        ));
        assert!(matches!(
            db.wait_for_event(&id, "old", "late-wait", "event", None),
            Err(RunsDbError::StaleWorker)
        ));

        let timeout = random.choose(2) == 0;
        db.wait_for_event(&id, "new", "approval", "event", timeout.then_some(0))
            .unwrap();
        if !timeout {
            assert!(
                db.claim("early", &["work".into()], 60_000)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(db.signal("unrelated", &payload).unwrap(), 0);
            assert_eq!(db.signal("event", &payload).unwrap(), 1);
            assert_eq!(db.signal("event", &serde_json::json!("retry")).unwrap(), 0);
        }
        let resumed = db
            .claim("resumed", &["work".into()], 60_000)
            .unwrap()
            .unwrap();
        assert_eq!(resumed.step_state["saved"], payload);
        assert_eq!(
            resumed.step_state["approval"],
            if timeout {
                serde_json::Value::Null
            } else {
                payload
            }
        );
        assert!(resumed.step_state.get("late").is_none());
        db.complete(&id, "resumed", &serde_json::Value::Null)
            .unwrap();
        assert!(
            db.claim("finished", &["work".into()], 60_000)
                .unwrap()
                .is_none()
        );
        assert_eq!(db.reclaim_expired().unwrap(), 0);
        trace.push(format!(
            "{id}: transition={transition} timeout={timeout} steps={}",
            resumed.step_state
        ));
    }
    trace
}

fn check_histories(run: impl Fn(u64, u8) -> Vec<String>) {
    for seed in history::seeds() {
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(seed, 0)))
            .unwrap_or_else(|error| {
                panic!("workflow history failed: seed={seed}, error={error:?}")
            });
        assert_eq!(first, run(seed, 1), "seed={seed}: logical trace changed");
    }
}

#[test]
fn workflow_lifecycle_histories_are_reproducible() {
    check_histories(|seed, _| {
        let store = HostedFixture::start();
        lifecycle_history(seed, || store.open("app"))
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires nats-server in PATH"]
fn jetstream_lifecycle_histories_are_reproducible() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = tako_broker::testing::Cluster::new(root.path(), 9, 1);
    cluster.start();
    let bus = cluster.connect(0);
    // Each pass needs a clean stream, but every restart within it must
    // replay exactly the same journal.
    check_histories(|seed, pass| {
        let config =
            WorkflowStoreConfig::broker(bus.clone(), &format!("history/{seed}-{pass}"), true);
        lifecycle_history(seed, || RunsDb::open(config.clone()).unwrap())
    });
}
