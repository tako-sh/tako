# Measuring Tako runtime startup

These controlled measurements informed the design of Tako's previous launcher. The installed runtime now uses [Roka](../../../RUNTIME.md).
They use a synthetic fixture plan and an isolated controller. The installed
runtime uses Tako's own service plans. Its default build excludes the
fixture commands. Use only the trusted fixtures on a disposable host.

## Results

The resident launcher exceeded **3× at median PID handoff** in all five
series. It missed **3× from zero to HTTP** in every series. The unmodified
Go SDK app improved from 15.510 to 10.119 ms at p50 and from 26.786 to
16.970 ms at p95, including an authenticated readiness check. Its 3×
median budget is 5.170 ms. The median time _after_ PID handoff alone was
6.042 ms, computed per sample. Optimizing only process creation is unlikely
to close that gap. Measure SDK initialization, readiness scheduling and
network provisioning separately on a production-like host next.

Each cell gives **p50 / p95 / p99 in milliseconds**, nearest rank. Speedup
divides the crun p50 by the resident p50 before rounding. Each series
includes 16 unmeasured warmups and 1,000 measured starts for each of four
paths. All 20,000 measured starts completed. No samples were trimmed.

| Fixture | Clock         |                     crun |            Rust resident | p50 speedup |
| ------- | ------------- | -----------------------: | -----------------------: | ----------: |
| Rust    | Launch        |  6.466 / 11.317 / 14.700 |    1.833 / 4.909 / 8.530 |       3.53× |
| Rust    | App ready     |  7.637 / 13.164 / 18.015 |    2.359 / 5.415 / 9.595 |       3.24× |
| Rust    | First HTTP    |  8.175 / 13.920 / 19.667 |   3.059 / 6.325 / 10.667 |       2.67× |
| Rust    | Wake to ready |  9.099 / 14.939 / 20.110 |   3.724 / 7.181 / 11.212 |       2.44× |
| Rust    | Wake to HTTP  |  9.618 / 16.067 / 21.662 |   4.328 / 8.061 / 12.245 |       2.22× |
| Rust    | Stop          |  5.608 / 23.954 / 29.161 |    1.385 / 4.705 / 7.314 |       4.05× |
| Go      | Launch        |  6.723 / 10.994 / 15.125 |    2.031 / 5.108 / 7.923 |       3.31× |
| Go      | App ready     | 10.213 / 15.670 / 22.487 |   4.835 / 9.374 / 15.296 |       2.11× |
| Go      | First HTTP    | 10.945 / 17.012 / 25.144 |  5.612 / 10.570 / 17.279 |       1.95× |
| Go      | Wake to ready | 11.889 / 17.842 / 25.075 |  6.215 / 10.880 / 18.604 |       1.91× |
| Go      | Wake to HTTP  | 12.601 / 19.024 / 27.379 |  6.867 / 12.258 / 20.632 |       1.83× |
| Go      | Stop          |  7.291 / 25.832 / 29.881 |    2.066 / 5.559 / 8.830 |       3.53× |
| Go SDK  | Launch        |  6.411 / 12.788 / 20.674 |    1.809 / 5.364 / 7.931 |       3.54× |
| Go SDK  | App ready     | 12.981 / 23.393 / 48.368 |  7.719 / 14.107 / 21.328 |       1.68× |
| Go SDK  | First HTTP    | 13.595 / 24.141 / 50.006 |  8.346 / 14.903 / 21.980 |       1.63× |
| Go SDK  | Wake to ready | 14.960 / 25.454 / 55.711 |  9.496 / 16.300 / 22.736 |       1.58× |
| Go SDK  | Wake to HTTP  | 15.510 / 26.786 / 68.336 | 10.119 / 16.970 / 23.131 |       1.53× |
| Go SDK  | Stop          |  7.829 / 26.777 / 33.380 |   1.956 / 6.225 / 10.654 |       4.00× |

### Repeatability

