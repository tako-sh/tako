# tako-run

Tako's opt-in Linux container runtime starts a task from a private bundle
prepared by [tako-oci](../tako-oci/src/spec.rs). **crun remains the installed
default.** The same service controls HTTP applications, workers, Compose
replicas, hooks, health checks and exec sessions with either backend.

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
   directly. `CLONE_PARENT` lets the service reap detached tasks.
3. The child installs a private root, joins the pinned network, applies
   credentials and confinement, closes inherited descriptors and executes
   the application. A close-on-exec channel reports setup errors. An init
   record binds the PID to its kernel start tick. A pidfd tracks its lifetime.
4. On service restart the helper checks the start tick, PID namespace init,
   network namespace and leaf membership before adoption. Exec joins the
   verified instance, uses the same process policy and receives only the
   requested argument override. An occupied leaf with missing identity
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

The runtime pins sources with file descriptors, rejects symlink traversal,
restricts bind mounts and detaches the old root. It supplies six standard
devices, devpts, mqueue, shared memory, restricted read-only procfs, sysfs
and cgroupfs. It enforces the renderer's capability ceiling, supplementary
group policy, no-new-privileges and seccomp filter. It rejects a policy that
differs from the one compiled into the binary. Build the server and runtime
from the same revision. There is no support for arbitrary OCI bundles,
runtime hooks, host namespace switches or user-supplied filters.

## Opt in on a fresh or drained host

Use a Linux host meeting [Tako's requirements](../RUNTIME.md), with systemd
254 or later for `DelegateSubgroup`, unified cgroup v2, CPU, memory and PID
controller delegation, rootless OverlayFS, clone3 into cgroups, pidfds,
openat2, close_range and mount_setattr. CPU pinning also requires cpuset
delegation through the user manager. Keep crun installed. Use a native Rust
toolchain, libseccomp development files and Python with Z3. Verify the build
on each target architecture. The benchmark evidence covers x86-64.

From the repository root, build and verify the release binary in Bash.

```bash
set -euo pipefail
(
  cd tako-run
  cargo test --locked --release --all-features
  cargo build --locked --release --message-format=json | python3 -B filter_equivalence.py
)
sudo install -m 0755 tako-run/target/release/tako-run /usr/local/bin/
sudo install -Dm644 tako-run/systemd/anchor.conf /etc/systemd/user/tako-runtime-anchor.service.d/tako-run.conf
sudo install -Dm644 tako-run/systemd/runtime.conf /etc/systemd/user/tako-runtime.service.d/tako-run.conf
```

The binary must be a sibling of the installed `tako-server`. The runtime
drop-in sets `TAKO_OCI_RUNTIME=tako-run` for the service. Application
environment values cannot select the runtime. Replacing the anchor ends
the lifetime of its workloads. **Drain the host first**, then run as the
service account.

```bash
systemctl --user daemon-reload
systemctl --user stop tako-runtime.service tako-runtime-network.service tako-runtime-anchor.service
systemctl --user start tako-runtime.service
tako-server runtime-ctl check
systemctl --user show tako-runtime-anchor.service -p Delegate -p ControlGroup
```

The check establishes control-plane connectivity. Validate a canary with
authenticated readiness, exec and a restart before admitting traffic.
Inspect the user journal for setup failures. A missing binary, controller,
namespace or unsupported plan fails the operation. No automatic fallback
takes place.

To revert new bundles, remove the runtime service drop-in or set its value
to `crun`. Reload the user manager and restart only `tako-runtime.service`.
Existing bundles retain their original backend. Keep the matching helper,
anchor delegation and server until every `run.json` bundle has been retired.
Drain again before removing delegation or downgrading to an older server.

## Verification

The [runtime workflow](../.github/workflows/runtime-benchmark.yml) runs
the installed Compose and server suites with the opt-in backend. Normal CI
exercises the default. The [installed SDK test](../tako-oci/tests/installed.rs)
uses the service socket, a freshly published port, an authenticated readiness
response and a verified page body. It checks a supervisor restart during
warmup. The [controlled study](../benchmarks/runtime/launcher/README.md)
separates launch cost from image, networking and application work. Only that
harness uses the `fixtures` feature. Leave it disabled when installing.
