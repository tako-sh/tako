# E2E Tests

## CLI Output Tests

PTY-based tests that verify rendered terminal output (colors, formatting, spinners) by spawning the `tako` binary in a real pseudo-terminal via Bun's native PTY and parsing the screen with `@xterm/headless`.

```bash
mise run test:cli
```

Requires the `tako` binary to be built first (`cargo build -p tako-cli`).

Focused native-network tests live in `e2e/cli/`. Run `cargo test -p tako-cli --bin tako network::` for configuration, identity, ownership, resolver cleanup, SSH configuration, and transport unit tests.

The following scripts must run inside disposable privileged Linux containers, with the checkout mounted read-only. They reject execution outside a container. Install Bun, util-linux, iproute2, ping, wireguard-tools, wireguard-go, OpenSSH client/server, systemd-resolved, and D-Bus in the test image:

```bash
bun /checkout/e2e/cli/embedded-wireguard.ts /checkout/target/debug/tako
bun /checkout/e2e/cli/private-dns.ts /checkout/target/debug/tako
bun /checkout/e2e/cli/rootless-ssh.ts /checkout/target/debug/deps/tako-TEST_HASH
```

Use the test executable reported by `cargo test -p tako-cli --bin tako --no-run` for `tako-TEST_HASH`. The first script exercises two embedded tunnels in isolated namespaces; it substitutes the resolver adapter because D-Bus cannot see those namespaces. The second uses real systemd-resolved and a peer DNS server to check private names, split DNS, conflict rollback, and disconnect cleanup even with a stopped resolver or damaged hosts block. The third drops privileges before exercising a 1 MiB TCP round trip and a slow reader across TCP closure, then checks concurrent OpenSSH channels, paths with spaces and percent signs, and exclusion between active SSH sessions and system connection changes. It also enables nonlocal binding to check that unassigned addresses are not mistaken for active system tunnels. The reference WireGuard executable is a test peer, not a Tako runtime dependency.

## Build Dependencies

Run `mise bootstrap` to install the repository toolchain and package dependencies. Full E2E also requires a running Docker engine with Compose support.

The Docker host kernel must support WireGuard interfaces. Privileged containers cannot supply a missing kernel module. An `ip link add ... type wireguard` failure prevents native enrollment. The pinned HTTPS CLI integration tests run independently of that requirement.

`tako-images` decodes AVIF with Heifer and encodes it with ravif. The x86-64 builder installs NASM for ravif; no image libraries are needed at runtime.

Deploy E2E builds Linux binaries inside a pinned glibc builder image, so their glibc floor does not depend on the host operating system.

## Docker E2E Fixtures

From repo root:

```bash
mise run e2e e2e/fixtures/javascript/bun
mise run e2e e2e/fixtures/javascript/channels-workflows
mise run e2e e2e/fixtures/compose/sdk
mise run e2e e2e/fixtures/javascript/node
mise run e2e e2e/fixtures/javascript/nextjs
mise run e2e e2e/fixtures/javascript/tanstack-start
mise run e2e examples/go/basic
mise run e2e examples/compose/bun-redis
```

This runs the global e2e harness in `e2e/run.sh` against the fixture path.
Set `E2E_PROJECT_NAME` to a unique Docker Compose project name when running multiple worktrees concurrently (default: `tako-e2e`). Prebuilt images must use that project's `<project>-runner`, `<project>-server-ubuntu`, and `<project>-server-alma` tags.
The runner disables CLI telemetry so local and CI test runs do not send usage stats.
Both hosts run the installer locally and provide separate root-only, one-time token files to the runner. The workstation runs `tako network server add --token-stdin` with an empty SSH home, then verifies membership, management readiness, and signed drain/resume. An ephemeral fixture SSH key in a separate volume is used for harness diagnostics and host recovery.
Server containers run systemd with privileged access and private cgroup namespaces so the production service lifecycle and cgroup limits can be exercised. No host cgroup filesystem is bind-mounted. A separate disposable administrator account exercises host recovery. App checks use the production `tako` account and its restricted sudo policy.

Each fixture uses an isolated Docker builder with `overlay2` storage in a project volume. BuildKit targets 3 GB of cache after garbage collection. The harness removes the project volumes between fixtures and reports any that remain in use. If the host filesystem cannot support nested OverlayFS, `E2E_BUILDER_DRIVER=vfs` enables a slower fallback that can require substantially more disk space.

Both server fixtures run release images with the installed rootless tako-run runtime, including Compose services. The Node.js and Next.js fixtures build explicit Dockerfiles using the checked-out SDK and their own npm lockfiles. `E2E_PROXY_CA` optionally supplies a CA bundle for build and runtime downloads; in managed cloud sessions it defaults to `CODEX_PROXY_CERT`. Build trust is mounted through BuildKit secrets, with certificate verification enabled.