The first run measured [Rust](../results/launcher-rust.jsonl.gz) then
[Go](../results/launcher-go.jsonl.gz). The second ran the new
[SDK fixture](../results/launcher-sdk.jsonl.gz), then repeated
[Rust](../results/launcher-rust-repeat.jsonl.gz) and
[Go](../results/launcher-go-repeat.jsonl.gz) with the same release binary.
The second harness also retries busy cgroup deletion during teardown.
Keep runs separate because the shared host changed speed substantially.
For example, Rust's prepared app-ready median gain fell from 3.24× to 2.80×.

| Fixture     | Clock         |                    crun |          Rust resident | p50 speedup |
| ----------- | ------------- | ----------------------: | ---------------------: | ----------: |
| Rust repeat | Launch        |  4.703 / 9.363 / 18.755 |  1.394 / 3.506 / 7.388 |       3.37× |
| Rust repeat | App ready     | 5.370 / 11.046 / 25.335 |  1.915 / 4.111 / 8.121 |       2.80× |
| Rust repeat | First HTTP    | 5.635 / 11.342 / 26.804 |  2.140 / 4.927 / 8.723 |       2.63× |
| Rust repeat | Wake to ready | 6.773 / 12.987 / 26.619 | 3.012 / 6.005 / 10.566 |       2.25× |
| Rust repeat | Wake to HTTP  | 7.014 / 13.546 / 31.114 | 3.247 / 6.477 / 11.228 |       2.16× |
| Go repeat   | Launch        |  4.571 / 8.834 / 15.407 |  1.316 / 3.494 / 7.351 |       3.47× |
| Go repeat   | App ready     | 6.535 / 13.364 / 22.884 | 3.115 / 7.335 / 15.885 |       2.10× |
| Go repeat   | First HTTP    | 6.950 / 14.642 / 23.792 | 3.518 / 8.328 / 18.411 |       1.98× |
| Go repeat   | Wake to ready | 7.838 / 15.460 / 24.805 | 4.170 / 8.792 / 18.692 |       1.88× |
| Go repeat   | Wake to HTTP  | 8.249 / 16.400 / 26.281 | 4.554 / 9.585 / 20.581 |       1.81× |

### Repeat with the updated SDK

After merging master at `517bdc91`, I reran all four paths with the
[updated SDK](../results/launcher-sdk-repeat.jsonl.gz) and the fixture
feature of the integrated runtime. The same shared host also ran workspace
tests during this series. Keep the comparison within this run. Each path
completed another 1,000 starts after 16 warmups. Idle resident PSS was
1,394 KiB. The launcher built with fixtures had SHA-256
`df510ff9efeef4e1e2657270a9cad80ae93304e9dd044095eee10de50e59380b`.

| Clock         |                     crun |            Rust resident | p50 speedup |
| ------------- | -----------------------: | -----------------------: | ----------: |
| Launch        |  7.079 / 16.119 / 25.519 |   2.300 / 6.849 / 11.767 |       3.08× |
| App ready     | 13.439 / 27.931 / 47.073 |  8.406 / 18.489 / 28.396 |       1.60× |
| First HTTP    | 14.402 / 30.505 / 50.877 |  9.350 / 19.673 / 29.788 |       1.54× |
| Wake to ready | 15.478 / 31.081 / 50.887 |  9.926 / 20.436 / 33.415 |       1.56× |
| Wake to HTTP  | 16.404 / 32.560 / 53.524 | 10.920 / 21.589 / 34.114 |       1.50× |

### How much does each optimization buy?

These are prepared launch times for the original five series. Compare the fresh CLI and resident
launcher with the compact filter to isolate the effect of process reuse.
Compare the two resident launchers for filter compaction. The CLI alone
missed 3× in all five series. The idle compact launcher consumed
1,213–1,290 KiB PSS after its comparison peer shut down. This cost is
shared across apps. A serial launcher can queue under concurrent demand.

