# Runtime comparison

Use a disposable Linux host with cgroup v2, systemd user services, CPU, memory
and PIDs delegated to the user, subordinate IDs for Podman, and Python 3.12+.
Run as an ordinary user. Install Go, Rust, Podman, crun and Youki. For the
network probe, install iproute2, nftables, Netavark and Aardvark DNS. Keep
host security policies enabled. Record any denied operations.

These tools run **only** trusted, locally built benchmark inputs. They execute
the same file as a native process. Do not use an image downloaded from a
registry or a directory supplied by someone else. The private state directory
and the two loopback test ports must be exclusive to this experiment.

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
youki --version
podman --version
podman info --format '{{.Host.OCIRuntime.Version}}'
for app in go rust; do
  "$bench/workloads/build-$app.sh" "$out"
  podman load -i "$out/$app-image.tar"
  python3 -B "$bench/launch.py" "$out/$app-oci" --workload "$app" --samples 100 \
    --engines native crun youki crun-split youki-split podman-run podman-cli >"$out/$app.jsonl"
  python3 -B "$bench/report.py" "$out/$app.jsonl"
done
python3 -B "$bench/density.py" "$out/go-oci" --counts 1 10 50 >"$out/density.jsonl"
python3 -B "$bench/network/probe.py"
```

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

Omit `--proxy` to isolate the supervisor path. The lifecycle test checks that
eight overlapping activations launch once, checks PID and kernel start ticks
across separate service restarts, kills its own app via pidfd, sends another
request and checks for leaked task state. A dropped HTTP client or a daemon
crash can leave an incomplete OCI operation. This prototype refuses unknown
states. It has no authority to run arbitrary applications or recover hook
exit codes.

See [workloads](workloads/README.md) for additional build inputs. See
[measurements and release decision](../../BENCHMARKS.md) for the coverage
actually exercised.
