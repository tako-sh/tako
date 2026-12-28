//! Cron schedules carry the workflow's retry budget into the runs they create.

use super::*;
use crate::cron::{register_schedules, tick_once};

fn schedule(name: &str, max_attempts: Option<u32>) -> ScheduleSpec {
    ScheduleSpec {
        name: name.into(),
        cron: "* * * * * *".into(),
        max_attempts,
    }
}

/// Budgets of a workflow's runs, smallest first.
fn budgets(db: &RunsDb, name: &str) -> Vec<u32> {
    let (runs, _) = db.list_runs(None, Some(name), 200).unwrap();
    let mut budgets: Vec<_> = runs.iter().map(|run| run.max_attempts).collect();
    budgets.sort();
    budgets
}

#[test]
fn scheduled_runs_use_the_registered_retry_budget() {
    let store = Store::new();
    let db = &store.db;
    register_schedules(db, &[schedule("custom", Some(5)), schedule("plain", None)]).unwrap();
    let now = now_ms() + 60_000;
    assert_eq!(tick_once(db, now).unwrap(), 2);
    assert_eq!(budgets(db, "custom"), vec![5]);
    assert_eq!(budgets(db, "plain"), vec![3], "the server default");

    // A new release re-registers its schedules with the current budget.
    register_schedules(db, &[schedule("custom", Some(1)), schedule("plain", None)]).unwrap();
    assert_eq!(tick_once(db, now + 60_000).unwrap(), 2);
    assert_eq!(budgets(db, "custom"), vec![1, 5]);
    assert_eq!(budgets(db, "plain"), vec![3, 3]);
}

#[test]
fn retired_workers_and_recovered_servers_cannot_replace_the_active_schedule_set() {
    let store = HostedFixture::start();
    verify_schedule_recovery(|| store.open("app"));
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires nats-server in PATH"]
fn jetstream_schedule_recovery_fences_retired_workers() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = tako_broker::testing::Cluster::new(root.path(), 10, 1);
    cluster.start();
    let bus = cluster.connect(0);
    let config = WorkflowStoreConfig::broker(bus, "scheduler/prod", true);
    verify_schedule_recovery(|| RunsDb::open(config.clone()).unwrap());
}

fn verify_schedule_recovery(open: impl Fn() -> RunsDb) {
    use crate::manager::ScheduleActivation::{Deploy, Recover};
    let mut db = open();
    db.prepare_schedule_registration(Some("v1".into()), Deploy)
        .unwrap();
    let register = |db: &RunsDb, build: &str, name: &str| {
        db.register_worker_schedules(Some(build), &[schedule(name, None)])
            .unwrap();
    };
    let names = || {
        db.list_schedules()
            .unwrap()
            .into_iter()
            .map(|row| row.name)
            .collect::<Vec<_>>()
    };
    register(&db, "retired", "retired");
    assert!(db.needs_schedule_registration());
    assert!(names().is_empty());
    let invalid = ScheduleSpec {
        name: "bad".into(),
        cron: "invalid".into(),
        max_attempts: None,
    };
    assert!(
        db.register_worker_schedules(Some("v1"), &[invalid])
            .is_err()
    );
    assert!(db.needs_schedule_registration());
    register(&db, "v1", "original");
    assert_eq!(names(), ["original"]);
    assert!(!db.needs_schedule_registration());

    let mut next = open();
    let original = db.schedule_revision();
    next.prepare_schedule_registration(Some("v2".into()), Deploy)
        .unwrap();
    let next_revision = next.schedule_revision();
    assert!(next_revision > original);

    // Crash after the local release committed, before the worker registered.
    drop(next);
    let mut recovered = open();
    recovered
        .prepare_schedule_registration(Some("v2".into()), Recover(next_revision))
        .unwrap();
    register(&recovered, "v2", "replacement");
    assert_eq!(names(), ["replacement"]);

    for old_revision in [original, None] {
        let mut stale = open();
        stale
            .prepare_schedule_registration(Some("v1".into()), Recover(old_revision))
            .unwrap();
        register(&stale, "v1", "obsolete");
        assert_eq!(names(), ["replacement"]);
    }
    register(&db, "v1", "obsolete");
    assert_eq!(names(), ["replacement"]);

    // A deliberate rollback gets a fresh revision and can remove every cron.
    let mut rollback = open();
    rollback
        .prepare_schedule_registration(Some("v1".into()), Deploy)
        .unwrap();
    rollback.register_worker_schedules(Some("v1"), &[]).unwrap();
    assert!(names().is_empty());
}
