# Benchmarks

[Jump to the rootless OCI runtime study](#tako-runtime-measurements-and-migration-decision)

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

## Release image builds and transfer

Keep the 512 MiB release limit. The largest sample here was a two-image Compose
release with a shared 192 MiB asset. The first upload needed 196 MiB on the
wire and 391 MiB after reconstruction. The server reserves twice the reconstructed
size for staging and a potential store miss, with up to four concurrent uploads.
At the current limit that can already require 4 GiB of free space.

### Reproduce

Use a disposable native Linux builder with Docker API 1.48 or newer, Buildx
and the Compose plugin. Allow room for three toolchains. For a cold run,
start each language with an empty BuildKit cache on the same builder.
Keep the cache throughout that language's three builds.

```sh
docker version
docker buildx inspect --bootstrap
docker compose version
TAKO_BENCH_CASES=go cargo test --locked -p tako-cli --bin tako benchmark_release_images -- --ignored --nocapture
```

Repeat with `bun`, `rust`, `large` and `compose`. Omit `TAKO_BENCH_CASES` to
run all five with a shared builder cache. Each case starts with an empty
server inventory. Rebuilds use the preceding release's inventory. The last
build changes one string in the entrypoint. The Go fixture imports `net/http`,
Bun compiles a locked dependency and Rust builds a small Cargo binary.
The large Go case adds 192 MiB of random bytes to model compressed assets.
Compose copies that much data into a common layer in two distinct images.
The bytes stay fixed across all three phases of each case.

Run the same command with `TAKO_BENCH_CASES=bun-program` for a compiled Bun
1.5.0 app with a dependency-free TypeScript entrypoint. Both stages use the
same official `oven/bun` image. The edit phase checks that the upload is
smaller than the cached runtime layer.

### Measurements

Linux amd64, four CPUs, Docker 28.4.0 with the VFS image store, Buildx 0.31.0,
BuildKit 0.35.2 with OverlayFS and Compose 2.40.3. Each `release-bench` line
gives the case, phase, elapsed milliseconds and the three byte counts below.
Timing covers staging, build, export, compression and release preparation.
Archive bytes sum the compressed image tars. Reconstructed bytes include the
control header. Sent bytes count the exact upload body streamed to a local
sink, excluding HTTP overhead. No deployment server is involved.

| Case     | Phase     | Build + package (s) | Archives (bytes) | Reconstructed (bytes) | Sent (bytes) |
| -------- | --------- | ------------------: | ---------------: | --------------------: | -----------: |
| Go       | first     |               63.61 |       27,195,904 |            27,196,709 |   27,196,709 |
| Go       | unchanged |               18.51 |       27,195,904 |            27,197,386 |       11,351 |
| Go       | edit      |               21.53 |       27,195,904 |            27,197,270 |    3,158,737 |
| Bun      | first     |               69.97 |       74,156,032 |            74,156,906 |   74,156,906 |
| Bun      | unchanged |               30.67 |       74,156,032 |            74,157,584 |       11,348 |
| Bun      | edit      |               37.02 |       74,156,032 |            74,157,467 |   50,118,929 |
| Rust     | first     |               61.40 |       24,244,736 |            24,245,541 |   24,245,541 |
| Rust     | unchanged |               16.92 |       24,244,736 |            24,246,217 |       11,402 |
| Rust     | edit      |               17.68 |       24,244,736 |            24,246,102 |      207,566 |
| Large Go | first     |               63.41 |      228,528,128 |           228,528,934 |  228,528,934 |
| Large Go | unchanged |               84.62 |      228,528,128 |           228,529,618 |       11,361 |
| Large Go | edit      |               59.48 |      228,528,128 |           228,529,501 |    3,158,746 |
| Compose  | first     |               45.35 |      410,198,016 |           410,199,225 |  205,107,108 |
| Compose  | unchanged |               35.08 |      410,198,016 |           410,199,679 |       15,239 |
| Compose  | edit      |               55.01 |      410,198,016 |           410,199,566 |       15,230 |

Go, Bun and Rust started with empty builder caches. The two stress cases used
an existing builder cache. The Bun install used the environment's proxy CA
through a BuildKit secret. Other checks shared the machine, so the elapsed
times from these single runs are estimates.

### Compiled Bun with the official runtime image

| Layout | Phase | Build + package (s) | Image archive (bytes) | Upload (bytes) |
| --- | --- | ---: | ---: | ---: |
| Bun 1.5.0 official image + AOT | first | 152.85 | 124,681,216 | 124,682,091 |
| Bun 1.5.0 official image + AOT | unchanged | 64.55 | 124,681,216 | 195,894 |
| Bun 1.5.0 official image + AOT | edit | 100.26 | 124,681,216 | 195,894 |
| Bun 1.4.5 embedded baseline | first | 99.61 | 74,149,376 | 74,150,250 |
| Bun 1.4.5 embedded baseline | unchanged | 37.41 | 74,149,376 | 50,112,275 |
| Bun 1.4.5 embedded baseline | edit | 56.72 | 74,149,376 | 50,112,275 |

The one-line edit sent 99.6% fewer bytes. The first upload grew from 74.2 MB to 124.7 MB. Both measurements used the same fixture on Linux amd64 with Docker 28.4.0, Buildx 0.31.0 and the native snapshotter in BuildKit 0.35.2. The runs were separate and other checks shared the machine. Wall times are single observations.

Run the official image case with `TAKO_BUILDER=docker TAKO_BENCH_CASES=bun-program cargo test --locked -p tako-cli --bin tako benchmark_release_images -- --ignored --nocapture`. For the historical baseline, use `bun-embedded` at [0b0f3b49](https://github.com/tako-sh/tako/commit/0b0f3b49e725d4f8667b04856889e4584e176263).

### Changes measured

BuildKit reused Go's module download and Bun's locked install on source edits.
Cargo ran again on the Rust edit. Bun's compiled binary still accounted for
about 48 MiB of new data. The unchanged rebuilds sent less than 16 KiB each,
even though exporting and compressing the full local images took seconds.

- **Go compilation.** On three matched edits the `go build` step took 34.0,
  26.6 and 27.8 seconds without a compiler cache mount. With a warm mount
  it took 0.9, 0.7 and 1.0 seconds. This isolates compiler work. Export and
  compression still run on every build. To compare, use the same generated Go
  context, change the printed string between pairs and build each edit with
  and without `--mount=type=cache,target=/root/.cache/go-build`. Read the
  step duration from `docker buildx build --progress=plain --target build --output type=cacheonly -f Tako.generated.Dockerfile .`.
- **Public assets.** Copying public files after the executable caused a
  source edit to invalidate the unchanged 192 MiB layer. Moving the public
  copy earlier cut the edit upload from 204,490,974 to 3,158,746 bytes.
  The compressed archive remained 228,528,128 bytes. BuildKit still exports
  the complete image locally.
- **Runtime checks.** For each generated language, load the edited image
  with Buildx and run it with networking disabled. The three programs printed
  `edited`, `/tako-public/marker` contained `runtime asset`, the file at
  `$SSL_CERT_FILE` contained PEM certificates, and `ldd` reported no missing
  libraries.

## Hosted database protocol

Measure loopback HTTP latency against the Limebase host using
`@libsql/client` and `@tursodatabase/serverless`. Each operation runs
200 warm-up requests followed by 2,000 timed requests. The client
reports p50 and p99 in microseconds.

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

## Tako runtime measurements and migration decision

**The [Tako OCI service](RUNTIME.md) defaults to [tako-run](tako-run/README.md).** The first
comparison below uses the installed service. The controlled launcher and
density experiments isolate individual costs and exclude parts of the
deployed path. Measure deployed applications separately before making
latency or capacity commitments.

The [reproduction guide](benchmarks/runtime/README.md) describes the harness. [Raw measurements](benchmarks/runtime/results/) include failures and limitations where relevant. See the separate [storage analysis](RUNTIME_STORAGE.md) and [networking analysis](RUNTIME_NETWORKING.md).

### Installed tako-run and scale to zero

The [release run](https://github.com/tako-sh/tako/actions/runs/49539397692/job/152524227472)
at `11371249` used the [tako-run runtime](tako-run/README.md), a release
supervisor, the distribution's crun 1.21 and the same unmodified Go SDK
application. The GitHub runner was Ubuntu 26.04 x86-64, Linux 7.0.0-1018-aws.
The [raw data](benchmarks/runtime/results/installed-sdk-release.jsonl.gz)
contains 1,000 starts per backend after 40 warmups each, split across five
balanced rounds. The benchmark checks adoption during warmup and removes
every task before the next create. Images are already imported. Each latency
cell gives **p50 / p95 / p99 in milliseconds** by nearest rank.

| Clock                            |                crun 1.21 |                 tako-run | p50 speedup |
| -------------------------------- | -----------------------: | -----------------------: | ----------: |
| Prepare, including port lookup   | 18.997 / 26.059 / 27.927 | 18.435 / 25.410 / 27.401 |       1.03× |
| Start RPC                        | 13.613 / 20.781 / 22.907 |    1.443 / 1.567 / 1.700 |       9.43× |
| Start to authenticated readiness | 15.422 / 22.611 / 24.738 |    3.132 / 3.411 / 3.594 |       4.92× |
| Start to first HTTP              | 15.549 / 22.750 / 24.866 |    3.300 / 3.567 / 3.791 |       4.71× |
| Wake to authenticated readiness  | 34.810 / 44.189 / 48.184 | 21.610 / 28.643 / 30.548 |       1.61× |
| Wake to first HTTP               | 34.953 / 44.368 / 48.314 | 21.789 / 28.790 / 30.720 |       1.60× |
| Stop and remove                  | 43.851 / 53.896 / 58.033 | 41.171 / 52.048 / 56.129 |       1.07× |

The 3× target holds through application readiness when the task is
prepared. A full wake begins at create, includes a fresh network and
overlay, checks the authenticated status and verifies the page body through
the published TCP port. It excludes the front proxy, TLS and external
routing. The median gain from zero was 1.60×. All five rounds improved.

The [network journal interval](benchmarks/runtime/launcher/README.md#workflow-coverage)
was 16.755 / 23.807 / 25.446 ms for tako-run and 17.262 / 24.233 / 26.247 ms
for crun. The median of the per-sample network share of wake-to-HTTP was
77% with tako-run. At 11.651 ms, the 3× full-wake budget is already shorter
than the typical network setup interval. Optimizing launch alone cannot
close that gap.

An [earlier 128-sample run](benchmarks/runtime/launcher/README.md#initial-installed-run)
had worse wake-to-HTTP p99 with tako-run. The release run used a different
VM, supervisor build and network journal write path. Keep both observations
when evaluating tail risk. The results cannot isolate the effect of any one
of those changes.

Recompute the installed tables from the checkout root with
`bun benchmarks/runtime/report.ts benchmarks/runtime/results/installed-sdk-*.jsonl.gz`.

### Installed proxy and burst baseline

At `7f499740`, the [AMD64](https://github.com/tako-sh/tako/actions/runs/49585570465/job/152688716232)
and [ARM64](https://github.com/tako-sh/tako/actions/runs/49585570465/job/152688715847)
Ubuntu 26.04 runners used the installed release service, crun 1.21 and the
Go SDK fixture. Both passed the same procfs checks, mixed-runtime adoption
after SIGKILL, rollback, and concurrent launches of 10 and 100 separate
tasks. A single host per architecture limits comparisons between CPUs.

Each entry gives **p50 / p95 / p99 / p99.9 in ms**, with 1,000 independent
samples per engine and clock. The last quantile is the second slowest
observation. Treat it as a diagnostic. Launch and SDK readiness start at the
start RPC, after task preparation. The proxy clock starts at a new loopback
HTTP request to Pingora with zero replicas and ends after reading the entire
page. It includes service creation, networking, authenticated health and
upstream routing. The proxy test uses the normal cold-start path with a
test event bridge and a local image. It excludes TLS and deployment.

| CPU   | Clock     |                              crun |                          tako-run | Median speedup |
| ----- | --------- | --------------------------------: | --------------------------------: | -------------: |
| AMD64 | Launch    | 11.803 / 14.531 / 15.545 / 16.636 |     1.959 / 2.134 / 2.317 / 2.627 |          6.03× |
| AMD64 | SDK ready | 14.313 / 17.083 / 18.082 / 19.297 |     4.544 / 4.857 / 5.192 / 5.666 |          3.15× |
| AMD64 | Proxy     | 35.965 / 40.862 / 43.313 / 54.303 | 26.188 / 29.588 / 31.057 / 33.813 |          1.37× |
| ARM64 | Launch    | 17.790 / 23.880 / 26.188 / 28.066 |     2.864 / 3.075 / 3.532 / 3.856 |          6.21× |
| ARM64 | SDK ready | 20.200 / 26.337 / 28.796 / 30.634 |     5.356 / 5.687 / 6.338 / 7.197 |          3.77× |
| ARM64 | Proxy     | 50.062 / 57.165 / 61.977 / 65.412 | 35.428 / 40.732 / 43.239 / 45.222 |          1.41× |

One additional 1,000-request burst per engine shared one cold start. The
tako-run p99 reached 1,343 ms on AMD64 and 1,538 ms on ARM64. The
corresponding crun p99 values were 1,356 and 1,525 ms. The published
listener could queue only 129 connections locally before TCP stalled.
These samples predate increasing the backlog to the existing 1,024 active
forwarding limit. The current benchmark repeats each burst ten times.

Recompute the baseline from the verified workflow artifacts in this checkout.

```bash
bun benchmarks/runtime/report.ts benchmarks/runtime/results/installed-sdk-7f499740-*.jsonl.gz
bun benchmarks/runtime/report.ts --proxy --bursts 1 benchmarks/runtime/results/installed-proxy-7f499740-*.jsonl.gz
```

### Controlled Rust launcher study

The [dedicated launcher study](benchmarks/runtime/launcher/README.md) based
on master at `d854a51f` measured new rootless tasks on a shared x86-64 Linux 6.18.64 host.
A single resident Rust launcher beat crun 1.31 by over 3× at median prepared
PID handoff. From task preparation through a successful response the median
speedups were 2.22× for Rust, 1.83× for Go and 1.53× for the **Go SDK app**
including authenticated HTTP readiness. These are warm-image cgroupfs
measurements without the production bridge, systemd scopes or proxy. The
[installed runtime](tako-run/README.md) uses a separate service plan. Its
end-to-end measurements include the published TCP port and task network.

Each latency cell is **p50 / p95 / p99 in milliseconds**, nearest rank,
1,000 starts per path and workload. The study includes raw samples, repeat
runs and separate controls for process reuse and seccomp compilation.

| Fixture | Clock         |                     crun |            Rust resident | p50 speedup |
| ------- | ------------- | -----------------------: | -----------------------: | ----------: |
| Rust    | Launch        |  6.466 / 11.317 / 14.700 |    1.833 / 4.909 / 8.530 |       3.53× |
| Rust    | Wake to ready |  9.099 / 14.939 / 20.110 |   3.724 / 7.181 / 11.212 |       2.44× |
| Rust    | Wake to HTTP  |  9.618 / 16.067 / 21.662 |   4.328 / 8.061 / 12.245 |       2.22× |
| Go      | Launch        |  6.723 / 10.994 / 15.125 |    2.031 / 5.108 / 7.923 |       3.31× |
| Go      | Wake to ready | 11.889 / 17.842 / 25.075 |  6.215 / 10.880 / 18.604 |       1.91× |
| Go      | Wake to HTTP  | 12.601 / 19.024 / 27.379 |  6.867 / 12.258 / 20.632 |       1.83× |
| Go SDK  | Launch        |  6.411 / 12.788 / 20.674 |    1.809 / 5.364 / 7.931 |       3.54× |
| Go SDK  | Wake to ready | 14.960 / 25.454 / 55.711 |  9.496 / 16.300 / 22.736 |       1.58× |
| Go SDK  | Wake to HTTP  | 15.510 / 26.786 / 68.336 | 10.119 / 16.970 / 23.131 |       1.53× |

### Warm filesystem, new process on each request

[Ubuntu runner, job 150665927143](https://github.com/tako-sh/tako/actions/runs/48984878154/job/150665927143) at a8d03dab. Linux 7.0.0-1020-azure x86-64, four virtual CPUs on a Xeon Platinum 8370C, 16,365,612 KiB RAM. Go 1.26.11, Rust 1.100.1, crun 1.31, Youki 0.8.0 and Podman 5.7.0. Both Podman creation paths explicitly selected the same pinned crun as the direct test. The distro default was crun 1.21. Each row has 32 starts per workload, nearest-rank percentiles in milliseconds. With 32 samples p99 is the maximum. The runner ran engines in blocks. Repeat on dedicated hardware before doing capacity planning.

| Launch to first successful HTTP response | Go p50 |    p95 |    p99 | Rust p50 |    p95 |    p99 |
| ---------------------------------------- | -----: | -----: | -----: | -------: | -----: | -----: |
| Native control                           |   3.89 |   3.94 |   3.94 |     1.63 |   1.69 |   1.71 |
| Direct crun run                          |  16.12 |  18.60 |  20.43 |    14.58 |  18.30 |  19.45 |
| crun create then start                   |  20.38 |  24.50 |  26.58 |    18.40 |  23.25 |  23.90 |
| Youki run                                |  37.73 |  39.51 | 113.38 |    36.39 |  37.31 |  42.31 |
| Youki create then start                  |  44.29 |  45.81 |  46.03 |    41.87 |  42.70 |  42.88 |
| Podman run without wait or log clients   |  61.22 |  76.11 | 240.74 |    59.43 |  66.17 |  66.23 |
| Podman CLI sequence with both observers  | 162.65 | 176.56 | 178.68 |   161.84 | 172.04 | 177.16 |

The incremental first-response time for direct crun over native was **12.24 / 14.66 ms** for Go and **12.95 / 16.61 ms** for Rust at p50 / p95. These are differences of quantiles, not paired samples. Both medians missed 10 ms and both p95 differences came in below 30 ms. The alternative time to the app's own readiness marker had p50 differences of 13.41 ms and 13.55 ms. The native process ran the identical executable without container isolation. The benchmark never installs a native deployment path.

In a separate Go experiment, an HTTP client hit the sleeping Rust supervisor over loopback. It verified the workload's Unix socket peer and proxied one request. From request to response was **16.11 / 21.04 / 21.56 ms**, warm HTTP 0.42 / 0.48 / 0.48 ms, stop and cleanup 4.19 / 4.84 / 4.91 ms. One deployment preparation took 9.65 ms, a subsequent supervisor adoption 17.35 ms. Eight simultaneous requests produced one launch. This was an earlier build before the fleet, inotify and direct Pingora socket changes. The full proxy experiment below runs on different hardware.

#### Where the time goes

- Go median application readiness from launch was 1.92 ms native, 15.33 ms direct crun and 125.53 ms for the historical CLI sequence. The gaps from the application marker to the successful response were 1.97, 0.66 and 37.59 ms. These gaps include scheduling, remaining launcher calls and HTTP, so they do not isolate readiness detection. The second direct crun request took 0.10 ms at p50.
- In the CLI sequence, median image check, create, start and inspect took 32.10, 40.17, 53.00 and 35.49 ms. This approximates the operations of one detached HTTP instance. It excludes real secret delivery, production TCP networking, private DNS and routing. The single-run control lacks equivalent lifecycle and log delivery. Neither is an end-to-end production measurement.
- Direct crun spent 0.17 ms writing configuration and 14.48 ms in run, including filesystem mounts, namespaces and systemd cgroup setup. Reaped child CPU time during launch was 3.46 ms. It excludes detached work, the application and other services. Separate create and start measured 13.86 and 2.80 ms. A pre-created task retains a process, namespaces, mounts and a cgroup while sleeping. No such resources were retained for the timed starts. Stop and cleanup took 5.82 ms separately from startup. Medians of individual phases need not add up.
- Containers used a 128 MiB memory cap, one CPU quota, 64 PIDs, read-only roots, isolated network namespaces, no capabilities, no new privileges, a workload-specific seccomp allowlist and a private Unix socket. The Podman controls use engine-managed image storage and ID maps. The prototype uses one mapped UID for the launch comparison. These differences limit attribution. Rootfs preparation, import and deletion were outside the comparison. Bridge setup and teardown timings are in the [separate network run](benchmarks/runtime/results/debian-tcg-network.txt).
- Single invocation won on both applications. No result shows that crossing the libcrun FFI boundary would eliminate the bulk of create time. The published library interface and distro library versions differ. Keep that failure domain outside Tako. The next profiling step is tracing systemd scope creation, namespace setup and mounts separately on a dedicated machine.

### Memory

The [Ubuntu density run](benchmarks/runtime/results/ubuntu-amd64-density.jsonl) started identical Go instances sequentially and waited a second before sampling. Each cell is one observation of total tracked proportional set size (PSS), in KiB. The first two controls include only the application processes. Engine paths include conmon and both CLI observers where present.

| Path                     |  1 app | 10 apps | 50 apps |
| ------------------------ | -----: | ------: | ------: |
| Native                   |  6,596 |  14,190 |  47,950 |
| Direct crun              |  6,608 |  14,218 |  47,998 |
| Youki                    |  6,592 |  14,194 |  47,994 |
| Single Podman invocation |  6,287 |  16,988 |  62,150 |
| Historical CLI sequence  | 54,296 | 221,647 | 968,143 |

At 50 apps, the 100 CLI observers alone accounted for 906,317 KiB. Direct crun has no resident per-app monitor. Host available-memory deltas were noisy and some processes were outside the measured harness cgroup. PSS excludes kernel allocations. Do not add PSS to cgroup charges or interpret the 48 KiB difference as the system cost of 50 containers.

#### Shared supervisor on a second Ubuntu runner

[Job 150680157259](https://github.com/tako-sh/tako/actions/runs/48989383048/job/150680157259) at 9f51662b used a Xeon 6975P-C, 4 vCPUs, 16,077,524 KiB RAM, Linux 7.0.0-1018-aws x86-64 and the same compiler and direct runtime versions. This series includes socket creation notifications and generation cgroup checks. The [supervisor](benchmarks/runtime/results/ubuntu-aws-supervisor.jsonl) handled cold HTTP in 15.16 / 23.22 / 26.10 ms across 32 samples, with warm HTTP at 0.25 / 0.36 / 0.39 ms. Supervisor adoption took 23.01 ms after a stop and 19.66 ms after SIGKILL, one trial each.

[Direct Go](benchmarks/runtime/results/ubuntu-aws-go.jsonl) measured 18.66 / 28.94 / 100.59 ms, compared with native at 1.43 / 1.82 / 3.62 ms. [Direct Rust](benchmarks/runtime/results/ubuntu-aws-rust.jsonl) measured 16.27 / 20.59 / 27.60 ms, compared with native at 1.36 / 1.41 / 1.52 ms. Both median differences again exceeded the target. The 100.59 ms Go maximum merits further sampling. Runner and measurement paths differ, so the supervisor result cannot establish a speedup over the underlying OCI command.

| [Fleet](benchmarks/runtime/results/ubuntu-aws-fleet.jsonl) | Supervisor PSS (KiB) | App PSS (KiB) | Total tracked PSS (KiB) | Remaining task cgroups |
| ---------------------------------------------------------: | -------------------: | ------------: | ----------------------: | ---------------------: |
|                                                          1 |                1,535 |         5,756 |                   7,291 |                      0 |
|                                                         10 |                1,499 |        13,324 |                  14,823 |                      0 |
|                                                         50 |                1,743 |        47,180 |                  48,923 |                      0 |

#### One supervisor on a 1 GiB VPS-sized guest

[Clean Debian 13 run](benchmarks/runtime/results/debian-clean-fleet.jsonl) on Linux 6.12.121+deb13-amd64, two emulated QEMU CPUs, 1 GiB RAM, no swap, systemd cgroups v2, crun 1.31. No Docker, Podman or conmon. A single Rust service handles all registered apps in each row. The 6,352,896-byte prepared root is shared. Each HTTP process has a separate generation, namespaces, socket and verified resource limits. One observation per size, all values in KiB except the last column.

| Apps | Sleeping supervisor PSS | Running supervisor PSS | App PSS | Total running PSS | Supervisor after stop | User slice growth (MiB) |
| ---: | ----------------------: | ---------------------: | ------: | ----------------: | --------------------: | ----------------------: |
|    1 |                   1,591 |                  1,659 |   9,672 |            11,331 |                 1,659 |                    4.74 |
|   10 |                   1,594 |                  1,650 |  42,876 |            44,526 |                 1,650 |                   41.60 |
|   50 |                   1,616 |                  1,688 | 175,716 |           177,404 |                 1,688 |                  190.50 |

The user slice delta is running minus sleeping memory.current, including service and page-cache activity. The 50 app cgroups charged 188,342,272 bytes. The idle supervisor stayed below the 20 MiB goal. Registering 49 additional sleeping apps changed supervisor PSS by 25 KiB across two separate runs. At stop, the harness verified all task pidfds readable, all task cgroups gone and no per-task OCI state or socket left. This supports a small idle footprint. A matched whole-system comparison on a dedicated host is still required for the 2 MiB incremental limit.

#### Cold filesystem

The [warm](benchmarks/runtime/results/debian-tcg-go-warm.jsonl) and [cold](benchmarks/runtime/results/debian-tcg-go-cold.jsonl) Go runs use the same QEMU guest configuration, with concurrent host compilation. For the cold series the controller synced the guest and discarded clean guest page, dentry and inode caches before each start. The host caches remained warm. This is separate from a reboot. Median first responses went from 49 to 746 ms native, 357 to 2,193 ms for crun and 787 to 3,131 ms for Youki. These are five warm and three cold samples under software emulation. They show cache sensitivity only. The VM baseline used Podman 5.4.2 with distro crun 1.21, direct crun 1.31 and Youki 0.8.0. The [Rust VM series](benchmarks/runtime/results/debian-tcg-rust-warm.jsonl) pins crun 1.31 for both paths.

### Compiled Bun with Debian layers

The clean Debian VM also ran the [minimal Bun server](benchmarks/runtime/results/debian-tcg-bun-minimal.jsonl) and [Hono app](benchmarks/runtime/results/debian-tcg-bun-framework.jsonl). Bun 1.4.5 compiled each entrypoint on the client. The packager added only the standalone executable and socket directory to the pinned Bookworm slim base. The Rust preparer verified the config, layer and diff IDs, mapped ownership, and removed file privilege bits in a private staging copy. The original distribution blobs stayed unchanged.

Each workload ran ten times under QEMU TCG with the CPU model changed to max for Bun's instruction set. Each trial used a fresh writable overlay, an isolated user scope capped at one CPU, 128 MiB and 64 tasks, and a fixture-specific seccomp profile. Both HTTP requests had to succeed and come from the tracked task. Median first response from the crun invocation took 408 ms minimal and 405 ms Hono. P95 was 1,004 and 2,952 ms, respectively. Median warm response took 6.50 and 8.12 ms. Median app PSS after the second response was 24,808 and 28,280 KiB. Scope creation, mounts and deletion are included only in the outer lifecycle field. These emulated timings cannot establish native startup overhead. See the [reproduction commands](benchmarks/runtime/LAYERS.md).

### Authenticated readiness

The [release-build comparison](benchmarks/runtime/results/sdk-loopback-release.csv) ran 50 alternating pairs on a Linux x86-64 host with a four-CPU quota. A synthetic loopback SDK listener answered HTTP 200 with a stale token until 8 ms after startup. Both loops had to reject the stale generation and verify the current token. Lag is the time from scheduled readiness to detection. This isolates the retry policy from OCI startup.

| Retry policy               | p50 lag (ms) |   p95 |    p99 | Attempts |
| -------------------------- | -----------: | ----: | -----: | -------: |
| Historical 100 ms interval |        93.80 | 97.92 | 117.42 |        2 |
| Adaptive HTTP probes       |         3.09 |  4.37 |   7.75 |      3–4 |

The production HTTP path probes immediately, backs off from 1 ms to 64 ms, and interrupts blocked probes on exit or retirement. This costs extra early probes. A fast app can still wait for a timer after a failed check. The direct runtime experiment separately uses an inotify hint, pidfd exit notification and peer identity checks. Reproduce the timing comparison with the ignored release test in the [guide](benchmarks/runtime/README.md).

### Integrated release proxy

The [integrated release run](benchmarks/runtime/results/debian-tcg-integrated.jsonl) exercised TakoProxy and Pingora on the clean Debian guest. The ignored server test registered one synthetic healthy backend slot for a single route. On each request the proxy requested activation over a mode-0600 Unix socket and contacted the app over a separate Unix socket. The supervisor never forwarded the HTTP payload. Across ten activations under software emulation, p50 / p95 first response was 468 / 1,115 ms, warm response 16 / 23 ms, and stop plus cleanup 236 / 865 ms. These timings cannot be compared with hardware runner latency.

Eight simultaneous requests produced one launch. PID 739 and kernel start tick 9768 survived separate proxy and supervisor restarts and a forced supervisor crash. One restart adoption took 529 ms and one crash adoption took 310 ms. Killing the app itself led to a new instance on the next request. A separate [guest reboot](benchmarks/runtime/results/debian-clean-reboot.jsonl) preserved the prepared generation, started the service at boot and launched a fresh application process on the next request. This checks recovery with persistent storage. It does not measure uninterrupted traffic during a full system reboot.

### Recovery and isolation

[Clean guest evidence](benchmarks/runtime/results/debian-clean-tests.txt) covers the standalone supervisor, three directly launched containers, two concurrent writable overlays and short-lived release jobs. The lab uses a dedicated unprivileged account with subordinate IDs, a lingering systemd user manager, crun, uidmap, nftables, Netavark and Aardvark DNS 1.14.0. Deployment preparation additionally uses bubblewrap 0.12.0 and umoci 0.6.0. Client and CI builds supply the binaries. The guest had no general-purpose container engine.

- Each running HTTP generation retains a pidfd and checks Unix peer credentials. The current build verifies the systemd cgroup name and executable inode after opening the descriptor. The control socket has mode 0600 inside a private directory. Apps only see their individual endpoint mounts. One mutex per generation coordinates overlapping wakeups. Socket creation wakes the readiness probe, with bounded retries and process-exit notification.
- A clean supervisor restart and an abrupt SIGKILL both preserved the workload PID and kernel start ticks. An app SIGKILL triggered replacement on demand. The recovered supervisor could observe death but Linux returned ECHILD for waitid on the adopted process. A pidfd cannot recover a non-child's exit status.
- For one-shot hooks the systemd user manager owns foreground crun. Before submission the runtime persists a unique claim. ExecStopPost publishes a result for that attempt. Killing the original observer still yielded exit codes 0 and 42 with one execution each. The test removed a receipt and confirmed the runtime refused to replay the job. Losing the receipt still requires intervention.
- The network probe demonstrated scoped service names, same-network HTTP, cross-network denial and teardown under distinct subordinate IDs. The [layer probe](benchmarks/runtime/LAYERS.md) checked digests, late whiteouts, opaque directories, mapped ownership, HTTP from an overlay and replica isolation. These are separate tests. See the [production integration tests](tako-compose/tests/runtime.rs) for the Compose orchestration path.

### Integrated production path

On a clean Debian 13 x86-64 guest with 1 GiB of RAM and two emulated CPUs, the installer-generated user services started a debug build of `tako-server` with crun 1.31, Netavark and Aardvark 1.14. Neither Docker nor Podman was installed. The client fixture staged a Go image and retained its Zstd layer. The server restored the release through the management socket and routed HTTPS to the app.

The following tests checked functionality under emulation. Each request established a new TLS connection with the route’s SNI and checked for HTTP 200 and the expected body. The caller waited 100 ms between requests. The proxy process changed in every row. Container ID, PID 1712, kernel start tick 59171 and application start time stayed constant.

| Proxy operation                        | Successful requests | Failed requests |
| -------------------------------------- | ------------------: | --------------: |
| Graceful reload                        |                  32 |               0 |
| Binary replacement and graceful reload |                  41 |               0 |
| Full service restart                   |                   7 |              78 |
| SIGKILL and recovery                   |                  12 |              78 |

A full restart closed the public listener. Killing the proxy also interrupted connections. The graceful handover path is required for continuous traffic. In a separate runtime restart and SIGKILL check, a directly published Go workload kept its ID, PID 1394, start time and port 34225. HTTP succeeded after each recovery. Those checks do not measure availability during the interruption.

After a full guest reboot, the server restored the release from local storage with a new task and PID 711. HTTPS returned the expected body once startup completed. Restarting the runtime and separately killing the network manager preserved this task, its PID and its kernel start time. HTTPS succeeded after each recovery. A transient hook returned the expected exit code 42. Two services on the same private network resolved a service alias and exchanged an HTTP request. An exec command wrote and read a named volume.

The [runner fixtures](benchmarks/runtime/workloads/README.md) cover other application types. Production latency distributions, whole-host memory including the shared networking services, physical ARM64 results and full distro parity still require separate measurements.

## Load balancer lookup

Run `cargo test --release -p tako-server --bin tako-server benchmark_get_backend -- --ignored --nocapture`
on an idle host. This measures one million lookups across eight healthy instances
in memory. It excludes proxy I/O and request handling.
