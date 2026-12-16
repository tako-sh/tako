# tako-run

Tako's default Linux container runtime starts a task from a private bundle
prepared by [tako-oci](../tako-oci/src/spec.rs). The installer also retains
crun for existing bundles and operator rollback. The same service controls
HTTP applications, workers, Compose replicas, hooks, health checks and exec
sessions with either backend.

[Installed benchmarks](../BENCHMARKS.md#installed-tako-run-and-scale-to-zero)
separate the start RPC, authenticated readiness and the complete task
creation path. Network provisioning accounts for most of the observed
wake latency with tako-run.

## Lifecycle

1. The service admits the image, reserves a name, prepares the overlay and
   network, stages secrets, resolves the image user and computes the limits
   and mounts. It chooses the backend once, when rendering the bundle.
   The private `run.json` contains a version 0 plan. A crun bundle has
   `config.json`. Missing or ambiguous inputs fail closed.
2. The service records a pending start and sends a task ID and logging flag
   over inherited pipes to a single-threaded child. That child handles one
   handoff at a time. There is no listener or application preload. It checks
   the namespace owner and the private bundle, takes a lock and creates
   a leaf below the delegated anchor. `clone3` enters the limited leaf
   directly. `CLONE_PARENT` lets the service reap detached tasks. The
   launcher records the PID and kernel start tick before releasing the child.
   If publication fails or the launcher dies first, the child exits without
   running application code.
3. The child installs a private root, joins the pinned network, applies
   credentials and confinement, closes inherited descriptors and executes
   the application. The launcher checks the namespace filesystem and
   matches the pinned network inode to the lease receipt. A close-on-exec
   channel reports setup errors. A pidfd tracks the process lifetime.
4. On service restart the helper checks the start tick, PID namespace init,
   network namespace and leaf membership before adoption. Exec joins the
   verified instance, uses the same process policy and receives only the
   requested argument override. A nested cgroup charges exec descendants
   to the task and lets the helper terminate the whole command tree on
   exit or cancellation. Recovery also clears an interrupted exec subtree
   under the bundle lock. An occupied leaf with missing identity
   evidence blocks reuse and deletion. Never replay an uncertain launch.
5. One-shot jobs keep Tako's single-use claim and systemd exit recorder.
   Their foreground helper waits for the real exit code. A lost result
   stays unknown. Normal stop, logging, restart policy, health monitoring
   and image and network cleanup remain service responsibilities.

## Isolation boundary

The service account, installed binaries, private bundle store and the
namespace owner are trusted. Image contents, argv, environment and persistent
volume contents are untrusted. The service and runtime share the existing
subordinate-ID user namespace. Each task has private PID, mount, IPC, UTS,
network and cgroup namespaces. Root inside the task maps to the unprivileged
service UID. Keep that account dedicated to Tako.

The helper validates the kernel's actual UID and GID maps, including
non-contiguous subordinate ranges. Some versions of `unshare --map-auto`
use only the first range in each file. Check `/proc/<anchor-pid>/uid_map`
and `gid_map` when sizing ranges. The maps must cover the image owners,
task UID, primary and supplementary GIDs, and GID 5 for devpts. An unmapped
identity fails before clone. No range is rewritten or silently substituted.

The runtime pins sources with file descriptors, rejects symlink traversal,
restricts bind mounts and detaches the old root. It supplies six standard
devices, devpts, mqueue, shared memory, a private procfs, read-only sysfs
and read-only cgroupfs. Both backends use the same [protected procfs
paths](../tako-oci/src/spec/procfs.rs). Processes may still update their own
`/proc/self/comm`. It enforces the renderer's capability ceiling, supplementary
group policy, no-new-privileges and seccomp filter. It rejects a policy that
differs from the one compiled into the binary. Build the server and runtime
from the same revision. There is no support for arbitrary OCI bundles,
runtime hooks, host namespace switches or user-supplied filters.

A production dependency installation runs as a foreground job. Its only
additional mount is the writable download cache at `/tako/cache`. The
controller selects the application and environment scope. The helper
checks the cache path against the job’s UID and GID. The installed files
stay in the overlay used by the [release](../RUNTIME.md).

## Installation and upgrades

The signed Linux archive contains matching `tako-server` and `tako-run`
executables for AMD64 or ARM64. The [installer](../scripts/install-tako-server.sh)
checks both before replacing either. The helper runs without file capabilities.
It requires a dedicated service account, a unified cgroup v2 hierarchy with
CPU, memory and PID controllers, rootless OverlayFS, clone3 into cgroups,
pidfds, openat2, close_range, mount_setattr and cgroup.kill. CPU pinning
requires cpuset delegation. The installer delegates the namespace anchor to
the service account. On systemd 254 and later, `DelegateSubgroup=driver`
places the namespace owner in its own child cgroup at boot.

On upgrade, the user manager reloads the unit definitions. An incompatible
controller fails the new runtime probe. Only that controller is restarted.
Preflight can move a live, verified namespace owner into the driver subgroup
without restarting it. Existing applications and the network owner remain
alive. The first upgrade from a crun-only release keeps creating crun bundles
until the CLI completes the handoff and removes the rollback marker. The
previous server can therefore recover every task during rollback. Investigate
a failed upgrade before retrying it. Never remove the marker manually.

Before accepting requests, a supervisor configured for tako-run or holding
any Rust bundles checks the sibling helper, delegation, subtree kill support
and compiled seccomp policy. It also restricts a detached mount and clones
a disposable child directly into a temporary cgroup to check kernel support. Failure stops startup. No automatic backend
fallback takes place. Application environment variables cannot select the
runtime. Run these commands as the service account.

```bash
tako-server runtime-ctl check
tako-server runtime-ctl backend
tako-server runtime-ctl list
systemctl --user show tako-runtime-anchor.service -p Delegate -p ControlGroup
```

The backend command reports the selection for **new** tasks. The `runtime`
field in list and inspect reports each task's pinned backend. A healthy
controller alone cannot establish workload readiness. Verify an authenticated
request, exec and a service restart on the target host.

### Building from source

Release builders compile natively with Cargo, a C toolchain, gperf, make and
curl. The [build script](../scripts/build-tako-run.sh) verifies a pinned
libseccomp source archive for the build-time policy compiler. The installed
launcher has no libseccomp dependency. To verify filter equivalence with
Python and Z3, run from the repository root in Bash.

```bash
set -euo pipefail
sh scripts/build-tako-run.sh --message-format=json | python3 -B tako-run/filter_equivalence.py
```

## Canary and rollback

To put new tasks on crun, install a systemd user unit drop-in such as
`/etc/systemd/user/tako-runtime.service.d/90-backend.conf` as an administrator.

```ini
[Service]
Environment=TAKO_OCI_RUNTIME=crun
```

As the service account, run `systemctl --user daemon-reload` and
`systemctl --user restart tako-runtime.service`, then verify
`tako-server runtime-ctl backend`. Remove the override and repeat these
steps to return to tako-run. Keep both executables, the anchor and its
delegation until all Rust bundles retire. Drain before downgrading to a
server without tako-run support. Stopping the anchor ends its workloads.

For a staged rollout use a dedicated host. The selection applies
to **all new tasks on that host**, including one-shot hooks. Record both
binary hashes and keep the same release available for rollback. Compare
against a crun host with the same kernel, image, limits and traffic mix.

- Check first HTTP response latency after scale-to-zero, SDK readiness and
  HTTP failures. Include the busiest expected burst and check that one
  replica starts. Exercise workers, health probes, exec, persistent volumes,
  Compose scaling, a successful hook and a failed hook.
- Restart only the runtime service. Confirm existing processes retain their
  start ticks, published ports and credentials. Confirm hooks ran once.
  Drain traffic and verify that stopped tasks release their scopes, network
  leases, log pipes and writable layers.
- Stop increasing traffic on any unexplained exit, isolation failure,
  duplicate hook, quarantine, growing resource usage or tail latency outside
  the service budget. Move traffic off the canary, then revert the selection.
  Check `journalctl --user -u tako-runtime.service`. Preserve the private
  state for diagnosis. Bundles contain secrets. Never replay an unknown
  hook or manually delete an occupied scope.

## Verification

The [runtime workflow](../.github/workflows/runtime-benchmark.yml) runs
the installed Compose and server suites with the default backend. Normal CI
checks the packaged binaries on Ubuntu and AlmaLinux. The [installed SDK test](../tako-oci/tests/installed.rs)
uses the service socket, a freshly published port, an authenticated readiness
response and a verified page body. It checks a supervisor restart during
warmup. It also switches backends with tasks alive, kills the supervisor,
checks adoption and launches 10 and 100 independent SDK tasks. The
[proxy test](../tako-server/src/proxy/server/runtime_benchmark.rs) routes
loopback HTTP through Pingora and the normal cold-start manager, spawner,
authenticated SDK health probe and TCP upstream. It uses a test event
bridge and excludes TLS, remote image pulls and deployment time. It measures
1,000 individual cold requests per engine plus ten independent bursts each
at 10, 100 and 1,000 clients. Each burst starts one replica. The listener's
pending queue matches the existing 1,024 active connection limit, subject
to the kernel's `somaxconn` ceiling.

On a disposable Linux host with user systemd delegation, subordinate IDs,
unprivileged user namespaces, jq and the build dependencies, run
`benchmarks/runtime/launcher/soak.sh 10000` from the repository root.
The argument counts complete start, exit, wait and delete cycles on one
prepared bundle. Each cycle re-creates the limited cgroup, namespaces and
mounts and checks the exact exit code. The test checks the volume write
count, descriptor count and state cleanup every 10,000 cycles and at the
end. The initial fault tests cover stale network receipts, broker death during
identity publication, a failed PID record, exhaustion of the task PID
budget and timed-out exec descendants.
The service and proxy tests measure fresh network provisioning separately.

The [controlled study](../benchmarks/runtime/launcher/README.md)
separates launch cost from image, networking and application work. Only that
harness uses the `fixtures` feature. Leave it disabled when installing.
