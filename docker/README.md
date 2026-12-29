# SSH installer testbed

`mise run testbed:create` starts a clean Ubuntu SSH container on `127.0.0.1:2222`. Set `SSH_PUBKEY_FILE` and `SSH_PRIVATE_KEY_FILE` to choose a local key pair. The task pins the container host key in `local-dev/tmp/known_hosts`.

Build the server archive with `mise run build:tako-server x86_64` (or `aarch64` for arm64 Docker hosts). Then run `mise run testbed:install` to install that archive over SSH and verify release ownership, service account permissions and root-only pairing token delivery.

The testbed runs sshd as PID 1. Use the [systemd E2E hosts](../e2e/README.md) for enrollment, real traffic, process recovery and upgrades.
