# Tako Server

The Linux installer configures systemd. `tako-agent` orchestrates the node,
`tako-proxy` accepts HTTP and TLS on activated sockets, and `tako-runtime`
manages rootless OCI tasks. The agent can restart independently. Pingora
keeps the last admitted routing table in memory and reconnects to the
agent over a private Unix socket. A cold service needs the agent to wake.
A proxy reload passes the listening descriptors to its successor and
starts draining only after the new process reports ready.

`tako-network` handles privileged WireGuard operations on demand. A
separate unprivileged network agent maintains time-limited access grants
independently of deployments. The root-owned `tako-provision` helper is
socket activated. Install or replace host helpers
explicitly with the administrator installer.

## Updates

Run `tako network server upgrade` to roll out a signed release. The CLI
requires access to the entire network, even for a single target. It locks
the members, checks their health and membership, and waits for recovery
between nodes. `--allow-breaking` approves a breaking Server update.
Database major versions are outside this process.

`tako-updater` runs as a separate OS user. It verifies both signatures
and the archive digest, stages the release in `/var/lib/tako-updater`,
then atomically switches `current`. Only changed components are restarted.
The old release stays available in `previous`. A failed activation rolls
back. A pending journal at boot restores the old pointer before startup.
Inspect `journalctl -u 'tako-updater*'` after a failed update.

Opt in on each server with a root-owned `/etc/tako/updates.json`.

```json
{"automatic":true,"window_utc":[2,5]}
```

The hourly timer admits signed, explicitly safe stable patches within
the UTC hours [2,5) in this example. Use `"pin":"1.2.3"` to hold a specific
version. Development releases never qualify. A network-wide Raft turn
serializes updates, including on networks without JetStream. Every member
must report healthy before a switch. The local updater retains the lock
through verification and rollback. A failed switch suspends the signed
release across architectures until a newer patch is available. An operator
can retry through the CLI. Both paths work independently of Tako Platform.

For maintainers, the Release workflow defaults to a development build.
A manual dispatch on a verified master build accepts `server_version` in
`X.Y.Z` form and `server_change` set to `stable`, `safe-patch` or `breaking`.
Select `safe-patch` only after verifying mixed-version operation and rollback.
Both Linux archives carry the same classification under the signed manifest.
Only `safe-patch` publishes `patch-X.Y-` aliases for the archives, manifest
and signatures. Ordinary builds leave these assets on the `latest` release.
Use a new version for a corrected patch. A different manifest with the same
version cannot restart a suspended rollout.

## Responsibilities

