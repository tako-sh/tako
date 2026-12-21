# Rootless network smoke tests

Run these probes on a disposable Linux test server as an ordinary account. They create an isolated network namespace for the bridges. No Docker Engine, Podman or external network is needed during the test.

## Prerequisites

- Bun, util-linux with `unshare --map-auto`, iproute2, nftables, Netavark and Aardvark DNS. Debian packages the last two under `/usr/lib/podman`.
- For direct containers, install crun and the distribution's `newuidmap` and `newgidmap` helpers. Configure subordinate UIDs and GIDs for the account. Use a working systemd user session with cgroup v2 CPU, memory and PID delegation. User and network namespaces must be permitted by host policy.
- Build the trusted [Go fixture](../workloads/README.md) for the server's architecture on a build host. Transfer the resulting `go-oci` layout and preserve the relative paths of `launch.ts`, `linux.ts`, `archive.ts`, `network/probe.ts` and `network/crun_probe.ts`. The server needs no Go toolchain.

From the repository root on a Linux build host that also meets the runtime prerequisites, run

```sh
out=$(mktemp -d)
benchmarks/runtime/workloads/build-go.sh "$out"
bun benchmarks/runtime/network/probe.ts
bun benchmarks/runtime/network/crun_probe.ts "$out/go-oci"
```

Set `TAKO_BENCH_CRUN` to the absolute path of a trusted crun executable to override the system version. The layout check validates the structure, platform and digests of the single-file scratch fixture. Use only a layout from a trusted build.

## Checks

The network-only probe configures three independent endpoints. Each bridge has its own `web` alias. The probe checks the address served on each network, same-network TCP connectivity and cross-network denial.

The direct crun probe runs those checks and launches three copies of the verified Go image. The owner namespace sends HTTP requests directly to each task address. There is no host port publishing.

| Task          | Address      | Expected response                                                                           |
| ------------- | ------------ | ------------------------------------------------------------------------------------------- |
| Backend       | `10.120.1.2` | HTTP 200 with body `ok`                                                                     |
| Peer          | `10.120.1.3` | Fetches `http://web:3000/` through the first bridge's DNS and returns `ok`                  |
| Isolated peer | `10.120.2.2` | Fetching the backend by literal IP fails, producing HTTP 502 with a dial failure or timeout |

The successful peer request is repeated after the denial. Each task has a read-only scratch root, its own resolver file, the benchmark seccomp policy, empty capabilities and no host data mounts. The probe checks process exit through pidfds, container state deletion and removal of bridge links. A successful run ends with a `PASS` line.

The launcher maps the service account to root in an outer user namespace. Each crun task has its own nested user namespace and runs as UID and GID 1000 there. The three processes map to distinct subordinate IDs 1, 2 and 3 in the outer namespace. These IDs are fixed for this isolated test and can overlap other runs by the same user. A production allocator would have to reserve IDs across deployments and reconcile ownership with persistent data.

## Functional result

Both probes passed in a Debian 13 x86-64 guest with 2 emulated CPUs, 1 GiB RAM, Bun 1.4, Netavark 1.14.0 and Aardvark DNS 1.14.0. The isolated peer timed out against the backend while the authorized peer returned `ok` before and after the timeout. The direct probe ran under a non-root account. A second [clean guest run](../results/debian-clean-tests.txt) passed without Docker, Podman or conmon installed.

These checks cover ephemeral networking with trusted fixtures. They omit production storage and volume permissions, arbitrary images, the external uplink, private WireGuard routing, runtime adoption and recovery after a forced probe exit. Per-command times are diagnostic only. See [production runtime operations](../../../RUNTIME.md#operations) for installed host requirements.
