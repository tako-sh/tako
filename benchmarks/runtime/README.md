# Runtime comparison

Use a disposable Linux host with cgroup v2, systemd user services, CPU, memory
and PIDs delegated to the user, subordinate IDs, uidmap and Python 3.12+.
Build the supervisor and fixtures with Go and Rust on the client or CI.
Run the tests as an ordinary user with crun. Youki is an optional comparator.
Docker, Podman and conmon are unnecessary for the supervisor. For the
network probe, install iproute2, nftables, Netavark and Aardvark DNS. Keep
host security policies enabled. Record any denied operations.

These tools run **only** trusted, locally built benchmark inputs. They execute
the same file as a native process. Do not use an image downloaded from a
registry or a directory supplied by someone else. The private state directory
and the two loopback test ports must be exclusive to this experiment.

For the separate [Tako Rust launcher experiment](launcher/README.md), use
its delegated scope, workload checks and interleaved crun comparator. Its
results include task preparation and a Go SDK application with authenticated
readiness. The service defaults to crun. See [tako-run](../../tako-run/README.md)
for the opt-in runtime and installed measurements.

## Launch and memory

Run from the repository root. Capture the CPU model, host limits and tool
versions with the results. Compare only runs made on the same host under
similar load. Keep each workload in its own file.

```sh
set -eu
out=$(mktemp -d)
bench=benchmarks/runtime
uname -a
lscpu
head /proc/meminfo
go version
rustc --version
crun --version
export TAKO_BENCH_CRUN=$(command -v crun)
for app in go rust; do
  "$bench/workloads/build-$app.sh" "$out"
  python3 -B "$bench/launch.py" "$out/$app-oci" --workload "$app" --samples 100 \
    --engines native crun crun-split >"$out/$app.jsonl"
  python3 -B "$bench/report.py" "$out/$app.jsonl"
done
python3 -B "$bench/density.py" "$out/go-oci" --engines native crun --counts 1 10 50 >"$out/density.jsonl"
python3 -B "$bench/network/probe.py"
```

To repeat the full historical comparison, dispatch the Runtime benchmark
workflow manually. It loads the verified fixtures locally and adds the
engine cases. The regular PR run compares native, crun and Youki, then runs
the Rust supervisor tests. It uploads JSONL and host details as artifacts.
For manual comparison always pass the same crun build by absolute path.
The comparator uses the verified OCI config digest as the immutable image ID.

Use counts 1 and 10 on a 1 GiB guest first. Inspect free memory before trying
50 copies. The density run starts copies sequentially, measures them together
and stops the group. Check the number of processes in each role. A null PSS
means access was unavailable. Inspect `outside_cgroup_scope` before using a
scope delta. Where nonzero, the scope does not contain all measured processes.
Do not add cgroup memory to PSS. The same pages contribute to both.

The default launch experiment leaves filesystem caches alone and starts
a new process on every iteration. For cold filesystem runs, start
`launch.py --pause-before-start` in a dedicated VM. After each `PREPARED`
on stderr, a separate VM controller should sync the guest filesystem, drop
the guest's clean page, dentry and inode caches, and write `START` on stdin.
Never do this on a shared host. This keeps the prepared filesystem intact.
Test a whole host reboot separately.

## Supervisor and proxy

The Rust prototype reads one fixed Go scratch layout. The harness obtains
its manifest digest from the local build. The supervisor verifies that
manifest, config and one layer and creates an immutable-by-mount root.
The runtime service and the real Tako HTTP proxy run as independent
transient user services. The proxy harness is an ignored test with its own
route, separate from production configuration. Run only on a private test
host with ports 18080 and 18081 available.

```sh
cargo build --release --locked --manifest-path "$bench/supervisor/Cargo.toml"
cargo test --locked --release --manifest-path "$bench/supervisor/Cargo.toml"
cargo test --locked --release -p tako-server --bin tako-server --no-run \
  --message-format=json >"$out/build.jsonl"
proxy=$(jq -r 'select(.target.name=="tako-server" and .profile.test and .executable) | .executable' "$out/build.jsonl")
python3 -B "$bench/lifecycle.py" "$out/go-oci" \
  "$bench/supervisor/target/release/tako-runtime-bench" --proxy "$proxy" --samples 100
```

With the proxy enabled only the public test listener uses TCP. Pingora
requests activation over a private Unix control socket, then connects to the
fixture's Unix HTTP socket. The supervisor validates the socket peer against
its pinned process and cgroup. The proxy service and supervisor share the
test directory, while the application sees only its endpoint directory.

Omit `--proxy` to isolate the supervisor path. The lifecycle test checks that
eight overlapping activations launch once, checks PID and kernel start ticks
across separate service restarts, kills its own app via pidfd, sends another
request and checks for leaked task state. A dropped HTTP client or a daemon
crash can leave an incomplete OCI operation. This prototype refuses unknown
states. The supervisor uses pidfds to signal tasks and to detect exit.
Linux denies waitid on a non-child after adoption, so the separate job
exercise below uses systemd to record the exit status.

## Independent runtime tests

Run the following after building the same fixture and supervisor. The
network test needs Netavark, Aardvark DNS, nftables and iproute2. The layer
test also needs bubblewrap and umoci 0.6.0. Both use private namespaces.

```sh
runtime="$bench/supervisor/target/release/tako-runtime-bench"
"$bench/workloads/build-job.sh" "$out"
python3 -B "$bench/jobs.py" "$out/job-oci" "$runtime"
python3 -B "$bench/network/crun_probe.py" "$out/go-oci"
python3 -B "$bench/layers.py" "$runtime" "$out/go-http"
python3 -B "$bench/fleet.py" "$out/go-oci" "$runtime" --counts 1 10 50
"$proxy" --ignored --exact instances::spawner::detached::tests::compare_sdk_detection --nocapture
```

The fleet registers a private directory for each generation and invokes one
runtime service per fleet size. It verifies the shared executable inode,
controller limits, authenticated socket peer, task exit, cgroup removal and
state cleanup. A separate user service runs each short-lived job through
foreground crun. Its ExecStopPost records a result for the unique attempt,
including across loss of the observer. A missing result after a durable
claim is an error requiring investigation. Never replay a migration based
on a missing result.

See [networking](network/README.md) and [layer preparation](LAYERS.md)
for prerequisites, confinement and the tested subset.

See [workloads](workloads/README.md) for additional build inputs. See
[measurements and release decision](../../BENCHMARKS.md) for the coverage
actually exercised.

## Whole guest reboot

Use a disposable guest with a dedicated user account, a persistent home,
lingering enabled and no other owner of loopback port 18081. As administrator,
install the release supervisor at `/usr/local/bin/tako-runtime-bench` and
`tako-reboot-test.service` under `/etc/systemd/user/`. Keep the test scripts
on persistent storage. As the test user, reload the user manager, then run

```sh
systemctl --user daemon-reload
python3 -B benchmarks/runtime/reboot.py stage /path/to/go-oci
```

After the first successful response, reboot only the guest. Once the user
manager starts, run the following as the same test user.

```sh
python3 -B benchmarks/runtime/reboot.py verify
```

The test requires a different kernel boot ID, an initially sleeping app,
a successful response from the same prepared generation and two launches
in total. It stops the second task and disables the test unit. The private
fixture and its logs remain under `~/tako-reboot-test` for inspection.
