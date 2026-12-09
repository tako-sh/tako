# tako-server

Rust crate for the remote Tako runtime and proxy.

## Responsibilities

- Start/stop/manage app instances.
- Maintain route table and app load balancers.
- Terminate HTTP/HTTPS traffic and proxy upstream.
- Redirect HTTP traffic to HTTPS (except ACME challenge checks).
- Serve static files from opened descriptors, rejecting symlinks in the public file path, including directory indexes.
- Bound response compression to 256 KiB per response and 32 concurrent responses; larger responses pass through without proxy compression.
- Admit at most 16 concurrent image requests before loading their sources.
- Cache proxied `GET`/`HEAD` upstream responses in-memory when response cache directives explicitly allow caching.
- Perform health probing using `Host: <app>.tako` + `/status` against each app instance.
- Perform active health probing.
- Serve management commands over Unix socket.
- Report per-build runtime status (multiple concurrently running builds during rollout).
- Validate on-demand deploy startup when the desired instance count is `0` before finalizing idle state.
- Validate app ids, release ids, and deploy paths at the management socket boundary.
- Persist app runtime registration (config/routes + release metadata) to redb and restore it on restart.
- Read non-secret env vars from release `app.json` and encrypted secrets from the server state store, then pass the shared bootstrap envelope to native processes on fd 3 or containers through `TAKO_BOOTSTRAP_DATA`.
- Back up hosted databases continuously and KV stores with snapshots, encrypted, to private S3-compatible storage, and restore them.
- Serve durable channel pub-sub over shared WebSockets at `/_tako/channels/ws`, dedicated WebSockets at `/_tako/channels/ws/<name>`, and SSE at `/_tako/channels/sse/<name>`, with bounded app/env replay history in a hosted database.
- Serve public optimized WebP image URLs under `/_tako/image`, with optional AVIF when configured, request guardrails, short-lived source caching, queued isolated child-process transforms, same-key in-flight dedupe, and a pruned origin disk cache for successful variants.
- Persist server upgrade mode in redb and reject mutating commands while upgrading.
- Use a single-owner durable upgrade lock so only one upgrade controller can enter upgrading mode at a time.
- Expose `server_info`, `enter_upgrading`, and `exit_upgrading` management commands for upgrade orchestration.
- Serve signed remote management through native pinned HTTPS and the private native-network listener.
- Enable zero-downtime reload handoff with SIGHUP child spawn, `SO_REUSEPORT` listener overlap, and pid-specific management sockets (`tako-{pid}.sock`) behind stable symlink `tako.sock`.

Routing policy notes:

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
- Remote management: pinned HTTPS on the configured HTTPS port; private HTTP `9844` on the native network address
- Data root: `/opt/tako`
- Server state: `/opt/tako/state.redb`, shared by the primary and standby.
- Server identity: `/opt/tako/identity.key`, `/opt/tako/identity.pub`
- Remote management keys: `/opt/tako/management-authorized-keys`
- App releases: `/opt/tako/apps/<app>/<env>/releases/<version>/`
- App data: `/opt/tako/apps/<app>/<env>/data/app/` and `/opt/tako/apps/<app>/<env>/data/tako/`
- Image source cache: in-memory, scoped to each app release.
- Image transform cache: system temp directory, usually `/tmp/tako-image-cache`.

### First upgrade from `state.sqlite`

Use a cold restart for this upgrade. During a hot reload, the old primary writes
its upgrade lock to `state.sqlite`, and the new binary looks for it in `state.redb`.

1. Stop the standby first to prevent promotion, then stop the primary.
2. Install the new binary. To retain registrations, routes, credentials and grants,
   migrate the existing state manually while both processes are stopped. To start
   fresh, leave `state.redb` absent. The new binary creates it on startup and
   leaves `state.sqlite` available for manual migration.
3. Start the primary normally, then start the standby. Subsequent upgrades between
   versions that share this redb format can use the usual hot reload.

## Run and Test

Deployment hosts require Linux with glibc and systemd on x86_64 or ARM64.

The image optimizer statically links its codecs (libwebp, libavif, and dav1d), so the server binary needs no image libraries at runtime. Building it requires CMake 3.22 or newer, Meson, Ninja, and NASM on x86: run `sh scripts/install-image-build-deps.sh` on apt-based Linux or macOS with Homebrew. `mise bootstrap` installs the distro packages, so on distributions whose CMake is older than 3.22 (such as Debian 11) use the script, which falls back to CMake from PyPI.

From the repository root:

Build a Linux release for one architecture with `just build::tako-server x86_64` or `just build::tako-server aarch64`. Use `just build::tako-server-all` for both. These builds target glibc and require cargo-zigbuild and Zig.

```bash
cargo test -p tako-images
cargo run -p tako-server -- --help
cargo test -p tako-server
```

Behavior tests use `isolation::fixture::TestDataDir` to opt a temporary data root into
local-account provisioning. They exercise the real filesystem permission walkers;
unregistered roots still require the installed Linux isolation configuration.
Account switching and cgroup limits are covered by the installed isolation tests.
When running the test executable directly in Docker, use `--init` so its children
do not mistake a PID 1 test runner for an exited parent.

Example local run:

```bash
cargo run -p tako-server -- \
  --socket /tmp/tako.sock \
  --http-port 8080 \
  --https-port 8443 \
  --data-dir /tmp/tako-data \
  --management-host 100.64.0.10 \
  --no-acme
```

## Related Docs

- `website/docs/quickstart.md` (remote server install + first deploy setup)
- `website/docs/deployment.md` (deploy flow and runtime expectations)
- `website/docs/how-tako-works.md` (runtime component/data-flow context)
- [`../PROTOCOL.md`](../PROTOCOL.md) (cross-component runtime contracts)
