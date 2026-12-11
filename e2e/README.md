# E2E Tests

## CLI Output Tests

PTY-based tests that verify rendered terminal output (colors, formatting, spinners) by spawning the `tako` binary in a real pseudo-terminal via Bun's native PTY and parsing the screen with `@xterm/headless`.

```bash
just test::cli
```

Requires the `tako` binary to be built first (`cargo build -p tako-cli`).

Focused native-network tests live in `e2e/cli/`. Run `cargo test -p tako-cli --bin tako network::` for configuration, identity, ownership, resolver cleanup, SSH configuration, and transport unit tests.

To verify the schemas against the actual Corrosion engine, use the checksum-verified executable installed by Tako:

```bash
CORROSION_BIN=/usr/local/libexec/tako/corrosion just test corrosion
```

This starts two temporary loopback agents, loads all three production schemas, and checks that independent records and conflicting operation variants survive replication. It catches Corrosion-specific schema restrictions that plain SQLite tests cannot check. It requires no root access and removes its processes and temporary state afterward.

The following scripts must run inside disposable privileged Linux containers, with the checkout mounted read-only. They reject execution outside a container. Install Python, iproute2, ping, wireguard-tools, wireguard-go, OpenSSH client/server, systemd-resolved, and D-Bus in the test image:

```bash
python3 /checkout/e2e/cli/embedded-wireguard.py /checkout/target/debug/tako
python3 /checkout/e2e/cli/private-dns.py /checkout/target/debug/tako
python3 /checkout/e2e/cli/rootless-ssh.py /checkout/target/debug/deps/tako-TEST_HASH
```

Use the test executable reported by `cargo test -p tako-cli --bin tako --no-run` for `tako-TEST_HASH`. The first script exercises two embedded tunnels in isolated namespaces; it substitutes the resolver adapter because D-Bus cannot see those namespaces. The second uses real systemd-resolved and a peer DNS server to check private names, split DNS, conflict rollback, and disconnect cleanup even with a stopped resolver or damaged hosts block. The third drops privileges before exercising a 1 MiB TCP round trip and a slow reader across TCP closure, then checks concurrent OpenSSH channels, paths with spaces and percent signs, and exclusion between active SSH sessions and system connection changes. It also enables nonlocal binding to check that unassigned addresses are not mistaken for active system tunnels. The reference WireGuard executable is a test peer, not a Tako runtime dependency.

## Native Image Dependency

Run `mise bootstrap` to install the repository toolchain, the image codec build tools, and package dependencies. Its CMake comes from the distro; where that is older than 3.22 (Debian 11), run `sh scripts/install-image-build-deps.sh` as well. Full E2E also requires a running Docker engine with Compose support.

The Docker host kernel must support WireGuard interfaces. Privileged containers cannot supply a missing kernel module; an `ip link add ... type wireguard` failure prevents native enrollment. The loopback Corrosion check and pinned HTTPS CLI integration tests can run independently of that requirement.

`tako-images` statically links libwebp, libavif, and dav1d, so Tako binaries need no image libraries at runtime. Building them requires CMake 3.22 or newer, Meson, Ninja, and NASM on x86; `scripts/install-image-build-deps.sh` installs them on apt-based Linux and Homebrew hosts.

Deploy E2E builds Linux binaries inside a pinned glibc builder image, so their glibc floor does not depend on the host operating system.

## Docker E2E Fixtures

From repo root:

```bash
just e2e e2e/fixtures/javascript/bun
just e2e e2e/fixtures/javascript/channels-workflows
just e2e e2e/fixtures/javascript/nextjs
just e2e e2e/fixtures/javascript/tanstack-start
just e2e examples/go/basic
just e2e examples/compose/bun-redis
```

This runs the global e2e harness in `e2e/run.sh` against the fixture path.
Set `E2E_PROJECT_NAME` to a unique Docker Compose project name when running multiple worktrees concurrently (default: `tako-e2e`). Prebuilt images must use that project's `<project>-runner`, `<project>-server-ubuntu`, and `<project>-server-alma` tags.
The runner disables CLI telemetry so local and CI test runs do not send usage stats.
Both hosts run the installer locally and provide separate root-only, one-time token files to the runner. The workstation runs `tako network server add --token-stdin` with an empty SSH home, then verifies membership, management readiness, and signed drain/resume. An ephemeral fixture SSH key in a separate volume is used for harness diagnostics and host recovery.
Server containers run systemd with privileged access and private cgroup namespaces so the production service lifecycle and cgroup limits can be exercised. No host cgroup filesystem is bind-mounted. A separate disposable administrator account exercises host recovery. App checks use the production `tako` account and its restricted sudo policy.

