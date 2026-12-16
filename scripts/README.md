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
  - Requires glibc and systemd on Linux servers. Hosted downloads require OpenSSL 3.5+ with ML-DSA-65. The verified archive includes `tako-server` and `tako-network-helper`. Neither needs Python on the server.
  - On an unpaired live host, enables a restricted pairing listener and prints a 10-minute, single-use token to the terminal. Set `TAKO_PAIRING_TOKEN_FILE` for a protected unattended handoff. Pair from the workstation with `tako network server add --network <alias>`. See [Server setup](../website/docs/servers.md) for endpoints, ports, image provisioning, and recovery.
  - Restarts an already enrolled host with its existing membership. `TAKO_RESTART_SERVICE=0` installs without starting the server or issuing a token.
  - Detects host architecture (`x86_64`/`aarch64`) and verifies glibc before downloading the matching server artifact.
  - The installed systemd service grants the required capabilities for privileged ports, app-user switching, and stopping app processes.
  - Creates `tako` (server), `tako-images` (image decoding), and the shared `tako-app` traversal group. App/environment pairs receive separate hashed Unix users and groups at provisioning time.
  - Prepares `/opt/tako` and `/var/run/tako` ownership without recursively traversing existing app releases.
  - Installs restricted maintenance helpers (`/usr/local/bin/tako-server-install-refresh`, `/usr/local/bin/tako-server-service`) and `/usr/local/bin/tako-provision-app`. Sudo permits these fixed operations, with no general root shell. Root-owned `/etc/tako/isolation.conf` binds provisioning to the installed data directory and service identity. App arguments cannot select paths, commands, or Unix IDs.
  - Requires cgroup v2 with writable CPU, memory, and process controllers. Each app gets a 2 GiB memory limit, no swap, a two-CPU quota, and a 512-process limit. Provisioning fails if those limits cannot be installed. Image workers use a separate identity, no supplementary groups, a cleared environment, and address-space/file/process limits.
  - App and image children clear all effective, permitted, inheritable, and ambient capabilities before execution, enable `no_new_privs`, and apply resource limits. The service itself permits its restricted sudo helpers; its additional bounding-set capabilities are not ambient and are used only by the privileged helpers.
  - Enrolls `TAKO_SSH_PUBKEY` for both `tako` SSH login and signed remote management.
  - Existing operator SSH and management keys are retained. A new key is installed only when explicitly supplied.
  - Installs a systemd unit with `Type=notify`, `ExecReload=/bin/kill -HUP $MAINPID`, high file-descriptor limits, and capability bounding for bind, app-user switching, and app-process stop capabilities.
  - Installs crun, Netavark, Aardvark DNS, slirp4netns, Bubblewrap, Skopeo and the UID mapping helpers. The signed release includes the default tako-run launcher and the pinned umoci unpacker. Keep crun installed for existing tasks and rollback. The service account's three independent user units maintain the namespaces, network broker and runtime.
- `migrate-podman-volumes.py` checks and copies legacy named volumes during an [offline cutover](MIGRATION.md).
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
python3 -m unittest discover -s scripts/tests -v
```
