# Choosing a Linux runtime for Tako

Research snapshot for [PR #291](https://github.com/tako-sh/tako/pull/291), 12 December 2026.
Versions below are upstream releases checked on that date. Benchmark results
and the versions actually tested belong in [BENCHMARKS.md](BENCHMARKS.md).

**Tako defaults to direct crun in production.** The [service renderer](tako-compose/src/service.rs)
and [supervisor](tako-oci/src/daemon.rs) serve standalone applications and
Compose projects. A single detached invocation avoids the former engine's
create, start and observer processes. Foreground jobs retain a separate exit
recorder. See [production operation](RUNTIME.md) for the resulting design.

The later [Rust launcher study](benchmarks/runtime/launcher/README.md)
compares a single-purpose launcher with crun. The resulting
[tako-run runtime](tako-run/README.md) is an explicit service opt-in. The following comparison records
the alternatives considered before cutover.

## Options

| Candidate                                                                                                                                                                        | Launch and memory implications                                                                                                                                                                                                                                                                                                                                 | Distribution and maintenance                                                                                                                                                                                                                                                                                             |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| [crun 1.31](https://github.com/containers/crun/releases/tag/1.31) CLI                                                                                                            | One short-lived C executable can create and start a prepared bundle with `run --detach`. No resident crun process is needed after handoff. Tako owns reaping, I/O and cleanup.                                                                                                                                                                                 | Existing rootless stack, systemd cgroups, seccomp and a documented [CLI](https://github.com/containers/crun/blob/1.31/crun.1.md). Distro packages and signed upstream amd64/arm64 binaries. CLI source is [GPL-2.0-or-later](https://github.com/containers/crun/blob/1.31/src/run.c#L1-L17).                             |
| [libcrun 1.31](https://github.com/containers/crun/blob/1.31/src/libcrun/libcrun.h) through Rust FFI                                                                              | Same container creation path. An isolated, already-running launcher could amortize executable loading and use in-memory JSON. It adds a process, IPC and crash recovery.                                                                                                                                                                                       | New opaque C API and explicit [symbol exports](https://github.com/containers/crun/blob/1.31/libcrun.lds). Pin headers and library together. [LGPL-2.1-or-later](https://github.com/containers/crun/blob/1.31/src/libcrun/libcrun.h#L1-L17).                                                                              |
| [Youki 0.8.0](https://github.com/youki-dev/youki/releases/tag/v0.8.0) and its [Rust libcontainer](https://github.com/youki-dev/youki/blob/v0.8.0/crates/libcontainer/Cargo.toml) | Detached CLI or isolated Rust launcher. The [CLI](https://github.com/youki-dev/youki/blob/v0.8.0/crates/youki/src/commands/run.rs) uses the crate. Its [init builder](https://github.com/youki-dev/youki/blob/v0.8.0/crates/libcontainer/src/container/init_builder.rs) still reads `config.json` and sets up isolation. Measure CLI and embedding separately. | Apache-2.0. Rootless support, GNU and musl binaries for both architectures. Crate defaults include systemd, cgroups v1/v2 and libseccomp. Pre-1.0 API, active development and breaking changes in 0.8. Pin features and retest upgrades.                                                                                 |
| [runc 1.6.0](https://github.com/opencontainers/runc/releases/tag/v1.6.0)                                                                                                         | Mature rootless OCI reference point with detached execution. Its [Go libcontainer](https://github.com/opencontainers/runc/blob/v1.6.0/libcontainer/README.md) uses a second-stage init and re-exec. A Go bridge adds little appeal to a Rust supervisor.                                                                                                       | Apache-2.0, [signed binaries, audit and rootless guidance](https://github.com/opencontainers/runc/blob/v1.6.0/README.md). Useful independent comparator if a crun-specific limitation emerges.                                                                                                                           |
| [containerd 2.4.3](https://github.com/containerd/containerd/releases/tag/v2.4.3)                                                                                                 | A shared daemon plus persistent [runtime v2 shims](https://github.com/containerd/containerd/blob/v2.4.3/docs/runtime-v2.md) provides adoption and I/O. Shims can group tasks. Measure both fixed and per-group costs.                                                                                                                                          | Apache-2.0. Mature lifecycle and snapshot APIs, [rootless setup](https://github.com/containerd/containerd/blob/v2.4.3/docs/rootless.md) typically uses RootlessKit. Another image and snapshot lifecycle to reconcile with Tako retention.                                                                               |
| [Podman 6.2.1](https://github.com/podman-container-tools/podman/releases/tag/v6.2.1)                                                                                             | Existing feature baseline. Consolidating CLI observers or using a socket-activated service can reduce process churn. Include monitors, network helpers and any API service in memory totals.                                                                                                                                                                   | Apache-2.0. Already handles rootless image storage, networks, secrets, volumes and health. Its [API socket](https://github.com/podman-container-tools/podman/blob/v6.2.1/docs/source/markdown/podman-system-service.1.md#security) grants the service user's full engine authority. Keep it private even in a benchmark. |

## Why start with the CLI

[crun's run command](https://github.com/containers/crun/blob/1.31/src/run.c)
passes the request to `libcrun_container_run`. The [implementation](https://github.com/containers/crun/blob/1.31/src/libcrun/container.c#L3429-L3590)
forks for detached runs and writes the configuration to runtime state even
when the input came from memory. FFI still pays for OCI parsing, namespace
setup, mounts, resource limits and the application exec. A fresh FFI helper
per launch still pays for executable loading. Revisit a persistent launcher
only if profiling attributes material p95 latency to work it can actually
remove. Compare end-to-end costs including IPC and idle PSS.

The [1.31 release](https://github.com/containers/crun/releases/tag/1.31)
introduced the public C interface. In the Debian amd64 test fixture's
`crun 1.21-1` package, `nm -g --defined-only` on `libcrun.a` showed
`libcrun_container_run` but no `libcrun_context_new`. The 1.31 public
interface cannot link against that archive. A comparable FFI trial needs
a matched build with that API. Avoid mirroring private C layouts in Rust.
Use opaque handles and the library's error and ownership functions.
Keep process creation in a single-threaded launcher, separate from the
runtime supervisor and proxy. The C code changes signal handling and
forks. Youki also [clones processes and runs child callbacks](https://github.com/youki-dev/youki/blob/v0.8.0/crates/libcontainer/src/process/fork.rs).
Rust does not make arbitrary post-fork work safe in a multithreaded process.

## Requirements for a fair trial

1. **Separate engine and polling costs.** At [the baseline commit](https://github.com/tako-sh/tako/blob/0040dd9fccaa4a0555aaabec2532eeebe06de546/tako-compose/src/detached.rs#L158-L293),
   Tako creates and starts a container separately and runs `podman wait`
   and `podman logs --follow`. The [readiness loop](https://github.com/tako-sh/tako/blob/0040dd9fccaa4a0555aaabec2532eeebe06de546/tako-server/src/instances/spawner/mod.rs#L324-L360)
   sleeps 100 ms after a miss. Compare the original, the same engine with
   faster readiness, and a version with consolidated observation. Keep
   log delivery, exit detection and isolation equivalent. Report partial
   controls separately. Pair Podman and direct crun on the same runtime
   build before comparing different versions.
2. **Measure the same workload.** Use the same application binary for native
   and container runs. Keep CPU, memory and process limits, writable layer,
   network path, UID mapping and health contract identical across runtimes.
   Report any exceptions. Separate first request, application readiness,
   detection lag and teardown. Distinguish warm cache wake-up from cold cache
   startup. Published `/bin/true` lifecycle timings cannot establish these
   numbers. Measure shared PSS, incremental PSS, cgroup memory and kernel
   costs separately. Avoid double counting. An OCI [created container](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/runtime.md#lifecycle)
   already holds resources and a Linux PID. Charge these to idle usage and
   release them at scale-to-zero.
3. **Make the bundle a trust boundary.** [crun assumes a trusted config and
   an untrusted rootfs](https://github.com/containers/crun/blob/1.31/SECURITY.md#security-scope).
   Generate the OCI config from validated service fields. Deny arbitrary
   hooks, host paths, devices, annotations and inherited descriptors. Use
   private, volatile bundle and state directories, including crun's copy
   of the environment. Restrict runtime IPC by socket permissions, peer
   credentials and generation identity. Never mount it into apps. Preserve
   [Tako's authorization, retained-layer and SDK contracts](PROTOCOL.md).
4. **Prove rootless parity.** Require isolated user, PID, mount, IPC, UTS and
   network namespaces, delegated cgroups v2 with effective limits, seccomp,
   restricted capabilities and no new privileges. Test actual mapped
   ownership for shared data, app data, named volumes and socket access.
   [crun's group annotation](https://github.com/containers/crun/blob/1.31/crun.1.md#runocikeep_original_groups1)
   preserves _all_ inherited supplementary groups. Constrain the launcher
   to required groups and test negative access. Verify [Youki's group
   handling](https://github.com/youki-dev/youki/blob/v0.8.0/crates/libcontainer/src/process/init/process.rs#L805-L864)
   separately. A successful start alone proves none of these properties.
5. **Test loss of either manager.** Keep workloads outside both service
   cgroups. A subreaper can collect its children while alive. After a
   supervisor crash, a replacement can observe an adopted process via pidfd
   but cannot recover a non-child's exit code with [waitid](https://man7.org/linux/man-pages/man2/waitpid.2.html).
   Test independent exit recording, log continuity and idempotent cleanup.
   Treat [crun's pidfd receiver](https://github.com/containers/crun/blob/1.31/crun.1.md#runocipidfd_receiverpath)
   as experimental. Verify generation, start time and cgroup membership
   before adopting or signaling a process. A PID file alone is insufficient.

## Packaging and provenance

The [Ubuntu 26.04 base package](https://packages.ubuntu.com/resolute/crun)
listed crun 1.21-1ubuntu3 and its [amd64 file list](https://packages.ubuntu.com/resolute/amd64/crun/filelist)
included `libcrun.a`. [AlmaLinux 10 AppStream](https://repo.almalinux.org/almalinux/10/AppStream/x86_64/os/Packages/)
listed crun 1.30.1-2.el10_2. Check distro security backports and probe the
required features on each architecture. In particular, crun 1.31 includes
read-only mount and rootless cgroup fixes. A version string alone cannot
establish patch coverage. Prefer a supported patched system package. If
shipping binaries, pin digests and signing keys independently, track security
updates, include notices and satisfy corresponding-source obligations.
Review LGPL replacement and relinking requirements before linking libcrun
into a distributed launcher, especially for static builds.

The following x86-64 test artifacts were verified without executing them.
Sizes are executable bytes on disk, unrelated to measured idle memory.

| Artifact                                                                                                      |     Bytes | Executable SHA-256                                                 |
| ------------------------------------------------------------------------------------------------------------- | --------: | ------------------------------------------------------------------ |
| [crun 1.31 Linux amd64](https://github.com/containers/crun/releases/tag/1.31), static, standard systemd build | 3,826,216 | `8cacae171bb0e5f9e275adac2eeb2c6ec8c69fdedff7b008eadd8cdd25b0d349` |
| [Youki 0.8.0 x86_64 musl](https://github.com/youki-dev/youki/releases/tag/v0.8.0), static PIE                 | 8,684,760 | `e101875d5181e7ea439ec2d416e7b5d5c909c146bef4788f2e0dc7203ed562f9` |

crun matched the GitHub release digest and upstream `CHECKSUMS`. Both
detached signatures verified against the [tag's keyring](https://github.com/containers/crun/blob/1.31/crun.keyring)
with fingerprint `C2428CD75720FACDCF76B6EA17DE5ECB75A1100E`. The Youki tarball
matched the [release API](https://api.github.com/repos/youki-dev/youki/releases/tags/v0.8.0)
digest `e3ec521c90b4885b8e9a32494d98cf95e742957a6f010bccac78090ed69186ca`
before extraction. That release had no separate signature assets. These
checks depend on upstream GitHub provenance.