The runner uses its proxy and CA settings to install JavaScript build dependencies. The Bun fixture publishes a secret while one network agent is stopped. It restarts the agent, deploys to both hosts, and checks that each app sees the secret at startup. The fixture blocks external egress on both target hosts before deploying and also checks that the deployed PID 1 is the `oven/bun` image’s Bun binary running `tako-app.aot` with no app source or installed app dependencies. It exercises restart, scale-from-zero, failed hook and readiness rollouts, a missing helper, rollback, and a single hook invocation across both hosts.

The AlmaLinux image freezes DNF metadata after installing system dependencies. Enrollment runs the real installer against those packages. Container fixtures still use the network to obtain their images and in-container dependencies.

The Bun + Redis example checks first deployment, service status, logs, code updates, server restart, explicit rollback, and recovery after a failed HTTP health check. The Redis counter must increase across every transition. `mise run test:e2e` includes this example after the generated-image fixtures.

### Proxy and workload lifecycle

The `javascript/channels-workflows` and `compose/sdk` fixtures exercise the installed rootless `tako-run` backend on Ubuntu and AlmaLinux. Each records live container IDs, PIDs, start timestamps and loopback ports for the HTTP and workflow processes. The Compose check also covers nginx and Redis. Each transition must preserve those values, complete a new SDK workflow, and deliver events to a new channel subscription.

- **Graceful upgrade** uses the server upgrade lock, the real installer with `TAKO_RESTART_SERVICE=0`, the reload marker, the installed reload helper and the companion refresh. The test uses the same verified local build for both processes. It checks that systemd keeps the same service invocation while the primary PID changes and the predecessor exits. Every fresh HTTP connection must return the expected response during the installer refresh and handover.
- **Failed upgrade** forces the network agent to fail during a restart on each disposable systemd host. Rollback must restore the agent unit, start the agent again and preserve the standby state. The test checks container IDs, HTTP forwarding, channels and workflow delivery after recovery.
- **Service restart** runs the installed restart helper. The proxy may be briefly unavailable while systemd starts its replacement.
- **Proxy crash** sends SIGKILL to the primary PID alone and waits for systemd to recover it. The runner never manually starts a replacement during this check.
- **Runtime recovery** restarts the supervisor, then crashes the supervisor and network broker separately. The Bun + Redis example also interrupts a pending rollout by killing the proxy and restarting the supervisor. Only the committed generation should remain, with the original Redis process and increasing counter.

The Compose SDK fixture records each Redis start on its named volume. Warm recovery and release rollback must preserve this history and its numeric owner. On Ubuntu a cold start stops all fixture containers with the proxy offline. Expect exactly one new Redis start and the original history. The SDK also checks its own file contents and UID/GID through redeploy and rollback.

A second Compose app uses the same service and volume names. Each web service must reach its own Redis and fail to connect to the other app’s Redis addresses. Both apps check distinct secret keys and write independent files. Run `mise run test:e2e e2e/fixtures/compose/sdk` and `mise run test:e2e examples/compose/bun-redis` to repeat these checks. The Docker hosts share the outer kernel, so cold recovery cannot establish reboot behavior.

### Disposable VM reboot

Use a dedicated Linux VM with the installed service, its default `tako` account and **one** deployed fixture. Use `standalone` for `e2e/fixtures/javascript/channels-workflows` or `compose` for `e2e/fixtures/compose/sdk`. Point a valid HTTPS hostname directly at this VM. Ensure no other host can claim the test workflows. From a workstation with Bash, GNU `timeout`, SSH, curl and jq, with Bun available on the VM for the service account, use a trusted SSH host alias with passwordless sudo access for the service account.

```bash
e2e/verify-host-reboot.sh standalone admin@disposable-vm https://cw.example.com
# On a VM with the Compose SDK fixture
e2e/verify-host-reboot.sh compose admin@disposable-vm https://compose-sdk.example.com
```

After the baseline succeeds, reboot the VM from its console. The script observes the host for five minutes. It requires a changed kernel boot ID, an active systemd service, fresh container start times, and a result from a newly enqueued workflow via HTTPS. For Compose it overwrites the disposable fixture’s SDK marker before reboot. It checks the marker and Redis volume history, unchanged UID/GID and exactly one new writer. A proxy restart alone cannot pass this check.

### Production integration tests

Production Compose tests use the rootless Tako runtime on Linux. Local development tests use Docker Compose 2.24.4 or newer.

```bash
cargo test -p tako-compose -- --ignored --test-threads=1
cargo test -p tako-server --bin tako-server first_compose_prepare_uses_incoming_secrets_without_committing_them -- --ignored
cargo test -p tako-server --bin tako-server tests::compose_scaling -- --ignored --test-threads=1
cargo test -p tako-cli --bin tako-dev-server tests::compose -- --ignored
```