| Fixture     |                    crun |               Rust CLI | Resident, original filter | Resident, compact filter |
| ----------- | ----------------------: | ---------------------: | ------------------------: | -----------------------: |
| Rust        | 6.466 / 11.317 / 14.700 | 3.363 / 6.925 / 10.172 |     2.080 / 5.086 / 8.297 |    1.833 / 4.909 / 8.530 |
| Go          | 6.723 / 10.994 / 15.125 |  3.531 / 6.748 / 9.681 |     2.260 / 5.447 / 8.919 |    2.031 / 5.108 / 7.923 |
| Go SDK      | 6.411 / 12.788 / 20.674 | 3.340 / 7.733 / 12.065 |    2.282 / 6.082 / 10.601 |    1.809 / 5.364 / 7.931 |
| Rust repeat |  4.703 / 9.363 / 18.755 |  2.592 / 5.068 / 8.835 |     1.723 / 4.062 / 7.070 |    1.394 / 3.506 / 7.388 |
| Go repeat   |  4.571 / 8.834 / 15.407 |  2.548 / 5.714 / 8.656 |     1.628 / 3.685 / 6.913 |    1.316 / 3.494 / 7.351 |

The compact filter reduced every launch median. Tails varied. For the Go
repeat, wake-to-HTTP p99 was 20.581 ms with the compact filter, 16.695 ms
with the original filter and 26.281 ms with crun. For that same workload
the fresh Rust CLI reached 18.406 ms. Do not infer a reliable tail win
from a single series. Benchmark burst arrivals and compare both filters
when evaluating tail latency.

## What the clocks include

The same single-threaded controller owns a cached, verified single-file
OCI layout, a private working directory and a delegated cgroup subtree.
The persistent launchers hold no pre-created application, rootfs mount,
network namespace or task cgroup between iterations. Each iteration gets
a new generation and runs one application. The driver alternates forward
and reverse orders and rotates the first engine every two rounds.

- **Prepare** starts at the simulated demand for an already installed app.
  It creates the task directory, FIFOs, endpoint, a new pinned network
  namespace and a new OverlayFS upper/work pair and mount. It writes a
  complete OCI config or a version 0 private plan. For the SDK app it also
  brings up private loopback and creates a random bootstrap token.
- **Launch** starts after prepare, just before spawning the launcher or
  writing a generation name to the resident process. It stops when the
  controller has a PID from crun's pid file or the Rust handoff pipe.
  Both one-shot commands must exit successfully. This measures a supervisor
  handoff, which can finish before or after the application starts listening.
- **App ready** starts at the same point as launch. For the Rust and Go
  scratch binaries it ends at the application's post-bind timestamp. The
  fixtures use wall time. The harness checks the ordering against the first
  request timestamp and monotonic elapsed time. For the unmodified
  [Go SDK application](../../../e2e/fixtures/go/basic/main.go), it ends
  at a successful authenticated TCP `GET /status` with the right token,
  PID and healthy status. These are different definitions of readiness.
- **First HTTP** starts at launch. The scratch test checks Unix peer UID
  and PID, HTTP 200 and body. The SDK test enters the task's private network
  and checks the public page after the health request. Both retry refused
  connections with 100 µs pidfd waits. An extra negative SDK request must
  get 401 after the timed response.
- **Wake to ready** and **wake to HTTP** include prepare. They are measured
  per start, using the same clock boundaries in each sample. **Stop** runs from pidfd SIGTERM
  through exit, reaping, cgroup cleanup, runtime deletion where applicable,
  unmounts and directory removal. The driver rejects nonzero exits, failed
  isolation checks and leaked task mounts or cgroups. The reporter checks
  the complete series and teardown record.

These are warm-filesystem starts from zero app processes. Image downloads,
verification, extraction, user manager activation, per-task systemd scopes,
production logging, bridge/DNS setup, proxy admission and production retry
policy are outside the clocks. Both launchers use cgroupfs. crun uses a
shared private state root for the run so it can reuse its own caches.
A new machine, concurrent wake storm or external client can see very
different latency. Do not compare these times to the older systemd
benchmarks on other machines.

## Design and upstream research

