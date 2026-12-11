# Benchmarks

The complete 27 October 2026 suite compares Tako, nginx, HAProxy, Envoy and Caddy,
plus Tako channel publish and workflow enqueue. All 135 cases are included:
three repetitions at seven HTTP and five feature concurrency levels.

- [Complete report and raw data](https://github.com/tako-sh/performance/tree/main/results/20261027-full-suite)
- [Current performance summary](https://github.com/tako-sh/performance/blob/main/RESULTS.md)
- [Testing and publication guide](commands/performance.md)

Tako source: `1093899fd6b09d6227e5b7b585ee8bfeb4b5c028`. The proxy, application,
load generator and sampler share two CPUs and an 8 GiB container limit on free
GitHub Actions runners. Backend descriptor limits are matched at 65,535; Tako's
production app default remains 4,096.

| Proxy   | 200 RPS at c5000 | 200 RPS at c20000 | Peak PSS at c20000, MiB |
| ------- | ---------------: | ----------------: | ----------------------: |
| nginx   |            8,467 |             5,989 |                     496 |
| HAProxy |            8,406 |             4,764 |                   1,048 |
| Envoy   |            6,682 |             3,621 |                   1,043 |
| Tako    |            5,850 |             2,877 |                   1,343 |
| Caddy   |            3,240 |             1,359 |                   1,373 |

Values are means of three per-run measurements. Tako beats Caddy in successful
throughput at every tested level; nginx, HAProxy and Envoy are faster than Tako.
Tako and HAProxy have no HTTP/client errors across their HTTP cases. Other
proxies have errors in some cases; see the full report before comparing capacity.
Tako's remaining memory usage is substantial and is not considered solved.

At c8000, channel publish averages 2,334 successful HTTP requests/s and workflow
enqueue 2,165. Channel runs are clean; one workflow repetition returned 483 HTTP
502s. Enqueue throughput measures HTTP acceptance, not workflow completion.

Two nginx c15000 runs have fewer resource samples than planned; one Tako c15000
load-generator CPU aggregate is unavailable because its process counter reset
at exit. Raw data and quality flags are retained. No failed repetitions are
removed. This hardware/setup differs from the historical VM, so changes in
absolute throughput do not establish a code regression.

The earlier controlled buffer-lifetime validation remains separate evidence for
keeping the merged memory fix. Local unaccepted allocator/TLS/body prototypes
are not used in this full-suite dataset.

## Hosted database protocol

A local spot check from the hosted database work, not part of the suite above:
a release build of the database host on one machine, loopback HTTP, a
1,000-row table, 2,000 measured requests after 200 warm-up requests, each
timed from the client. In process is `bun:sqlite` on a WAL file with
`synchronous = FULL`, the host's setting.

| Operation                   | `@libsql/client` p50 / p99 | `@tursodatabase/serverless` p50 / p99 | In process p50 |
| --------------------------- | -------------------------: | ------------------------------------: | -------------: |
| Point select by primary key |            112 µs / 282 µs |                     119 µs / 1,016 µs |           1 µs |
| Select 100 rows             |               246 µs (p50) |                                     — |          11 µs |
| Insert one row              |               352 µs (p50) |                                     — |         132 µs |

In this measurement the protocol added roughly 100–250 µs per request on
loopback. Apps that issue many small queries per request can use batches or
transactions. Run the hosted protocol measurements on the current engine with:

```bash
cargo build --release -p tako-db --example serve
bun e2e/cli/helpers/database-bench.ts target/release/examples/serve
```

## Native executable release checks

Measured on Debian 13 x86-64 with Bun 1.4.4 using
`bun build --compile --target=bun-linux-x64-baseline --no-compile-autoload-dotenv --no-compile-autoload-bunfig`.
The dependency and compiler download caches were populated before the timed
runs. Readiness measures local process start to fd 4. The compressed archives
contain the executable and declared files from each fixture.

| Fixture        | Compressed archive |                   First standalone compile | Repeat standalone compile | Readiness |
| -------------- | -----------------: | -----------------------------------------: | ------------------------: | --------: |
| Bun            |   50,579,712 bytes | 1.32 s including locked dependency install |                    3.62 s |   0.062 s |
| TanStack Start |   50,966,309 bytes |                                     1.89 s |                    1.39 s |   0.338 s |

TanStack Start's framework build took 13.93 s on the first run and 13.95 s
on the repeat. Its clean-directory process served SSR with references to
the packaged client assets. The Bun fixture also passed the HTTP, health,
hook, and declared-file checks under QEMU ARM64 with an ARM64 glibc 2.41
sysroot. These local measurements leave network upload timing and production
rollout timing unmeasured.

| Fixture        | Verification completed                                                                                                                                                                                                                                                       |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bun            | The CLI-built x86-64 archive passed the server's manifest validation for HTTP, a named worker, and the hook. A standalone run exercised HTTP, authenticated health, a network handler, worker completion, the hook, and declared files. The ARM64 executable ran under QEMU. |
| TanStack Start | The built server entry ran as an x86-64 standalone executable with client assets in a clean directory.                                                                                                                                                                       |
| Go             | CLI-built archives for Linux x86-64 and ARM64 passed executable validation. The x86-64 binary ran locally, and the server rejected the ARM64 manifest on the x86-64 host.                                                                                                    |
| Next.js        | The built fixture and Node 24 SDK entrypoint served dynamic SSR, a compiled asset, a public file, and authenticated health locally.                                                                                                                                          |

The full Linux rollout suite requires a host kernel with WireGuard. In the
verification environment, `ip link add ... type wireguard` in a privileged
container returned `Operation not supported`. Clean-host enrollment, the full
rollout and rollback tests, and container and Compose deployments remain
unverified end to end.
