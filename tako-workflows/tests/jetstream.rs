//! Real encrypted file stores, one client connection per chosen broker. No
//! simulated persistence, simulated time or automatic retries of user commands.
#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tako_broker::{Bus, stream::Stream, testing::Cluster};
use tako_core::{EnqueueOpts, SignalRunStatus};
use tako_workflows::{RunsDb, WorkflowStoreConfig, enqueue::RunsDbError};

fn ready(stream: &Stream) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Err(e) = stream.ensure() {
        assert!(Instant::now() < deadline, "create stream: {e}");
        std::thread::sleep(Duration::from_millis(150));
    }
}

const APP: &str = "orders/production";

fn open(bus: &Bus) -> RunsDb {
    RunsDb::open(WorkflowStoreConfig::broker(bus.clone(), APP, false)).unwrap()
}

#[test]
#[ignore = "requires nats-server in PATH"]
fn acknowledged_steps_and_signals_survive_leader_and_cluster_crashes() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 6, 3);
    cluster.start();
    let bus = cluster.connect(0);
    let stream = bus.workflows(APP);
    ready(&stream);
    let leader = cluster.leader(&bus, &stream, 3);
    let db = open(&bus);
    let name = ["charge".to_string()];
    let id = db
        .enqueue(&name[0], &json!({"amount":12}), &EnqueueOpts::default())
        .unwrap()
        .id;
    let first = db.claim("old", &name, 2000).unwrap().unwrap();
    let receipt = json!({"id":"paid-1"});
    db.save_step(&id, &first.worker_id, "payment", &receipt)
        .unwrap();
    cluster.kill(leader);
    drop(db);

    // A different server replays the journal after losing the stream leader.
    let next = cluster.connect((leader + 1) % 3);
    cluster.leader(&next, &stream, 2);
    let db = open(&next);
    let stale = open(&next);
    // The sweeper has not run yet. An expired worker must not renew its
    // own claim or write a checkpoint during this window.
    std::thread::sleep(Duration::from_millis(2100));
    assert!(matches!(
        stale.heartbeat(&id, "old", 60_000),
        Err(RunsDbError::StaleWorker)
    ));
    assert!(matches!(
        stale.save_step(&id, "old", "refund", &Value::Null),
        Err(RunsDbError::StaleWorker)
    ));
    // An expired attempt cannot consume from the inbox between sweeps.
    assert_eq!(
        db.signal_run(&id, "confirmed", &json!("first")).unwrap(),
        SignalRunStatus::Buffered
    );
    assert!(matches!(
        stale.wait_for_event(&id, "old", "stolen", "confirmed", None),
        Err(RunsDbError::StaleWorker)
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while db.reclaim_expired().unwrap() == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let second = db.claim("new", &name, 60_000).unwrap().unwrap();
    assert_eq!(second.step_state["payment"], receipt);
    assert_eq!(
        db.save_step(&id, "new", "payment", &json!("duplicate"))
            .unwrap(),
        receipt
    );
    assert!(matches!(
        stale.save_step(&id, "old", "refund", &Value::Null),
        Err(RunsDbError::StaleWorker)
    ));
    assert!(matches!(
        stale.complete(&id, "old", &Value::Null),
        Err(RunsDbError::StaleWorker)
    ));
    assert!(matches!(
        stale.heartbeat(&id, "old", 60_000),
        Err(RunsDbError::StaleWorker)
    ));

    // The signal is acknowledged before the wait exists. Immediately kill
    // both remaining processes, then rebuild the index on a clean client.
    assert_eq!(
        db.signal_run(&id, "approved", &json!("yes")).unwrap(),
        SignalRunStatus::Buffered
    );
    cluster.kill((leader + 1) % 3);
    cluster.kill((leader + 2) % 3);
    drop((stale, db, bus, next));
    cluster.start();
    let recovered = cluster.connect(leader);
    cluster.leader(&recovered, &stream, 3);
    let db = open(&recovered);
    assert_eq!(
        db.signal_run(&id, "approved", &json!("other")).unwrap(),
        SignalRunStatus::Duplicate
    );
    assert!(
        db.wait_for_event(&id, "new", "decision", "approved", None)
            .unwrap()
    );
    let run = db.claim("finish", &name, 60_000).unwrap().unwrap();
    assert_eq!(run.step_state["payment"], receipt);
    assert_eq!(run.step_state["decision"], "yes");
    assert!(run.step_state.get("refund").is_none());
    assert!(run.step_state.get("stolen").is_none());
    assert!(
        db.wait_for_event(&id, "finish", "confirmation", "confirmed", None)
            .unwrap()
    );
    let final_run = db.claim("final", &name, 60_000).unwrap().unwrap();
    assert_eq!(final_run.step_state["confirmation"], "first");
    db.complete(&id, "final", &json!("ok")).unwrap();
    let db = open(&recovered);
    assert!(db.claim("extra", &name, 60_000).unwrap().is_none());
    assert_eq!(db.result(&name[0], &id).unwrap().unwrap().result, "ok");
}

#[test]
#[ignore = "requires nats-server in PATH"]
fn kv_read_after_write_via_follower_and_after_failover() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 7, 3);
    cluster.start();
    let bus = cluster.connect(0);
    let kv = bus.namespace("profiles");
    ready(&kv);
    let leader = cluster.leader(&bus, &kv, 3);
    let cfg = &bus.inspect(kv.name()).unwrap()["config"];
    assert_eq!(cfg["num_replicas"], 3);
    assert_eq!(cfg["discard"], "new");
    assert_ne!(cfg["allow_direct"], true);

    let writer = cluster.connect(leader).namespace("profiles");
    let reader = cluster.connect((leader + 1) % 3);
    let follower = reader.namespace("profiles");
    for i in 1..=128u8 {
        let seq = writer.append("name", vec![i], None, None).unwrap();
        let got = follower.last("name").unwrap().unwrap();
        assert_eq!((got.seq, got.bytes), (seq, vec![i]));
    }
    cluster.kill(leader);
    cluster.leader(&reader, &kv, 2);
    assert_eq!(follower.last("name").unwrap().unwrap().bytes, [128]);
    follower.append("name", vec![129], None, None).unwrap();
    cluster.start();
    let returned = cluster.connect(leader);
    cluster.leader(&returned, &kv, 3);
    assert_eq!(
        returned
            .namespace("profiles")
            .last("name")
            .unwrap()
            .unwrap()
            .bytes,
        [129]
    );
}