- Start/stop/manage app instances.
- Maintain route table and app load balancers.
- Terminate HTTP/HTTPS traffic and proxy upstream.
- Redirect HTTP traffic to HTTPS (except ACME challenge checks).
- Serve static files from opened descriptors, rejecting symlinks in the public file path, including directory indexes.
- Bound response compression to 256 KiB per response and 32 concurrent responses; larger responses pass through without proxy compression.
- Admit at most 16 concurrent image requests before loading their sources.
- Cache small, explicitly shared public `GET` responses and reuse them for `HEAD`. The proxy requires a known length up to 256 KiB and a positive `s-maxage` or `public, max-age`. See [HTTP response cache](../website/docs/how-tako-works.md#http-response-cache).
- Perform health probing using `Host: <app>.tako` + `/status` against each app instance.
- Perform active health probing.
- Serve management commands over Unix socket.
- Report per-build runtime status (multiple concurrently running builds during rollout).
- Validate on-demand deploy startup when the desired instance count is `0` before finalizing idle state.
- Validate app ids, release ids, and deploy paths at the management socket boundary.
- Persist app runtime registration (config/routes + release metadata) to redb and restore it on restart.
- Merge release variables with the app’s decrypted secrets at process startup. SDKs consume secret names, the internal token and service bindings from `TAKO_BOOTSTRAP_DATA`. For metadata larger than 60 KiB in a container, this variable holds `file:/run/tako-bootstrap.json` and the SDK reads the read-only mount.
- Reconcile network broker placement through Raft. Run each NATS replica as a private OCI service. KV, workflows and channel replay have separate JetStream accounts and storage budgets.
- Back up SQL databases and KV stores to private S3-compatible storage as encrypted snapshots and restore the latest confirmed backup.
- Serve durable channel pub-sub over shared WebSockets at `/_tako/channels/ws`, dedicated WebSockets at `/_tako/channels/ws/<name>`, and SSE at `/_tako/channels/sse/<name>`, with bounded replay history per project environment on JetStream.
- Serve public optimized WebP image URLs under `/_tako/image`, with optional AVIF when configured, request guardrails, short-lived source caching, queued transforms in isolated OCI workers, same-key in-flight dedupe, and a pruned origin disk cache for successful variants.
- Persist server upgrade mode in redb and reject mutating commands while upgrading.
- Use a single-owner durable upgrade lock so only one upgrade controller can enter upgrading mode at a time.
- Expose `server_info`, `enter_upgrading`, and `exit_upgrading` management commands for upgrade orchestration.
- Serve signed remote management through native pinned HTTPS and the private native-network listener.
- Hand off activated listening sockets to a ready proxy on SIGHUP and drain existing connections.

## System services

Use the rootless OCI runtime for long-running infrastructure. The host owns startup, networking, routing and service supervision. The built-in [PostgreSQL writer](../tako-db/src/postgres/system.rs) and [NATS replica](../tako-broker/src/process/unit.rs) each own a persistent volume. Keep credentials out of image references, arguments and service labels.

On a server handoff, reuse a healthy container with the expected image, configuration and volume. Pull the new image before replacing a running service. Allow up to 90 seconds for PostgreSQL fast shutdown (`SIGINT`) or NATS shutdown (`SIGTERM`). A missing broker peer alone must never trigger replacement of the remaining voters.

The optional [three-host PostgreSQL profile](../scripts/postgres-ha/README.md) runs PostgreSQL with Patroni, etcd and HAProxy in separate containers per host. The rootless runtime manages all three and reports health and usage. Tako connects through the local writer router.

The proxy verifies URLs, reads sources and caches responses. The first transform pulls the pinned base in `tako-images/worker.image` if necessary. The runtime launches the signed `tako-image-worker` from the release as a non-root OCI task with a read-only filesystem and no network. A private Unix socket carries only framed bytes, options and limits. Up to two workers handle requests. They exit when the proxy disconnects or the pool reaps them after five idle minutes. Replacing the executable retires old workers at the next checkout.

## Routing policy

Connection memory: the pinned Pingora core releases empty L4 read buffers on an
idle read while retaining 64 KiB transfer reads. It also releases completed
HTTP/1 upload buffers before long streaming responses finish, preserving retry
data and pipelined bytes. See [the dependency patch](../vendor/README.md) for
scope, pool bounds and tests. This does not enable TLS handshake offloading.

- Deploy commands must include at least one non-empty route.
- No implicit catch-all/no-routes mode is supported.

## Key Runtime Paths

- Socket: `/var/run/tako/tako.sock`
- Public HTTP/HTTPS: `--http-port` and `--https-port` (defaults: `80` and `443`)
- Remote management: pinned HTTPS on the configured HTTPS port over the native network
- Data root: `/opt/tako`
- Server state: `/opt/tako/state.redb`, owned by the management agent.
- Server identity: `/opt/tako/identity.key`, `/opt/tako/identity.pub`
- App releases: `/opt/tako/apps/<app>/<env>/releases/<version>/`
- App data: `/opt/tako/apps/<app>/<env>/data/app/` and `/opt/tako/apps/<app>/<env>/data/tako/`
- HTTP response cache: `--http-cache-mib` overrides the shared budget (1/64 of RAM, 32–64 MiB, 32 MiB if unknown). Set it to `0` to disable caching.
- Image source cache: in-memory, scoped to each app release.
- Image transform cache: system temp directory, usually `/tmp/tako-image-cache-v0-<effective-uid>`.

## Run and Test

Deployment hosts require Linux with glibc and systemd on x86_64 or ARM64.

The image optimizer uses Heifer to decode AVIF, ravif to encode AVIF, and statically links libwebp. No system image libraries are needed at runtime.

From the repository root:

Build a Linux release for one architecture with `mise run build:tako-server x86_64` or `mise run build:tako-server aarch64`. Use `mise run build:tako-server-all` for both. These builds target glibc and require cargo-zigbuild and Zig.

```bash
cargo test -p tako-images
cargo run -p tako-server --bin tako-agent -- --help
cargo test -p tako-server
```

Behavior tests use `isolation::fixture::TestDataDir` to opt a temporary data root into
local-account provisioning. They exercise the real filesystem permission walkers;
unregistered roots still require the installed Linux isolation configuration.
Account switching and cgroup limits are covered by the installed isolation tests.
When running the test executable directly in Docker, use `--init` so its children
do not mistake a PID 1 test runner for an exited parent.

For a local management agent, run

```bash
cargo run -p tako-server --bin tako-agent -- \
  --socket /tmp/tako.sock \
  --http-port 8080 \
  --https-port 8443 \
  --data-dir /tmp/tako-data \
  --no-acme
```

For local HTTP traffic, run the proxy in a second terminal with the same data directory and ports.

```bash
cargo run -p tako-server --bin tako-proxy -- \
  --http-port 8080 --https-port 8443 --data-dir /tmp/tako-data
```

## Related Docs

- `website/docs/quickstart.md` (remote server install + first deploy setup)
- `website/docs/deployment.md` (deploy flow and runtime expectations)
- `website/docs/how-tako-works.md` (runtime component/data-flow context)
- [`../PROTOCOL.md`](../PROTOCOL.md) (cross-component runtime contracts)
