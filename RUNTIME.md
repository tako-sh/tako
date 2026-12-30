# Production runtime

Tako builds on the client or in CI. On Linux, the server sends verified
image references and service settings to the [Tako OCI service](tako-oci/src/daemon.rs).
The service constructs a private bundle and launches it with [tako-run](tako-run/README.md). An HTTP
application is a one-service deployment. A worker uses the same image with
its own command and lifetime. Compose adds service dependencies, replicas,
aliases, update order and persistent volume names. Local development and
`tako preview` keep their existing tools.

The installer ships tako-run beside the server. A single-threaded helper
starts tasks directly in a delegated subtree under the namespace anchor.
The runtime consumes the resolved credentials, resource limits, mount
restrictions and seccomp policy. See the [runtime guide](tako-run/README.md#installation-and-upgrades)
for host requirements and live upgrades.

## Who owns a running application

| Process                       | Responsibility                                                                     |
| ----------------------------- | ---------------------------------------------------------------------------------- |
| `tako-server`                 | Authorization, rollout, routing, readiness, scale decisions and SDK listeners      |
| `tako-runtime runtime`         | Task records, launch, pidfds, health checks, restart policy, logs and image leases |
| `tako-runtime runtime-network` | Rootless uplink and host loopback port reservations                                |
| `tako-runtime-anchor.service` | Holds the mapped user, mount and network namespaces open                           |
| Per-task user scope           | Application process and delegated CPU, memory and PID limits                       |
| Transient job unit            | Foreground launch and exit recording for one-shot commands                         |

The systemd user manager runs as the service account with lingering enabled.
The proxy neither owns the workload scopes nor enters their namespaces.
The [control socket](PROTOCOL.md#production-image-releases) lives under
`$XDG_RUNTIME_DIR/tako-oci`. Both peers check the connecting UID. The runtime
requires a subordinate ID mapping and refuses to run as host root.

Task records, SDK tokens, mounts and named pipes are private to one boot.
The runtime loads its records before accepting requests. It reopens pidfds
after checking task and cgroup identity, rejoins existing networks and
restarts observers. Stop intent persists across a supervisor crash. An
unverifiable task is quarantined, its name remains reserved and image
collection stops while recovery is incomplete. Investigate the user journal
before attempting manual recovery. Never delete a live bundle or namespace.

HTTP readiness runs immediately and backs off while the app starts. SDK
readiness also requires the expected token. Losing a log or wait observer
does not terminate a workload. Each output stream uses a bounded disk ring
with a default capacity of 10 MiB. A noisy application can block if the
supervisor is unavailable long enough to fill its pipe.

## Storage and isolation

The private release store deduplicates compressed distribution bytes. The
upload protocol advertises reusable layers from the authorized deployment's
history and its current peer cache. Release-local hard links pin the bytes
needed to restore uploaded images.

### Image distribution

The CLI sends each target its platform's build during deployment. A later
joiner can fetch current network-wide builds from an owner or another warm
peer over WireGuard. Explicit server lists opt that release out. The agent
compares the committed catalog with local pins and downloads one missing
image at a time. It drops disposable cache pins below 15% free disk space
and resumes downloads at 20%. See [the transfer protocol](PROTOCOL.md#production-image-releases).

This keeps a 512 MiB upload out of the 4 MiB Raft catalog. A snapshot
identifies releases but cannot restore their layers. Existing deployments
can restart from their retained archives during a partition. A new server
needs a reachable copy or a fresh build. Warming a cache grants no placement
or rollback rights. Database and KV backups have separate recovery paths.

### Prepared images

Prepared images and named volumes live under the service account’s
`~/.local/share/tako-runtime`. Bundled images can be reconstituted from
retained layers. For registry releases, transient systemd user units run Skopeo as the
service account so it uses the account’s trust policy and authentication
files. The runtime validates the downloaded bytes before extraction and
retains an immutable release identity. Missing mutable references require operator
recovery. A missing digest-pinned registry image may require registry access.

The runtime validates the platform, descriptors, diff IDs and layer entries.
A confined umoci process materializes the image. Replicas of the same image
share its immutable lower tree. Each gets a writable OverlayFS layer and
private PID, mount, IPC, UTS, cgroup and network namespaces. Workloads share
the service account's rootless UID/GID mapping. Isolation also depends on
the mount allowlist, capability restrictions, seccomp and network policy.
Do not treat the service account as a tenant login.

For an image with a production install command, a one-shot task runs before
activation. Only this task mounts a package download cache, scoped to the
application, environment and container user. The cache expires after 30 days
of inactivity. The task receives no app secrets, SDK socket or app data.
On success, the runtime unmounts the task's filesystem and publishes its
OverlayFS upper directory as an immutable lower layer for the release hook,
HTTP replicas and workers. Each consumer still has its own writable layer.
An active installation can be rebuilt if it disappears. Rollback runs the
installation again, so a cold cache can require package registry access.
Retained releases alone do not keep installed dependencies on disk.

Netavark configures private bridges and nftables rules. Aardvark provides
service discovery. Each leased IPv4 address determines a locally administered
unicast MAC address. Replacements that reuse the IP keep the same MAC so
cached ARP and IPv6 neighbor entries still reach the replacement while other
replicas keep the bridge alive. Published ports bind to host loopback. The slirp4netns
uplink disables host-loopback access and provides IPv4 egress. Bridge IPv6
does not provide external IPv6 connectivity. The private service relay
retains the existing application authorization checks. Only selected data
and application-scoped SDK paths appear in a workload. The runtime socket
and other applications’ secrets are never mounted.

## Operations

Legacy Podman installations are not migrated. Reset or replace them with a fresh
installation using the [generated installer](scripts/install-tako-server.sh). It
requires Linux with cgroup v2, systemd user services, subordinate IDs, rootless
overlay mounts, nftables and TUN. The installer checks dependencies
and provisions the namespace helpers. Run the following as the service user
with its systemd session environment.

```sh
tako-runtime runtime-ctl check
tako-runtime runtime-ctl list
tako-runtime runtime-ctl backend
systemctl --user status tako-runtime-anchor tako-runtime-network tako-runtime
journalctl --user -u tako-runtime -u tako-runtime-network
```

The server sends a typed create request for HTTP containers, release hooks,
workflow workers and Compose services. The daemon checks the request before
allocating a task. Environment values and mounted files travel separately.
The installer checks for a compatible controller before handing off the proxy.
If the running controller cannot accept these requests, the installer restarts
only that user unit and checks it again. Rollback restores the previous binary,
saved companion files and unit definitions before checking the controller.

Use the normal server upgrade command for graceful proxy handover. A full
proxy stop/start or crash temporarily removes its listener. The network owner retains
published listeners and established TCP sessions across controller restarts.
A connection still being opened can require a retry. Restarting the network
owner itself closes its sessions. Loss of the
namespace anchor requires cold recovery. A host reboot creates fresh
processes from committed release state. Persist application data in named
volumes or approved data mounts. Container writable layers are disposable.

See the [runtime measurements](BENCHMARKS.md#tako-runtime-measurements-and-migration-decision)
and [benchmark reproduction guide](benchmarks/runtime/README.md).