/// Serial latency and throughput, including the actual workflow SQL index,
/// checkpoint encoding and expected-sequence publish. Run separately from CI.
#[test]
#[ignore = "performance experiment, run with mise run test:broker --bench"]
fn sync_interval() {
    const WARMUP: usize = 25;
    const COUNT: usize = 200;
    fn measure(samples: &mut Vec<Duration>, mut operation: impl FnMut()) {
        for _ in 0..WARMUP {
            operation();
        }
        for _ in 0..COUNT {
            let start = Instant::now();
            operation();
            samples.push(start.elapsed());
        }
    }
    for replicas in [1, 3] {
        let mut samples = [const { Vec::new() }; 4];
        // Alternate the order and use a clean, encrypted store for each
        // trial. A workspace directory avoids accidentally testing /tmp RAM.
        for round in 0..4 {
            for always in [round % 2 == 0, round % 2 != 0] {
                let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
                let mut cluster = Cluster::new(root.path(), 8, replicas);
                if !always {
                    cluster = cluster.with_default_sync();
                }
                cluster.start();
                let bus = cluster.connect(0);
                let kv = bus.namespace("bench");
                let workflow = bus.workflows(APP);
                ready(&kv);
                ready(&workflow);
                let writer = cluster.connect(cluster.leader(&bus, &kv, replicas.into()));
                let kv = writer.namespace("bench");
                let worker = cluster.connect(cluster.leader(&bus, &workflow, replicas.into()));
                let db = open(&worker);
                let index = usize::from(always) * 2;
                let bytes = vec![42; 1024];
                measure(&mut samples[index], || {
                    kv.append("counter", bytes.clone(), None, None).unwrap();
                });
                let names = ["charge".to_string()];
                let payload = json!({"amount":12, "currency":"EUR"});
                let receipt = json!({"payment":"paid", "id":"receipt-1"});
                measure(&mut samples[index + 1], || {
                    let run = db
                        .enqueue(&names[0], &payload, &EnqueueOpts::default())
                        .unwrap();
                    let claim = db.claim("worker", &names, 60_000).unwrap().unwrap();
                    assert_eq!(claim.id, run.id);
                    db.save_step(&run.id, "worker", "payment", &receipt)
                        .unwrap();
                    db.complete(&run.id, "worker", &Value::Null).unwrap();
                });
                eprintln!("completed replicas={replicas} round={round} always={always}");
            }
        }
        for (index, mut values) in samples.into_iter().enumerate() {
            values.sort_unstable();
            let percentile = |p: usize| values[(values.len() * p).div_ceil(100) - 1].as_micros();
            let rate = values.len() as f64 / values.iter().sum::<Duration>().as_secs_f64();
            let mode = if index >= 2 { "always" } else { "default" };
            let workload = if index % 2 == 0 { "kv" } else { "workflow" };
            println!(
                "sample replicas={replicas} mode={mode} workload={workload} n={} p50_us={} p95_us={} p99_us={} per_second={rate:.1}",
                values.len(),
                percentile(50usize),
                percentile(95),
                percentile(99)
            );
        }
    }
}