When running these tests inside a container, share its temporary project paths and loopback with the corresponding engine. These tests use unique projects and remove their own test volumes afterward.

For `on_demand_integration` and `rolling_update_integration`, an installed disposable Linux host can set `TAKO_E2E_DISPOSABLE_HOST=1` and `TAKO_TEST_SERVER_WRAPPER=/workspace/e2e/docker/server/test-wrapper.sh`. Run the test executables as root with `--test-threads=1`, with Bun on the test runner's PATH to compile the executable fixtures. The wrapper installs the test binary with production capabilities, points the real isolation helper at each temporary data directory, and starts the service as `tako`. The fixture uploader reproduces the ownership of an SSH upload. The wrapper refuses to run outside a root Docker test container.

On disposable GitHub Actions runners, `e2e/prepare-ci-host.sh` loads the host's WireGuard module and verifies interface creation and IPv6 addressing in a temporary network namespace. The runner's AppArmor profiles also apply inside the privileged AlmaLinux fixture. The script permits DAC reads by `unix-chkpwd` for the mode-000 shadow file and lets `pasta` receive SIGTERM from Podman during namespace teardown ([runner issue 15182](https://github.com/actions/runner-images/issues/15182)). These changes apply only to the disposable runner.

The native host jobs also boot Ubuntu and AlmaLinux fixtures with systemd and run `e2e/docker/server/verify-native-helper.ts`. This checks the installed helper's real socket, restricted service permissions, WireGuard configuration, IPv6 addressing, repeated reconciliation, isolation, removal, and temporary key-file cleanup before the Rust build finishes. WireGuard temporary configuration lives in the root-only `/etc/wireguard/tako` directory accepted by Ubuntu's default `wg` AppArmor profile.

For a focused installed-isolation check after building the glibc server:

```bash
docker run --rm --privileged --cgroupns=private \
  --volume "$PWD:/workspace:ro" tako-e2e-server-ubuntu \
  sh /workspace/e2e/docker/server/verify-isolation.sh
```

The additional ignored `tako-spawn` test `service_child_joins_cgroup_before_dropping_all_authority` requires root and `TAKO_TEST_CGROUP` pointing at a writable test cgroup in a private namespace. It checks migration from a non-root service identity with only SETUID/SETGID capabilities, followed by execution as the app identity without capabilities.

Verify the compiled SDK roles on Linux with Bun 1.5.0 or later:

```sh
bun run --filter tako.sh build
bun e2e/verify-bun-executable.ts
```

The Bun deploy fixture checks the compiled program and matching runtime inside the deployed image.

Cargo registry and Git caches use the Docker volumes `tako-e2e-cargo-registry` and `tako-e2e-cargo-git`. The builder writes Cargo output under `.e2e-bin/build-target` and copies runnable binaries to `.e2e-bin/glibc`. Set `E2E_BIN_DIR` to move both.

Set `E2E_USE_PREBUILT=1` to reuse existing binaries and all three test images without rebuilding them. Build these artifacts from the checkout under test first; this option deliberately skips freshness checks and fails if an artifact is missing. It is useful for repeated fixture runs or CI-provided artifacts.

`E2E_BUN_CACHE_DIR=/absolute/path/to/bun/cache` optionally shares a writable Bun package cache with the runner. Fixture installs prefer cached packages and reuse the repository lockfile, with bounded retries for missing downloads.

Set `E2E_KEEP_FAILED=1` to retain failed test hosts for inspection. The next run removes them before starting new hosts. Normal runs always clean up their containers and SSH-key volume.

After deploy, it runs universal runtime checks:

- App health endpoint responds with valid JSON.
- App root responds with valid HTML or JSON.
- Static/public files (if present in release) are fetched over HTTP.
- Compiled static assets (if present or referenced by HTML) are fetched over HTTP.
- Fixtures with production secrets seed synthetic local drafts, publish them on
  deployment, and verify a secret-backed response.
- The `channels-workflows` fixture additionally opens a real SSE stream,
  verifies direct channel publish delivery, enqueues a workflow with a supplied
  run ID, verifies the workflow-published event arrives on the same stream, and
  checks that a repeated enqueue returns the same run ID. After both servers are
  deployed, it publishes on both, resumes SSE with the other server's cursor,
  and checks concurrent acknowledgements against ordered broker replay on both
  servers. Only the Store binds the `messages` PostgreSQL database. Both hosts
  use the installed rootless runtime. The harness checks that the PostgreSQL
  writer and NATS broker use the pinned images and keep their process identities
  through server upgrades, runtime restarts and application recovery. It
  exports an unencrypted custom dump, checks its permissions, and verifies that
  importing a SQL script fails without changing any rows. It then adds a row,
  imports the exported file, and checks that the original rows are restored.
