# Runtime storage histories

Run the built-in seed corpus, or reproduce one workload:

```sh
mise run test:histories
mise run test:histories 42
```

The deterministic channel and workflow history tests use an in-process database
(`tako_db::testing::TestServer`). Run `mise run test:broker` on Linux for the
network path. It uses real NATS subprocesses on private loopback addresses
and tests promotion, quorum loss, restart, KV backups and workflow recovery.
It checks immediate reads through a follower, exhausts the KV reservation,
kills the workflow leader just after a checkpoint and stops all brokers
after a buffered signal. These are process crashes. The kernel and storage
device keep running. The suite also replays the same seeded workflow
histories and schedule revisions against JetStream. A sender on a follower
races a waiter on the leader through 40 synchronized rounds.

Run `mise run test:broker --bench` separately on an idle Linux host with
the Rust target directory on disk. The release benchmark compares the
JetStream default with Tako’s `sync_interval: always` on one and three
encrypted replicas. Four trials alternate the order of the two settings.
Each trial warms up with 25 operations and measures 200 serial 1 KiB KV
writes and 200 full workflows (enqueue, claim, save one step, complete).
The workload uses loopback, one client at a time and one physical host.
Use the results to compare settings on that host. Cross-host latency and
saturated throughput require separate measurements.

A release build with NATS Server 2.15.4 on one 4-vCPU Linux host with
16 GiB RAM and a disk-backed container filesystem produced these results.
Each row aggregates 800 operations. Workflow time excludes application code.

| Replicas | Operation | Default p50 / p95 (ms) | Always p50 / p95 (ms) | Default / always ops per second |
| --- | --- | --- | --- | --- |
| 1 | KV write | 0.115 / 0.354 | 0.426 / 0.787 | 5,220 / 2,069 |
| 1 | Workflow | 1.534 / 2.190 | 3.230 / 6.020 | 610 / 254 |
| 3 | KV write | 0.428 / 0.817 | 1.122 / 1.987 | 1,997 / 805 |
| 3 | Workflow | 3.122 / 4.655 | 6.055 / 10.687 | 307 / 147 |

Tako uses `always` because a checkpoint can gate an irreversible action.
The default two-minute sync interval leaves acknowledged writes vulnerable
to simultaneous power loss. Actual durability depends on the filesystem
and storage device honoring sync requests. Process kills cannot verify that.

Channel tests record invocation and completion order for concurrent appends and
paginated reads. A bounded checker searches for a sequential explanation that
respects real-time ordering. Negative checker tests reject reads that miss an
acknowledged append. Seeds reproduce workloads, not operating-system schedules;
failures include the complete observed history. Channel tests also reopen stores
while publishers are active.

Workflow tests drive duplicate enqueues, retries, lease expiry, stale-owner
writes, event signals/timeouts, and store reopenings. Every seed runs twice and
must produce the same logical trace. Timestamps and generated identifiers are
excluded from that trace. Lease expiry is injected into persisted test state so
these scenarios do not depend on sleeping until a deadline. Reclaim tests take a
run back within the same worker process and reject every mutation from the
previous claim. Leases follow the database server's clock, which tests check
with skewed server clocks. Concurrency tests run several stores against one
database: a claim takes exactly one due run, concurrent reclaimers and signals
consume state once, and apps sharing a database never see each other's runs.

These are focused storage tests. They do not simulate the private network, the
full async runtime, or external workflow side effects, and they do not prove
liveness.

## Local measurements

```sh
cargo run -p tako-channels --example notification_bench
cargo run -p tako-workflows --example limebase_commit_bench
```

The Rust examples measure store operations against an in-process database host,
including its commits and local HTTP round trips. Channel measurements include
append, notification, and replay. They exclude TLS, the private network, and
browser delivery. Workflow measurements cover enqueue, claim, one checkpoint, and
completion.

Both commands use temporary local databases and print JSON. Results depend on
the filesystem, device, build profile, and host load. Compare revisions on the
same machine.