#[test]
#[ignore = "requires nats-server in PATH"]
fn full_account_still_allows_retention_and_resume() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 49, 1).with_full_workflow_account();
    cluster.start();
    let bus = cluster.connect(0);
    let stream = bus.workflows(APP);
    ready(&stream);
    let db = open(&bus);
    let mut completed = 0;
    // Unique payloads force real storage pressure despite compression.
    for _ in 0..256 {
        let payload = Value::String(nanoid::nanoid!(32_000));
        match db.enqueue("example", &payload, &EnqueueOpts::default()) {
            Ok(run) => {
                db.cancel_run(&run.id).unwrap();
                completed += 1;
            }
            Err(RunsDbError::Hosted(tako_db::client::ClientError::Unavailable(_))) => break,
            Err(error) => panic!("unexpected enqueue failure: {error}"),
        }
    }
    assert!((1..256).contains(&completed));
    let last = stream.bounds().unwrap().1;
    let payload = Value::String(nanoid::nanoid!(48_000));
    assert!(
        db.enqueue("example", &payload, &EnqueueOpts::default())
            .is_err()
    );
    assert_eq!(stream.bounds().unwrap().1, last);
    drop(db);
    let db = open(&bus);
    assert_eq!(db.prune_finished_before(i64::MAX, 256).unwrap(), completed);
    let run = db
        .enqueue("example", &payload, &EnqueueOpts::default())
        .unwrap();
    assert!(
        stream.bounds().unwrap().0 > 1,
        "rollup must remove old history"
    );
    let fresh = open(&bus);
    let next = fresh
        .claim("worker", &["example".to_owned()], 60_000)
        .unwrap()
        .unwrap();
    assert_eq!(next.id, run.id);
}

#[test]
#[ignore = "requires nats-server in PATH"]
fn multipart_checkpoint_has_a_single_fenced_commit() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 29, 3);
    cluster.start();
    let bus = cluster.connect(0);
    let stream = bus.workflows("chunks");
    ready(&stream);
    let leader = cluster.leader(&bus, &stream, 3);
    let data = || vec![vec![1; 4 << 20], vec![2; 4 << 20], vec![3; 512]];
    assert!(stream.reserve_checkpoint(&vec![vec![1]; 1001]).is_err());
    assert_eq!(stream.bounds().unwrap().1, 0, "preflight must not publish");
    stream.reserve_checkpoint(&data()).unwrap();
    stream.append("commit", vec![0], Some(0), None).unwrap();
    assert_eq!(stream.checkpoint(1, data(), true).unwrap(), 4);
    let err = stream
        .checkpoint(0, vec![vec![1], vec![2]], true)
        .unwrap_err();
    assert!(tako_broker::stream::conflict(&err), "{err}");
    assert_eq!(stream.bounds().unwrap(), (2, 4));
    cluster.kill(leader);
    let live = cluster.connect((leader + 1) % 3);
    let stream = live.workflows("chunks");
    cluster.leader(&live, &stream, 2);
    for (i, bytes) in data().into_iter().enumerate() {
        let record = stream.next(i as u64 + 2).unwrap().unwrap();
        assert!(record.bytes == bytes);
    }
}