Each test host also runs its own Docker Engine for Compose releases. The executor's Docker socket is not mounted into the test hosts. `E2E_PROXY_CA` optionally supplies a CA bundle for build and runtime downloads; in managed cloud sessions it defaults to `CODEX_PROXY_CERT`. Build trust is mounted through BuildKit secrets, with certificate verification enabled.

The runner uses its proxy and CA settings to install JavaScript build dependencies. The Bun fixture blocks external egress on both target hosts before deploying and checks secret initialization, the actual executable path, restart, scale-from-zero, failed hook and readiness rollouts, a missing helper, rollback, and a single hook invocation across both hosts.

The AlmaLinux image freezes DNF metadata after installing system dependencies. Enrollment runs the real installer against those packages. Container fixtures still use the network to obtain their images and in-container dependencies.

The Bun + Redis example checks first deployment, service status, logs, code updates, server restart, explicit rollback, and recovery after a failed HTTP health check. The Redis counter must increase across every transition. `just test e2e` includes this example after the native fixtures.

Additional Compose lifecycle tests can run directly on a development machine with Docker Compose 2.24.4 or newer:

```bash
cargo test -p tako-compose -- --ignored --test-threads=1
cargo test -p tako-server --bin tako-server first_compose_prepare_uses_incoming_secrets_without_committing_them -- --ignored
cargo test -p tako-server --bin tako-server tests::compose_scaling -- --ignored --test-threads=1
cargo test -p tako-cli --bin tako-dev-server tests::compose -- --ignored
```

When running these tests inside a container, its temporary project paths and loopback must be shared with its Docker engine. These tests use unique projects and remove their own test volumes afterward.

For `on_demand_integration` and `rolling_update_integration`, an installed disposable Linux host can set `TAKO_E2E_DISPOSABLE_HOST=1` and `TAKO_TEST_SERVER_WRAPPER=/workspace/e2e/docker/server/test-wrapper.sh`. Run the test executables as root with `--test-threads=1`, with Bun on the test runner's PATH to compile the executable fixtures. The wrapper installs the test binary with production capabilities, points the real isolation helper at each temporary data directory, and starts the service as `tako`. The fixture uploader reproduces the ownership of an SSH upload. The wrapper refuses to run outside a root Docker test container.

On disposable GitHub Actions runners, `e2e/prepare-ci-host.sh` loads the host's WireGuard module and verifies interface creation and IPv6 addressing in a temporary network namespace. It also permits DAC reads in the host's `unix-chkpwd` AppArmor profile. That host profile attaches to AlmaLinux's PAM helper inside privileged containers, where the mode-000 shadow file needs this permission. The fixture check verifies sudo before and after the correction; production PAM policy, shadow permissions, and server capabilities are unchanged.

The native host jobs also boot Ubuntu and AlmaLinux fixtures with systemd and run `e2e/docker/server/verify-native-helper.py`. This checks the installed helper's real socket, restricted service permissions, WireGuard configuration, IPv6 addressing, repeated reconciliation, isolation, removal, and temporary key-file cleanup before the Rust build finishes. WireGuard temporary configuration lives in the root-only `/etc/wireguard/tako` directory accepted by Ubuntu's default `wg` AppArmor profile.

For a focused installed-isolation check after building the glibc server:

```bash
docker run --rm --privileged --cgroupns=private \
  --volume "$PWD:/workspace:ro" tako-e2e-server-ubuntu \
  sh /workspace/e2e/docker/server/verify-isolation.sh
```

The additional ignored `tako-spawn` test `service_child_joins_cgroup_before_dropping_all_authority` requires root and `TAKO_TEST_CGROUP` pointing at a writable test cgroup in a private namespace. It checks migration from a non-root service identity with only SETUID/SETGID capabilities, followed by execution as the app identity without capabilities.

Verify the standalone Bun SDK bootstraps using Bun 1.4.4 on Linux:

```sh
bun run --filter tako.sh build
python3 e2e/verify-bun-executable.py
cargo test --locked -p tako-cli --bin tako native_bun_archive_loads_all_roles_with_server_code -- --ignored
```

The Rust test builds a native archive with the CLI builder and validates its
three executable roles with the server's manifest reader.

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
  and matches the acknowledged events to rows in the named hosted `channel-replay`
  database. The Store uses a separate `messages` database for export/import.
