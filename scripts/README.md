# Scripts

Repository scripts used by installers, CI checks, and local development workflows.

## Scripts

- `install-tako.sh`: POSIX installer for local `tako`, `tako-dev-server`, and `tako-dev-proxy`. It verifies the release archive SHA-256 checksum before extraction. Official macOS CLI builds support Apple Silicon and Intel. On macOS it verifies `Tako.app` and helper signatures, installs `Tako.app`, and symlinks `tako` to the signed CLI inside the app bundle.
- `package-tako-app.sh`: Packages the Rust `tako` binary as `Tako.app` for macOS signing and iCloud Keychain entitlements.
- `sign-macos-release.sh <arch>`: Signs and packages the macOS CLI and helpers from `raw/bin-tako-darwin-<arch>` into `signed-dist/`. Both Mac architectures use the same release signing secrets.
- `publish-intel-release.sh <sha>`: Uploads the signed Intel archive and checksum only when `latest` still points to the build's commit. The caller must hold the `release-assets` GitHub Actions concurrency group through the check and upload.
- `bump-rust-sdk-version.ts`: Bumps the published Rust SDK version in `sdk/rust/Cargo.toml`, `sdk/rust/macros/Cargo.toml`, and `Cargo.lock`. Prefer `mise run sdk-rust patch|minor|major`. The release workflow publishes `tako-macros` before `tako` when this version changes, refuses mismatched crate versions, and moves `sdk-rust-latest` only after a successful crates.io publish.
- `install-tako-server.sh`: POSIX installer for `tako-server` on Linux hosts.
  - Edit its source fragments in `scripts/server-installer/`, then run `sh scripts/build-server-installer.sh`. The generated script remains standalone for downloads and piping to `sh`. CI checks that the generated artifact matches its sources before running the installer regression suite.
  - Both installers download assets from the rolling `latest` release (override with `TAKO_RELEASE_TAG`).
  - GitHub-hosted downloads use `GH_TOKEN` when set, falling back to `GITHUB_TOKEN`.
  - Hosted installers require HTTPS download overrides by default; set `TAKO_ALLOW_INSECURE_DOWNLOAD_BASE=1` only for local test mirrors.
  - Requires glibc and systemd. Hosted downloads require OpenSSL 3.5+ with ML-DSA-65. See [Tako Server](../tako-server/README.md) for the release layout and update policy.
  - On an unpaired live host, enables a restricted pairing listener and prints a 10-minute, single-use token to the terminal. Set `TAKO_PAIRING_TOKEN_FILE` for a protected unattended handoff. Pair from the workstation with `tako network server add --network <alias>`. See [Server setup](../website/docs/servers.md) for endpoints, ports, image provisioning, and recovery.
  - Starts an already enrolled host with its existing membership. `TAKO_RESTART_SERVICE=0` installs without starting the server or issuing a token.
  - Detects host architecture (`x86_64`/`aarch64`) and verifies glibc before downloading the matching server artifact.
  - Systemd supplies public HTTP, TLS, pairing and native DNS listeners to unprivileged services.
  - Creates `tako` (server), `tako-updater` (release ownership), and the shared `tako-app` traversal group. App/environment pairs receive separate hashed Unix users and groups at provisioning time.
  - Prepares `/opt/tako` and `/var/run/tako` ownership without recursively traversing existing app releases.
  - The administrator installs host helpers under `/usr/local/libexec/tako`. Only the `tako-updater` account can switch release files. Routine upgrades use a fixed Polkit allowlist.
  - Requires cgroup v2 with writable CPU, memory, and process controllers. Each app gets a 2 GiB memory limit, no swap, a two-CPU quota, and a 512-process limit. Provisioning fails if those limits cannot be installed. Image transforms run in disposable rootless containers with one CPU, 1 GiB of memory, 64 processes, 128 file descriptors and an empty network namespace.
  - The agent and proxy have empty capability sets and run with `NoNewPrivileges=yes`.
  - Enrolls `TAKO_SSH_PUBKEY` for `tako` SSH login.
  - Existing operator SSH keys are retained. A new key is installed only when explicitly supplied.
  - Systemd watches the agent, proxy and runtime. A proxy reload passes the activated listeners to a replacement and drains the old process.
  - Installs Netavark, Aardvark DNS, slirp4netns, Bubblewrap, Skopeo and the UID mapping helpers. The signed release includes the tako-run launcher and the pinned umoci unpacker. The service account's three independent user units maintain the namespaces, network broker and runtime.
  - Installs the NATS CLI for snapshots. The broker server and built-in PostgreSQL writer run as [OCI system services](../tako-server/README.md#system-services) using images pinned by digest. Hosts that pull these images need Skopeo.
- `check_critical_coverage.sh`: coverage gate for selected critical source files.

## Typical Usage

Run from repository root:

```bash
sh scripts/install-tako.sh
sh scripts/install-tako-server.sh
bash scripts/check_critical_coverage.sh
```

The install scripts are exposed via website redirect endpoints:

- `/install.sh`
- `/install-server.sh`
- `/server-install.sh`

## Release workflow

The main release publishes Linux and Apple Silicon binaries, then dispatches
`release-intel.yml` with the exact published commit. Intel builds, tests, and signs
on `macos-26-intel`; its success is independent of the main release. Both
publishers queue in the `release-assets` concurrency group while updating assets,
so a newer release cannot race an Intel upload. The main release removes the
previous Intel archive before moving `latest`. Intel downloads are temporarily
unavailable until the matching build finishes; failed or superseded Intel builds
do not restore stale assets.

Retry an Intel build by running **Release Intel macOS** with the full commit SHA
currently referenced by `latest`.

Run installer and release publication tests with:

```bash
bun test scripts/tests
```
