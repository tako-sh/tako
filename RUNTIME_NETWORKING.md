# Rootless networking for a direct OCI runtime

Research against [PR #291 at 0040dd9f](https://github.com/tako-sh/tako/tree/0040dd9fccaa4a0555aaabec2532eeebe06de546). The production backend still uses Podman.

**Recommendation.** Prototype Netavark and Aardvark DNS directly in one dedicated rootless network namespace per server. Give every running task its own network namespace and veth attachments. Share the uplink and a bounded TCP forwarding service across tasks. This preserves the current bridge model and avoids a forwarding process per HTTP replica. The Debian probe below demonstrates scoped DNS and bridge isolation. It does not establish startup cost, complete security or production readiness.

## What worked

Run [the probe](benchmarks/runtime/network/probe.py) as a normal user on Linux with Python 3.12+, util-linux, iproute2, nftables, Netavark and Aardvark DNS. The user must be able to create user and network namespaces. A systemd host also needs a working user session for Aardvark's scope.

```sh
python3 benchmarks/runtime/network/probe.py
```

The probe passed in a Debian 13 x86-64 guest with 2 vCPUs, 1 GiB RAM, Python 3.13, Netavark 1.14.0-2 and Aardvark DNS 1.14.0-3. It ran under the unprivileged service account, without external connectivity. It invoked neither Podman nor Docker. The guest also contained Podman for comparison tests, so this run does not verify a clean installation.

- One mapped UID owned the isolated network namespace and three independently pinned endpoint namespaces. No host network interfaces were modified.
- Two bridges each had a `web` alias. UDP A queries in each network returned its own address. A peer could connect over TCP on the same bridge. A task on the other bridge could not.
- Teardown used the original setup documents in reverse order. Only loopback remained in the owner namespace.

The probe times individual commands for diagnosis. QEMU software emulation makes those times unsuitable for predicting VPS performance. This test excludes OCI launch, subordinate ID maps, the external uplink, real Compose rollouts, private service routing and restart recovery.

## What the runtime has to supply

The [OCI Linux namespace contract](https://github.com/opencontainers/runtime-spec/blob/v1.2.1/config-linux.md#namespaces) lets crun join an existing network namespace. It does not allocate addresses, attach bridges, publish ports or maintain DNS. Replacing Podman requires explicit ownership of those operations.

1. **Prepare the owner.** Start a small, independently supervised, unprivileged namespace owner with the approved subordinate UID and GID mappings. Use a private mount namespace and a private, per-boot directory. Pin the user and network namespaces across proxy and runtime replacement. Keep namespace operations in a single-threaded launcher. Neither the proxy nor an application should receive authority to configure the owner network.
2. **Prepare the deployment.** Derive managed network names and IDs from the authenticated app and environment, persistent project identity and network key. Store the normalized network fingerprint. Reserve non-overlapping subnets, gateways and Linux bridge names. Exclude the uplink, private gateway, host routes, mesh and all live or reserved networks. Detect truncated-name collisions and reject mismatched ownership. Reserve IP capacity for simultaneous old and new generations. Persist definitions for sleeping apps without retaining their task namespaces, processes or forwarding sockets.
3. **Attach per task.** Allocate an IP lease per attachment. Create an empty network namespace, pin it, and journal the exact setup document before invoking Netavark in the owner namespace. Use runtime-generated IDs and validated service names and aliases. Verify returned interfaces, subnets and DNS addresses. Mount generated resolver and hosts files safely into the task. Give crun the pinned network namespace. Drop networking capabilities including `NET_ADMIN` and `NET_RAW` in the workload. Keep namespace handles, privileged sockets and owner state out of the task.
4. **Admit and drain.** Publish only an approved HTTP endpoint. Preserve [health checks](PROTOCOL.md#health-probes), dependency gates, replica slots, rolling replacement and rollback in [the orchestrator](tako-compose/src/rollout.rs). Bind endpoints to immutable task generations. Stop new traffic before draining, then stop the task, remove its forwarding entry, tear down the network while its namespace still exists, release its lease and finally unpin the namespace. Never recycle an address while an old route or connection pool can still target it.

### Netavark interface

The [CLI contract](https://github.com/containers/netavark/blob/v1.16.1/docs/netavark.1.md) reads JSON on stdin. Use fixed absolute paths, a scrubbed environment and a runtime-only configuration directory. Run these commands **inside the isolated owner network namespace**. The task namespace path must come from a pinned descriptor or a protected mount.

```sh
"$netavark" --rootless=true --firewall-driver=nftables --config "$state" \
  --aardvark-binary "$aardvark" setup "$task_ns" < "$request"
"$netavark" --rootless=true --firewall-driver=nftables --config "$state" \
  --aardvark-binary "$aardvark" teardown "$task_ns" < "$request"
```

The probe contains a working request. [1.14](https://github.com/containers/netavark/blob/v1.14.0/src/network/types.rs#L64-L123) and [1.16](https://github.com/containers/netavark/blob/v1.16.1/src/network/types.rs#L64-L123) use maps for `networks` and `network_info`. [2.1](https://github.com/containers/netavark/blob/v2.1.0/src/network/types.rs#L113-L155) also accepts the map through a custom deserializer. Use explicit interface names and tested route metrics because map iteration does not define a primary network. [Host-local IPAM](https://github.com/containers/netavark/blob/v1.16.1/src/network/core_utils.rs#L63-L125) expects caller-assigned `static_ips` in subnet order. Check cardinality before launching. Omit `port_mappings` when the shared forwarder connects directly to the task address.

Use the packaged executables first. The JSON interface is version-sensitive. Test setup, lookup, failure and teardown against each supported package pair. Embedding Netavark or replacing it with [rtnetlink](https://docs.rs/rtnetlink/) would require owning compatibility with firewall, bridge and DNS behavior. Profile setup and teardown on native hardware before considering that trade.

### DNS, Compose and private services

- Preserve the [validated model](tako-compose/src/validation.rs) and [production mapping](tako-compose/src/podman.rs). Project bridges require IPv4, allow additional IPv6, support internal networks and multiple attachments, and retain the service name and explicit aliases across replicas. Preserve hostname, extra hosts, DNS search and options. Continue rejecting host networking, arbitrary external networks, custom IPAM and attachable networks. Keep standalone HTTP, hooks and workers on their own [app-scoped bridge](tako-compose/src/native_network.rs) with project DNS disabled.
- Set isolation on every routed bridge. The [bridge driver](https://github.com/containers/netavark/blob/v1.16.1/src/network/bridge.rs#L284-L297) skips firewall setup for internal bridges. Test internal-only and mixed attachments explicitly. Enforce ingress to owner services, source-address checks and isolation independently of link naming or DNS.
- Aardvark can serve all project networks in the owner namespace. [Lookup](https://github.com/containers/aardvark-dns/blob/v2.1.0/src/backend/mod.rs#L60-L112) uses requester IP membership and falls back to the receiving network for unknown sources. Restrict DNS to valid interfaces and addresses. Provide the private gateway as the managed upstream via `dns_servers`. [Forwarding](https://github.com/containers/aardvark-dns/blob/v1.16.0/src/dns/coredns.rs#L209-L242) suppresses external lookups for internal-only clients. Test aliases, multi-network membership, duplicate aliases, internal DNS, TCP fallback, dual stack and negative responses. Explicitly preflight the DNS executable because [Netavark can warn and continue when it is missing](https://github.com/containers/netavark/blob/v2.1.0/src/commands/setup.rs#L132-L163).
- Preserve the separate, deterministic, internal IPv4 service bridge with Aardvark disabled. Install and verify [the relay's bridge and inet filters](tako-compose/src/native_relay.py) before attaching tasks. Permit only DNS over UDP/TCP 53 and HTTP over TCP 80 to the gateway, plus local DNS forwarding. Block peer switching and routing through this bridge. Preserve its subnet mapping and account for its /24 capacity during overlapping rollouts.
- Replace `podman unshare --rootless-netns` with the owner launcher. Keep the relay independent of proxy lifetime. Preserve the existing protected Unix sockets from the relay to [the DNS agent](tako-server/src/native_services/dns.rs) and [private HTTP proxy](tako-server/src/native_proxy.rs). Private `.tako` answers use the gateway and live placements. Private misses must never reach public DNS. The host retains WireGuard keys, membership, revocation, placement leases and [signed invocation checks](PROTOCOL.md#network-primitives). Never treat a bridge address as caller authority or route raw workload traffic into the management mesh.

### Uplink and private HTTP ingress

Use one host-side uplink for the owner namespace. [slirp4netns](https://github.com/rootless-containers/slirp4netns/blob/v1.3.3/slirp4netns.1.md) supports an existing namespace, a readiness FD and `--disable-host-loopback`. [pasta](https://passt.top/passt/about/#pasta) can attach using `--userns`, `--netns` and `--config-net`. Disable automatic forwarding in both directions with `-t none -u none -T none -U none` and disable gateway remapping with `--no-map-gw`. Verify the packaged options. Test outbound DNS, HTTP, MTU, blocked host loopback, host service addresses and WireGuard destinations. A user-mode uplink opens host sockets, so mesh access must be explicitly denied before it can inherit the host's routing identity.

For arbitrary images, preserve TCP and private `127.0.0.1` publishing. Bind the listener on the host and transfer the descriptor over authenticated runtime IPC to one bounded forwarder inside the owner namespace. Its outbound sockets reach approved task IPs and ports. Retain the listener across proxy replacement, enforce backpressure and support half-close and WebSockets. Do not expose a general dial service to apps. Measure this extra hop and its idle PSS.

For SDK HTTP, a generation-specific Unix listener could remove the forwarding hop. It requires SDK and proxy changes, safe path ownership, token-authenticated readiness, stale-socket rejection and handover tests. Keep TCP available for Compose peers and existing SDK images. Never reuse the [app's internal RPC socket](PROTOCOL.md#process-bootstrap) or the runtime control socket as an HTTP backend.

## Recovery and release gates

[Netavark starts or signals Aardvark](https://github.com/containers/netavark/blob/v2.1.0/src/dns/aardvark.rs#L112-L227) using shared configuration, a PID file and SIGHUP. It can use a systemd user scope. Serialize mutations and protect that directory. Validate helper process identity, boot ID and network namespace before reusing state. A PID alone can be stale. Probe actual DNS after a restart.

Keep an atomic version-`0` operation journal outside app mounts. Reconcile the owner namespace, task IDs, process start times, cgroups, namespace identities, leases, listeners, DNS and firewall policy before admitting traffic. Adopt healthy tasks and retain their ports. Fence uncertain endpoints. A failed setup can leave partial state. Do not blindly replay setup or teardown against a reused name. Exercise crashes between each step, loss of each shared helper, proxy and runtime restarts, full reboot and simultaneous cold starts. On reboot rebuild ephemeral resources from durable records. Protect old volume ownership and rollback during migration. Keep migration tooling separate.

### Distribution checks

Inspected amd64 package metadata and file locations, including direct dependencies. Neither network helper requires the Podman package. Paths containing `podman` are distro layout. Install nftables explicitly.

| Platform | Netavark and Aardvark DNS | Helper directory | Uplink candidates |
| --- | --- | --- | --- |
| [Debian 13](https://packages.debian.org/trixie/netavark) | 1.14.0-2 and 1.14.0-3 | `/usr/lib/podman` | slirp4netns 1.2.1, passt 20250503 |
| [Ubuntu 26.04](https://archive.ubuntu.com/ubuntu/dists/resolute/universe/binary-amd64/) | 1.16.1-3.1 and 1.16.0-3 | `/usr/lib/podman` | slirp4netns 1.3.3, passt 20260120 |
| [AlmaLinux 10](https://repo.almalinux.org/almalinux/10/AppStream/x86_64/os/Packages/) | 2.1.0-1.el10 for both | `/usr/libexec/podman` | slirp4netns 1.3.4, passt 20260728 |

Ubuntu's [AppArmor package](https://archive.ubuntu.com/ubuntu/pool/main/a/apparmor/) supplies executable-specific `userns` rules for crun and Podman. A Tako launcher creating its own namespace needs its own verified policy. Keep the [existing slirp4netns selection](scripts/server-installer/50-dependencies.sh) until [pasta signal handling](https://bugs.launchpad.net/bugs/2154379) is tested under the actual launcher profile. Verify enforcing SELinux on AlmaLinux, including service transitions, socket permissions and mount labels. Do not disable either security mechanism.

Before cutover, require clean Ubuntu and AlmaLinux installs without engine packages, native amd64 and ARM64 tests where available, the existing private-service and Compose end-to-end tests, and measurements of namespace, setup, DNS readiness, forwarding, teardown, idle memory and reclaimed resources at 1, 10 and 50 apps. No per-app network sandbox should remain solely to reduce measured cold starts.