| Source studied                                                                                                                                                                                                                                                                                                                                                                       | What carries over to Tako                                                                                                                                                                                                                                                    |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [rsrun launch path](https://github.com/cubicYYY/rsrun/blob/8ade7681551d102c6820a6ebc9ff67bc2854d885/crates/rsrun-core/src/runtime.rs)                                                                                                                                                                                                                                                | Precompute argv, env and limits. Use one clone3 into a configured leaf. Tako already has a user namespace anchor and a network manager. A direct launch avoids a create/start FIFO rendezvous. A short-lived command lifecycle benchmark does not measure serving readiness. |
| [Youki intermediate process](https://github.com/youki-dev/youki/blob/e3559c7ccef958cc8ad1e8dce0b79b0605173a5a/crates/libcontainer/src/process/container_intermediate_process.rs) and [init](https://github.com/youki-dev/youki/blob/e3559c7ccef958cc8ad1e8dce0b79b0605173a5a/crates/libcontainer/src/process/init/process.rs)                                                        | Separate the namespace-changing child from the supervisor. Arrange cgroup membership before creating the cgroup namespace. Use a private error channel and defer confinement until setup finishes.                                                                           |
| [crun Linux implementation](https://github.com/containers/crun/blob/832fe20fad781645238aef18327da3feb875cf0d/src/libcrun/linux.c), [lifecycle](https://github.com/containers/crun/blob/832fe20fad781645238aef18327da3feb875cf0d/src/libcrun/container.c) and [seccomp cache](https://github.com/containers/crun/blob/832fe20fad781645238aef18327da3feb875cf0d/src/libcrun/seccomp.c) | Use descriptor-based mount operations and private propagation. Keep detached ownership and recovery explicit. Move fixed filter compilation off the request path. Benchmark the pinned single-invocation release as the baseline.                                            |

The Rust binary is single-threaded. `serve` accepts one validated generation
name at a time on inherited pipes. There is no listener or arbitrary OCI
input. The parent checks ownership, permissions and subordinate ID mappings.
Detached children use `CLONE_PARENT` so the controller reaps them directly.
The child enters its cgroup during clone, then creates its cgroup namespace.
A close-on-exec channel propagates setup failures and a pidfd checks for
premature exit. An ambiguous handoff requires reconciliation. Starting a
second container or retrying via another engine can duplicate effects.

The controller owns a fresh overlay and stages fixed endpoint, data, SDK
and secret slots. The launcher pins nonrecursive trees, rejects symlinks
and mount crossings at image destinations with openat2, applies mount
flags before attachment and detaches the old root with pivot_root.
It closes inherited descriptors before resolving the application's cwd and
executable. Only the explicit environment reaches execve.

Every timed task has its own mount, PID, network, IPC, UTS and cgroup
namespaces inside the shared rootless user namespace. The driver checks
those identities and the network pin, one CPU, 128 MiB, 64 PIDs, locked
mounts, proc masks, empty supplementary groups, all five capability masks,
no-new-privileges and an additional seccomp filter. The workload gets a
read-only nosuid/nodev root, a read-only restricted procfs, no sysfs, a
1 MiB /dev tmpfs and six standard devices. The SDK bootstrap file is
read-only, nodev, nosuid and noexec. The writable endpoint is also nodev,
nosuid and noexec.

Both sides used [Tako's policy](https://github.com/tako-sh/tako/blob/f807b41beeff4c41863a182a03daa757b8462870/tako-oci/src/spec/seccomp.rs).
The native build emits the JSON for crun and two BPF programs. The compact
variant merges adjacent, unconditional native allows. Wrong architectures,
holes and conditional rules go to libseccomp. The build rejects overlapping
sets and interprets the emitted prefix over every comparison partition,
including the out-of-range and mismatched architecture cases. On the tested
x86-64 build the programs were 116 and 315 instructions.

[The equivalence check](https://github.com/tako-sh/tako/blob/f807b41beeff4c41863a182a03daa757b8462870/tako-run/filter_equivalence.ts) independently decodes both
complete programs. It asks Z3 whether any 64-byte seccomp input can produce
different return values, including errno bits, across the two programs.
The solver found no counterexample on the measured x86-64 build. Unsupported
instructions, timeouts and inconclusive answers fail the check. This result
depends on the instruction model and the policy translation shared by both
variants. It does not validate the policy itself, the kernel JIT, crun's own
compiler or untested architectures.

## Workflow coverage

| Workflow             | Controlled fixture                                                                                  | Installed service                                                                                      |
| -------------------- | --------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| HTTP                 | Fresh process, mounts, cgroup and network for each request, SDK token and body validation           | Import the Go SDK image, publish a loopback port, probe through the network broker and verify the page |
| Compose and replicas | Two concurrent generations, writable overlays, replacement with persistent data and a one-PID limit | Run the Compose runtime, project, scaling, SDK and dev-server integration suites                       |
| Workers and logs     | Detached worker, FIFO, secret, data writes and exit 42                                              | Use the service's detached task, log and observer paths                                                |
| Hooks                | Nonzero results, interrupted recorder, single-use claim and mapped non-root IDs                     | Use a transient systemd job with an independent exit recorder                                          |
| Exec and health      | Pinned generation, cancellation and wrong-target refusal                                            | Run service exec and health commands under the same process policy                                     |
| Recovery             | Kill the launcher, check stale ticks, invalid plans, symlink mounts and rejected syscalls           | Restart the supervisor during a live SDK warmup and verify PID, start tick and authenticated response  |

The [installed comparator](installed.sh) runs only on a disposable Actions
VM with release builds of the supervisor and runtime. It repeats five rounds
of two tako-run blocks, with 100 measurements and a fresh supervisor per block.
Historical recorded comparisons also contain a crun engine; the current
harness records only tako-run. It excludes image import, four warmups per block,
deliberate restart and teardown from the startup measurements.
Each measured sample creates a new task. Prepare includes image resolution,
network setup, overlay, plan and port lookup. Launch covers the start RPC.
Ready ends after a valid authenticated response from PID 1. HTTP additionally
includes the first verified public page. Wake clocks start before create.
The probe connects directly to the published TCP port. These clocks exclude
external routing, TLS and the proxy's own readiness scheduling.

The diagnostic `lease_to_ready_ms` uses the modification times of the
network lease and the network manager's ready marker. That window includes
the namespace bind, Netavark and listener setup. It excludes the initial
port reservation and precedes app startup. It can differ from the monotonic
clocks by a filesystem timestamp tick. A backward wall-clock adjustment
omits only that diagnostic. All startup timings use a monotonic clock.

### Initial installed run

The [first installed run](https://github.com/tako-sh/tako/actions/runs/49532389247/job/152499803996)
used revision `70ee0942`, a debug supervisor, release tako-run and the
distribution's crun 1.21 on Ubuntu 26.04 x86-64, Linux 7.0.0-1020-azure.
The [raw series](../results/installed-sdk-initial.jsonl.gz) contains one round
of four blocks with 64 samples each and four additional warmups per block.
Each entry below is p50 / p95 / p99 in milliseconds, nearest rank.

| Clock                        |                     crun |                  tako-run |
| ---------------------------- | -----------------------: | ------------------------: |
| Prepare                      | 25.377 / 29.401 / 34.058 | 25.479 / 36.080 / 128.556 |
| Start RPC                    | 13.034 / 16.749 / 18.590 |     2.486 / 2.874 / 4.743 |
| Start to authenticated ready | 15.594 / 19.529 / 21.107 |    5.080 / 5.531 / 10.741 |
| Start to HTTP                | 15.907 / 19.836 / 21.436 |    5.409 / 5.894 / 11.529 |
| Wake to authenticated ready  | 41.152 / 46.799 / 51.902 | 30.536 / 43.226 / 133.934 |
| Wake to HTTP                 | 41.505 / 47.089 / 52.254 | 30.964 / 43.562 / 134.222 |

The largest five tako-run wake times included 74–142 ms in create alone,
followed by 2.42–2.60 ms in start. One crun create exceeded 50 ms. At
128 measurements the second largest observation determines p99. This tail
regression prompted the larger release comparison and separate network
diagnostic. Keep these series separate when comparing percentiles.

## Reproduce

Use a dedicated Linux VM with delegated cgroup v2 CPU, memory and PID
controllers, cgroup.kill, clone3 into cgroups, pidfds, the new mount API,
rootless OverlayFS, subordinate IDs, uidmap and a systemd user session.
Use a recent util-linux with `unshare --map-auto`, Bun, native
Rust and Go toolchains, libseccomp development files, the Z3 command-line solver
(`z3` on Debian) and crun 1.31.
Build only the repository fixtures. Run as a regular user. Keep host
security policy enabled and record any denials. The shell wrapper expects
an exclusive delegated scope and an executable home filesystem.

From the checkout root, run the following in Bash to compare Roka and crun.

```bash
set -euo pipefail
out=$(mktemp -d)
export ROKA_SOURCE_DIR="$out/roka"
mkdir "$ROKA_SOURCE_DIR"
sh scripts/fetch-roka.sh "$ROKA_SOURCE_DIR"
export TAKO_BENCH_CRUN=$(command -v crun)
"$TAKO_BENCH_CRUN" --version
uname -a
lscpu
rustc --version
go version
(
  cd "$ROKA_SOURCE_DIR"
  cargo test --release --locked -p roka-run --all-features --test filter_equivalence -- --ignored
  cargo build --release --locked -p roka-run --features fixtures
)
cd benchmarks/runtime/launcher
rustc --edition 2024 -O -C target-feature=+crt-static -C panic=abort probe.rs -o "$out/probe"
for app in go rust job; do
  "../workloads/build-$app.sh" "$out"
done
./build-sdk.sh "$out"

in_scope() {
  systemd-run --user --scope --collect --quiet -p Delegate=yes \
    --unit="tako-launch-test-$$-$RANDOM.scope" -- "$PWD/run.sh" "$@"
}

in_scope bun "$PWD/check.ts" "$out/job-oci" "$out/probe"
for app in sdk rust go; do
  in_scope bun "$PWD/compare.ts" "$out/$app-oci" --workload "$app" >"$out/$app.jsonl"
  bun ../report.ts "$out/$app.jsonl"
done
```

For the previous Tako launcher, use checkout `f807b41beeff4c41863a182a03daa757b8462870` and follow its reproduction instructions. For a smoke test add `--samples 4 --warmups 1`. To inspect the committed
samples without starting containers, run
`bun ../report.ts ../results/launcher-*.jsonl.gz` here. Preserve
partial output and investigate any failed run in the disposable VM.
Never reuse a failed generation.

### Measurement host

The recorded runs used a shared x86-64 Linux 6.18.64 virtual host with
five visible CPUs (Xeon Platinum 8573C), Debian 13 userspace, Rust 1.100.0,
Go 1.27.5 and libseccomp 2.6.0. crun 1.31 came from the same
[pin as CI](../../../.github/workflows/runtime-benchmark.yml). Its SHA-256
was `8cacae171bb0e5f9e275adac2eeb2c6ec8c69fdedff7b008eadd8cdd25b0d349`.
The Rust launcher SHA-256 was
`f2202771a0b652c1dc7f55b933852f9971276d9e823a5788ccb09a4bddbf62ae`.
Each raw header records its OCI manifest digest.

The test host lacked a systemd user manager. A disposable outer Docker
container with a private cgroup namespace and no host bind mounts prepared
the delegated subtree. The outer container had SYS_ADMIN and unconfined
Docker seccomp and AppArmor profiles to allow nested mounts and namespaces.
The tests ran after dropping to UID/GID 1001, mapping that user to 0 and
65,535 subordinate IDs starting at 100000 to 1. The home directory was
tmpfs-backed. The outer container exposed no local cpu.max or memory.max
limit. Host contention and parent limits can still affect the results.
The delegated wrapper was exercised inside that environment. The systemd
invocation above still needs verification on a clean VM.
